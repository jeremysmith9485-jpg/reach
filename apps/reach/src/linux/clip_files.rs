//! Linux Wayland clipboard file sync (`text/uri-list`) + lazy data-control source
//! (`ext_data_control_v1` with `zwlr_data_control_v1` fallback).

use std::io::{Read, Write};
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};

use iroh::endpoint::Connection;
use reach_files::{
    format_gnome_copied_files, format_uri_list, parse_uri_list, ClipboardFileEntry,
    ClipboardSyncManager, MAX_CLIPBOARD_FILE_COUNT,
};
use rustix::event::{poll, PollFd, PollFlags, Timespec};
use wayland_client::globals::{registry_queue_init, GlobalListContents};
use wayland_client::protocol::{wl_registry, wl_seat};
use wayland_client::{
    event_created_child, Connection as WlConnection, Dispatch, Proxy, QueueHandle,
};
use wayland_protocols::ext::data_control::v1::client::{
    ext_data_control_device_v1::{self, ExtDataControlDeviceV1},
    ext_data_control_manager_v1::ExtDataControlManagerV1,
    ext_data_control_offer_v1::{self, ExtDataControlOfferV1},
    ext_data_control_source_v1::{self, ExtDataControlSourceV1},
};
use wayland_protocols_wlr::data_control::v1::client::{
    zwlr_data_control_device_v1::{self, ZwlrDataControlDeviceV1},
    zwlr_data_control_manager_v1::ZwlrDataControlManagerV1,
    zwlr_data_control_offer_v1::{self, ZwlrDataControlOfferV1},
    zwlr_data_control_source_v1::{self, ZwlrDataControlSourceV1},
};
use wl_clipboard_rs::paste::{get_contents, get_mime_types, ClipboardType, MimeType, Seat};

/// Read regular local file paths from the Wayland clipboard (`text/uri-list`), skipping Reach's `.clip_cache`.
pub fn read_wayland_clipboard_files(cache_dir: &Path) -> Option<Vec<PathBuf>> {
    let mimes = get_mime_types(ClipboardType::Regular, Seat::Unspecified).ok()?;
    if !mimes.contains("text/uri-list") {
        return None;
    }
    let (mut pipe, _mime) = get_contents(
        ClipboardType::Regular,
        Seat::Unspecified,
        MimeType::Specific("text/uri-list"),
    )
    .ok()?;
    let mut raw = String::new();
    if pipe.read_to_string(&mut raw).is_err() {
        return None;
    }
    let mut out = Vec::new();
    for p in parse_uri_list(&raw) {
        if out.len() >= MAX_CLIPBOARD_FILE_COUNT {
            break;
        }
        if p.is_file() && !p.starts_with(cache_dir) {
            out.push(p);
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

enum LazyClipCmd {
    SetOffer {
        offer_id: u64,
        files: Vec<ClipboardFileEntry>,
    },
    ClearOffer,
    Stop,
}

/// Persistent Wayland data-control owner serving `text/uri-list` & `x-special/gnome-copied-files` lazily on paste.
pub struct LinuxLazyFileClipboard {
    cmd_tx: mpsc::Sender<LazyClipCmd>,
    wake_tx: UnixStream,
    owns_offer: Arc<AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl LinuxLazyFileClipboard {
    pub fn start(
        clip_mgr: Arc<ClipboardSyncManager>,
        conn: Connection,
        cache_dir: PathBuf,
        rt: tokio::runtime::Handle,
    ) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let owns_offer = Arc::new(AtomicBool::new(false));
        let owns_w = Arc::clone(&owns_offer);
        let (wake_rx, wake_tx) = UnixStream::pair().expect("UnixStream::pair");
        let _ = wake_rx.set_nonblocking(true);
        let _ = wake_tx.set_nonblocking(true);

        let worker = std::thread::Builder::new()
            .name("reach-wl-lazy-clip".into())
            .spawn(move || {
                if let Err(e) =
                    run_wl_lazy_clip_thread(cmd_rx, wake_rx, owns_w, clip_mgr, conn, cache_dir, rt)
                {
                    tracing::debug!("Wayland lazy clipboard owner ended: {e:#}");
                }
            })
            .ok();

        Self {
            cmd_tx,
            wake_tx,
            owns_offer,
            worker,
        }
    }

    pub fn owns_offer(&self) -> bool {
        self.owns_offer.load(Ordering::Relaxed)
    }

    pub fn set_offer(&self, offer_id: u64, files: Vec<ClipboardFileEntry>) {
        let _ = self.cmd_tx.send(LazyClipCmd::SetOffer { offer_id, files });
        let _ = (&self.wake_tx).write_all(&[1]);
    }

    pub fn clear_offer(&self) {
        self.owns_offer.store(false, Ordering::Relaxed);
        let _ = self.cmd_tx.send(LazyClipCmd::ClearOffer);
        let _ = (&self.wake_tx).write_all(&[1]);
    }

    pub fn stop(mut self) {
        self.owns_offer.store(false, Ordering::Relaxed);
        let _ = self.cmd_tx.send(LazyClipCmd::Stop);
        let _ = (&self.wake_tx).write_all(&[1]);
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
    }
}

#[derive(Clone)]
enum MgrBackend {
    Ext(ExtDataControlManagerV1),
    Wlr(ZwlrDataControlManagerV1),
}

enum DevBackend {
    Ext(ExtDataControlDeviceV1),
    Wlr(ZwlrDataControlDeviceV1),
}

enum SrcBackend {
    Ext(ExtDataControlSourceV1),
    Wlr(ZwlrDataControlSourceV1),
}

impl SrcBackend {
    fn id_eq_ext(&self, proxy: &ExtDataControlSourceV1) -> bool {
        matches!(self, Self::Ext(s) if s == proxy)
    }

    fn id_eq_wlr(&self, proxy: &ZwlrDataControlSourceV1) -> bool {
        matches!(self, Self::Wlr(s) if s == proxy)
    }

    fn destroy(&self) {
        match self {
            Self::Ext(s) => s.destroy(),
            Self::Wlr(s) => s.destroy(),
        }
    }
}

struct ActiveOfferMeta {
    offer_id: u64,
    files: Vec<ClipboardFileEntry>,
}

struct WlClipApp {
    mgr: Option<MgrBackend>,
    device: Option<DevBackend>,
    source: Option<SrcBackend>,
    active_offer: Arc<Mutex<Option<ActiveOfferMeta>>>,
    owns_offer: Arc<AtomicBool>,
    clip_mgr: Arc<ClipboardSyncManager>,
    conn: Connection,
    cache_dir: PathBuf,
    rt: tokio::runtime::Handle,
}

impl WlClipApp {
    fn set_offer(&mut self, qh: &QueueHandle<Self>, offer_id: u64, files: Vec<ClipboardFileEntry>) {
        let (Some(mgr), Some(dev)) = (&self.mgr, &self.device) else {
            return;
        };
        if let Some(old) = self.source.take() {
            old.destroy();
        }
        *self.active_offer.lock().unwrap() = Some(ActiveOfferMeta { offer_id, files });

        let new_src = match (mgr, dev) {
            (MgrBackend::Ext(m), DevBackend::Ext(d)) => {
                let s = m.create_data_source(qh, ());
                s.offer("text/uri-list".into());
                s.offer("x-special/gnome-copied-files".into());
                d.set_selection(Some(&s));
                SrcBackend::Ext(s)
            }
            (MgrBackend::Wlr(m), DevBackend::Wlr(d)) => {
                let s = m.create_data_source(qh, ());
                s.offer("text/uri-list".into());
                s.offer("x-special/gnome-copied-files".into());
                d.set_selection(Some(&s));
                SrcBackend::Wlr(s)
            }
            _ => return,
        };
        self.source = Some(new_src);
        self.owns_offer.store(true, Ordering::Relaxed);
    }

    fn clear_offer(&mut self) {
        if let Some(old) = self.source.take() {
            match &self.device {
                Some(DevBackend::Ext(d)) => d.set_selection(None),
                Some(DevBackend::Wlr(d)) => d.set_selection(None),
                None => {}
            }
            old.destroy();
        }
        *self.active_offer.lock().unwrap() = None;
        self.owns_offer.store(false, Ordering::Relaxed);
    }

    fn handle_send(&self, mime_type: String, fd: std::os::fd::OwnedFd) {
        let Some(meta) = self.active_offer.lock().unwrap().as_ref().map(|m| (m.offer_id, m.files.clone())) else {
            return;
        };
        let (offer_id, files) = meta;
        let clip_mgr = Arc::clone(&self.clip_mgr);
        let conn = self.conn.clone();
        let cache_dir = self.cache_dir.clone();
        let rt = self.rt.clone();

        std::thread::Builder::new()
            .name("reach-wl-clip-send".into())
            .spawn(move || {
                let mut local_paths = Vec::with_capacity(files.len());
                for entry in &files {
                    match rt.block_on(clip_mgr.fetch_remote_file_to_cache(
                        &conn,
                        offer_id,
                        entry.id,
                        &entry.name,
                        &cache_dir,
                    )) {
                        Ok(p) => local_paths.push(p),
                        Err(e) => {
                            tracing::warn!(
                                "Wayland lazy clipboard pull failed ({}): {e:#}",
                                entry.name
                            );
                            return;
                        }
                    }
                }
                let payload = if mime_type == "x-special/gnome-copied-files" {
                    format_gnome_copied_files(&local_paths)
                } else {
                    format_uri_list(&local_paths)
                };
                let mut f = std::fs::File::from(fd);
                let _ = f.write_all(payload.as_bytes());
                let _ = f.flush();
            })
            .ok();
    }
}

fn run_wl_lazy_clip_thread(
    cmd_rx: mpsc::Receiver<LazyClipCmd>,
    mut wake_rx: UnixStream,
    owns_offer: Arc<AtomicBool>,
    clip_mgr: Arc<ClipboardSyncManager>,
    conn: Connection,
    cache_dir: PathBuf,
    rt: tokio::runtime::Handle,
) -> anyhow::Result<()> {
    let wl = WlConnection::connect_to_env()?;
    let (globals, mut queue) = registry_queue_init::<WlClipApp>(&wl)?;
    let qh = queue.handle();

    let mgr = globals
        .bind::<ExtDataControlManagerV1, _, _>(&qh, 1..=1, ())
        .map(MgrBackend::Ext)
        .or_else(|_| {
            globals
                .bind::<ZwlrDataControlManagerV1, _, _>(&qh, 1..=2, ())
                .map(MgrBackend::Wlr)
        })
        .ok();
    let Some(mgr) = mgr else {
        tracing::debug!("compositor exposes neither ext nor wlr data_control manager");
        return Ok(());
    };
    let seat = globals.bind::<wl_seat::WlSeat, _, _>(&qh, 1..=9, ())?;
    let dev = match &mgr {
        MgrBackend::Ext(m) => DevBackend::Ext(m.get_data_device(&seat, &qh, ())),
        MgrBackend::Wlr(m) => DevBackend::Wlr(m.get_data_device(&seat, &qh, ())),
    };

    let mut app = WlClipApp {
        mgr: Some(mgr),
        device: Some(dev),
        source: None,
        active_offer: Arc::new(Mutex::new(None)),
        owns_offer,
        clip_mgr,
        conn,
        cache_dir,
        rt,
    };
    queue.roundtrip(&mut app)?;

    loop {
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                LazyClipCmd::SetOffer { offer_id, files } => app.set_offer(&qh, offer_id, files),
                LazyClipCmd::ClearOffer => app.clear_offer(),
                LazyClipCmd::Stop => {
                    app.clear_offer();
                    let _ = wl.flush();
                    return Ok(());
                }
            }
        }
        queue.dispatch_pending(&mut app)?;
        let _ = wl.flush();

        if let Some(guard) = wl.prepare_read() {
            let wl_fd = wl.as_fd();
            let wk_fd = wake_rx.as_fd();
            let mut fds = [
                PollFd::new(&wl_fd, PollFlags::IN),
                PollFd::new(&wk_fd, PollFlags::IN),
            ];
            let ts = Timespec {
                tv_sec: 0,
                tv_nsec: 200_000_000,
            };
            let _ = poll(&mut fds, Some(&ts));
            let wl_ready = !fds[0].revents().is_empty();
            drop(fds);
            if wl_ready {
                let _ = guard.read();
            } else {
                drop(guard);
            }
            let mut drain = [0u8; 64];
            while wake_rx.read(&mut drain).is_ok() {}
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for WlClipApp {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &WlConnection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for WlClipApp {
    fn event(
        _: &mut Self,
        _: &wl_seat::WlSeat,
        _: wl_seat::Event,
        _: &(),
        _: &WlConnection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ExtDataControlManagerV1, ()> for WlClipApp {
    fn event(
        _: &mut Self,
        _: &ExtDataControlManagerV1,
        _: <ExtDataControlManagerV1 as Proxy>::Event,
        _: &(),
        _: &WlConnection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwlrDataControlManagerV1, ()> for WlClipApp {
    fn event(
        _: &mut Self,
        _: &ZwlrDataControlManagerV1,
        _: <ZwlrDataControlManagerV1 as Proxy>::Event,
        _: &(),
        _: &WlConnection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ExtDataControlOfferV1, ()> for WlClipApp {
    fn event(
        _: &mut Self,
        _: &ExtDataControlOfferV1,
        _: ext_data_control_offer_v1::Event,
        _: &(),
        _: &WlConnection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwlrDataControlOfferV1, ()> for WlClipApp {
    fn event(
        _: &mut Self,
        _: &ZwlrDataControlOfferV1,
        _: zwlr_data_control_offer_v1::Event,
        _: &(),
        _: &WlConnection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ExtDataControlDeviceV1, ()> for WlClipApp {
    fn event(
        _: &mut Self,
        _: &ExtDataControlDeviceV1,
        event: ext_data_control_device_v1::Event,
        _: &(),
        _: &WlConnection,
        _: &QueueHandle<Self>,
    ) {
        if let ext_data_control_device_v1::Event::DataOffer { id } = event {
            id.destroy();
        }
    }

    event_created_child!(WlClipApp, ExtDataControlDeviceV1, [
        ext_data_control_device_v1::EVT_DATA_OFFER_OPCODE => (ExtDataControlOfferV1, ()),
    ]);
}

impl Dispatch<ZwlrDataControlDeviceV1, ()> for WlClipApp {
    fn event(
        _: &mut Self,
        _: &ZwlrDataControlDeviceV1,
        event: zwlr_data_control_device_v1::Event,
        _: &(),
        _: &WlConnection,
        _: &QueueHandle<Self>,
    ) {
        if let zwlr_data_control_device_v1::Event::DataOffer { id } = event {
            id.destroy();
        }
    }

    event_created_child!(WlClipApp, ZwlrDataControlDeviceV1, [
        zwlr_data_control_device_v1::EVT_DATA_OFFER_OPCODE => (ZwlrDataControlOfferV1, ()),
    ]);
}

impl Dispatch<ExtDataControlSourceV1, ()> for WlClipApp {
    fn event(
        state: &mut Self,
        proxy: &ExtDataControlSourceV1,
        event: ext_data_control_source_v1::Event,
        _: &(),
        _: &WlConnection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ext_data_control_source_v1::Event::Send { mime_type, fd } => {
                if state.source.as_ref().is_some_and(|s| s.id_eq_ext(proxy)) {
                    state.handle_send(mime_type, fd);
                }
            }
            ext_data_control_source_v1::Event::Cancelled => {
                proxy.destroy();
                if state.source.as_ref().is_some_and(|s| s.id_eq_ext(proxy)) {
                    state.source = None;
                    *state.active_offer.lock().unwrap() = None;
                    state.owns_offer.store(false, Ordering::Relaxed);
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwlrDataControlSourceV1, ()> for WlClipApp {
    fn event(
        state: &mut Self,
        proxy: &ZwlrDataControlSourceV1,
        event: zwlr_data_control_source_v1::Event,
        _: &(),
        _: &WlConnection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_data_control_source_v1::Event::Send { mime_type, fd } => {
                if state.source.as_ref().is_some_and(|s| s.id_eq_wlr(proxy)) {
                    state.handle_send(mime_type, fd);
                }
            }
            zwlr_data_control_source_v1::Event::Cancelled => {
                proxy.destroy();
                if state.source.as_ref().is_some_and(|s| s.id_eq_wlr(proxy)) {
                    state.source = None;
                    *state.active_offer.lock().unwrap() = None;
                    state.owns_offer.store(false, Ordering::Relaxed);
                }
            }
            _ => {}
        }
    }
}
