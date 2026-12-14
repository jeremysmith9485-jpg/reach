#![allow(dead_code)]

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use bytes::Bytes;
use eframe::egui;
use hdrhistogram::Histogram;
use iroh::{EndpointAddr, EndpointId, RelayUrl, TransportAddr};
use reach_media::audio::{peak_dbfs, AudioOpusDecoder};
use reach_media::{create_decoder_with_size, supported_client_codecs, BgraFrame};
use reach_net::fec::Reassembler;
use reach_net::hosts::PerHostSettings;
use reach_net::ticket::ConnectionTicket;
use reach_proto::control::{
    encode_frame, ClientCaps, ClientMsg, Codec, DisplayRequest, FrameDecoder, HostMsg,
    MouseButton,
};
use reach_proto::datagram::{self, AudioHeader, DatagramKind, MouseAbs};

use crate::state::SharedHandle;
use crate::win::audio::WasapiPlayer;
use crate::win::test_card::TestCardController;

fn viewer_viewport_id() -> egui::ViewportId {
    egui::ViewportId::from_hash_of("reach_win_stream_viewer")
}

enum ToNet {
    Ctrl(ClientMsg),
    MouseAbs(MouseAbs),
    MuteSpeakers(bool),
}

#[derive(Clone)]
struct ViewerShared {
    title: String,
    is_local_loopback: bool,
    connected: bool,
    error: Option<String>,
    decoder_name: String,
    codec: Option<Codec>,
    stream_size: (u32, u32),
    resize_frozen: bool,
    fps: u64,
    decode_p50_ms: f64,
    decode_p99_ms: f64,
    rtt_ms: f64,
    fec_recovered: u64,
    frames_lost: u64,
    audio_pkts_s: u64,
    audio_peak_dbfs: f32,
    latest_seq: u64,
    latest_image: Option<egui::ColorImage>,
    path: crate::net_cfg::PathSummary,
    stats_line: String,
}

impl Default for ViewerShared {
    fn default() -> Self {
        Self {
            title: "Reach Stream Viewer".into(),
            is_local_loopback: false,
            connected: false,
            error: None,
            decoder_name: "initializing...".into(),
            codec: None,
            stream_size: (0, 0),
            resize_frozen: false,
            fps: 0,
            decode_p50_ms: 0.0,
            decode_p99_ms: 0.0,
            rtt_ms: 0.0,
            fec_recovered: 0,
            frames_lost: 0,
            audio_pkts_s: 0,
            audio_peak_dbfs: -120.0,
            latest_seq: 0,
            latest_image: None,
            path: Default::default(),
            stats_line: "Connecting...".into(),
        }
    }
}

struct UiState {
    forward_input: bool,
    mute_speakers: bool,
    show_overlay: bool,
    use_test_card: bool,
    simulate_fullscreen: bool,
    live_resize: bool,
    target_device: String,
    test_card: Option<TestCardController>,
    tex: Option<egui::TextureHandle>,
    tex_seq: u64,
    last_phys: (u32, u32),
    last_sent_req: Option<DisplayRequest>,
    last_resize_at: Option<Instant>,
    abs_seq: u32,
    held_keys: HashSet<u16>,
    was_focused: bool,
}

pub struct WinViewerController {
    v_shared: Arc<Mutex<ViewerShared>>,
    ui_state: Arc<Mutex<UiState>>,
    to_net: mpsc::Sender<ToNet>,
    stop: Arc<AtomicBool>,
    closed: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl WinViewerController {
    pub fn start(
        ticket: ConnectionTicket,
        is_local_loopback: bool,
        prefs: PerHostSettings,
        target_device: String,
        shared: SharedHandle,
        ctx: egui::Context,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let closed = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel::<ToNet>();

        let v_shared = Arc::new(Mutex::new(ViewerShared {
            title: if is_local_loopback {
                format!("Reach Local Test Viewer — {}", ticket.host_name)
            } else {
                format!("Reach — {}", ticket.host_name)
            },
            is_local_loopback,
            ..Default::default()
        }));

        let test_card = if is_local_loopback {
            Some(TestCardController::start(target_device.clone()))
        } else {
            None
        };

        let mute_initial = is_local_loopback || !prefs.audio_enabled;
        let ui_state = Arc::new(Mutex::new(UiState {
            forward_input: !is_local_loopback,
            mute_speakers: mute_initial,
            show_overlay: true,
            use_test_card: is_local_loopback,
            simulate_fullscreen: false,
            live_resize: prefs.live_resize,
            target_device,
            test_card,
            tex: None,
            tex_seq: 0,
            last_phys: (1280, 720),
            last_sent_req: None,
            last_resize_at: None,
            abs_seq: 0,
            held_keys: HashSet::new(),
            was_focused: false,
        }));

        if let Ok(mut g) = shared.lock() {
            g.viewer_open = true;
            g.streaming_client = true;
            g.client_status_line = format!("Connecting to {}...", ticket.host_name);
        }

        let stop_bg = stop.clone();
        let closed_bg = closed.clone();
        let vs_bg = v_shared.clone();
        let shared_bg = shared.clone();
        let ctx_bg = ctx.clone();

        let thread = std::thread::Builder::new()
            .name("reach-win-viewer".into())
            .spawn(move || {
                let rt = match tokio::runtime::Runtime::new() {
                    Ok(r) => r,
                    Err(e) => {
                        if let Ok(mut g) = vs_bg.lock() {
                            g.error = Some(format!("{e:#}"));
                        }
                        closed_bg.store(true, Ordering::Relaxed);
                        return;
                    }
                };
                if let Err(e) = rt.block_on(run_viewer_client(
                    ticket,
                    is_local_loopback,
                    prefs,
                    mute_initial,
                    rx,
                    stop_bg,
                    closed_bg.clone(),
                    vs_bg.clone(),
                    shared_bg.clone(),
                    ctx_bg.clone(),
                )) {
                    tracing::warn!("Windows viewer exited: {e:#}");
                    if let Ok(mut g) = vs_bg.lock() {
                        g.error = Some(format!("{e:#}"));
                        g.stats_line = format!("Disconnected: {e}");
                    }
                    if let Ok(mut sg) = shared_bg.lock() {
                        sg.client_status_line = format!("Viewer disconnected: {e}");
                    }
                }
                if let Ok(mut sg) = shared_bg.lock() {
                    sg.streaming_client = false;
                    sg.viewer_open = false;
                }
                ctx_bg.request_repaint();
                ctx_bg.request_repaint_of(viewer_viewport_id());
            })
            .ok();

        ctx.request_repaint_of(viewer_viewport_id());
        Self { v_shared, ui_state, to_net: tx, stop, closed, thread }
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Relaxed)
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.closed.store(true, Ordering::Relaxed);
        let _ = self.to_net.send(ToNet::Ctrl(ClientMsg::ReleaseAll));
        let _ = self.to_net.send(ToNet::Ctrl(ClientMsg::Goodbye));
        if let Ok(mut u) = self.ui_state.lock() {
            if let Some(mut tc) = u.test_card.take() {
                tc.stop();
            }
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }

    pub fn show_viewport(&mut self, ctx: &egui::Context, shared: &SharedHandle) {
        if self.closed.load(Ordering::Relaxed) {
            return;
        }
        let title = self.v_shared.lock().map(|g| g.title.clone()).unwrap_or_else(|_| "Reach".into());
        let builder = egui::ViewportBuilder::default()
            .with_title(title)
            .with_inner_size([1120.0, 680.0])
            .with_min_inner_size([480.0, 320.0]);

        let vs = self.v_shared.clone();
        let us = self.ui_state.clone();
        let to_net = self.to_net.clone();
        let stop = self.stop.clone();
        let closed = self.closed.clone();
        let shared_c = shared.clone();

        ctx.show_viewport_deferred(viewer_viewport_id(), builder, move |ui, _class| {
            let vctx = ui.ctx().clone();
            vctx.request_repaint_after(Duration::from_millis(16));

            if vctx.input(|i| i.viewport().close_requested()) {
                stop.store(true, Ordering::Relaxed);
                closed.store(true, Ordering::Relaxed);
                if let Ok(mut u) = us.lock() {
                    if let Some(mut tc) = u.test_card.take() {
                        tc.stop();
                    }
                }
                if let Ok(mut sg) = shared_c.lock() {
                    sg.viewer_open = false;
                    sg.streaming_client = false;
                }
                vctx.request_repaint();
                return;
            }

            // Keyboard shortcuts scoped to viewer window.
            let (ctrl_alt_s, ctrl_alt_i, ctrl_alt_z, ctrl_alt_r) = vctx.input(|i| {
                let ca = i.modifiers.ctrl && i.modifiers.alt;
                (
                    ca && i.key_pressed(egui::Key::S),
                    ca && i.key_pressed(egui::Key::I),
                    ca && i.key_pressed(egui::Key::Z),
                    ca && i.key_pressed(egui::Key::R),
                )
            });

            if ctrl_alt_r {
                let _ = to_net.send(ToNet::Ctrl(ClientMsg::ForceResize));
            }

            let (mut snap, new_img) = {
                let mut g = vs.lock().unwrap();
                let img = g.latest_image.take();
                (g.clone(), img)
            };
            let _ = &mut snap;
            let mut u = us.lock().unwrap();
            if ctrl_alt_s {
                u.show_overlay = !u.show_overlay;
            }
            if ctrl_alt_i {
                u.forward_input = !u.forward_input;
                if !u.forward_input {
                    release_held(&mut u.held_keys, &to_net);
                }
            }
            if ctrl_alt_z {
                u.forward_input = false;
                release_held(&mut u.held_keys, &to_net);
            }

            // Sync latest decoded frame to GPU texture.
            if snap.latest_seq != u.tex_seq {
                if let Some(img) = new_img {
                    match &mut u.tex {
                        Some(tex) => tex.set(img, egui::TextureOptions::LINEAR),
                        None => {
                            u.tex = Some(vctx.load_texture(
                                "reach_stream_frame",
                                img,
                                egui::TextureOptions::LINEAR,
                            ));
                        }
                    }
                    u.tex_seq = snap.latest_seq;
                }
            }

            egui::Panel::top("viewer_toolbar").show(ui, |ui| {
                ui.add_space(2.0);
                ui.horizontal_wrapped(|ui| {
                    if snap.error.is_some() {
                        ui.colored_label(egui::Color32::LIGHT_RED, &snap.stats_line);
                    } else {
                        ui.monospace(&snap.stats_line);
                    }
                    if snap.path.is_known() {
                        ui.separator();
                        let (pcol, ptext) = match snap.path.kind {
                            crate::net_cfg::PathKind::Direct => (
                                egui::Color32::from_rgb(70, 210, 115),
                                format!("● {}", snap.path.short_badge),
                            ),
                            crate::net_cfg::PathKind::Relay => (
                                egui::Color32::from_rgb(245, 180, 65),
                                format!("● {}", snap.path.short_badge),
                            ),
                            crate::net_cfg::PathKind::Unknown => {
                                (egui::Color32::LIGHT_GRAY, snap.path.short_badge.clone())
                            }
                        };
                        ui.colored_label(pcol, ptext);
                    }
                    ui.separator();

                    // Live Audio VU Meter (-60 dBFS .. 0 dBFS)
                    let level = ((snap.audio_peak_dbfs + 60.0) / 60.0).clamp(0.0, 1.0);
                    ui.label("Audio:");
                    ui.add(
                        egui::ProgressBar::new(level)
                            .desired_width(64.0)
                            .fill(egui::Color32::from_rgb(70, 200, 110)),
                    );
                    if ui.checkbox(&mut u.mute_speakers, "Mute Speakers").changed() {
                        let _ = to_net.send(ToNet::MuteSpeakers(u.mute_speakers));
                    }

                    if snap.resize_frozen {
                        ui.separator();
                        ui.colored_label(
                            egui::Color32::from_rgb(245, 175, 55),
                            "❄ Resize Frozen (Fullscreen App)",
                        );
                        if ui.button("Force Resize Now (Ctrl+Alt+R)").clicked() {
                            let _ = to_net.send(ToNet::Ctrl(ClientMsg::ForceResize));
                        }
                    }

                    ui.separator();
                    if ui.checkbox(&mut u.forward_input, "Forward Input (Ctrl+Alt+I)").changed()
                        && !u.forward_input
                    {
                        release_held(&mut u.held_keys, &to_net);
                    }
                    ui.checkbox(&mut u.show_overlay, "Stats Overlay (Ctrl+Alt+S)");

                    if snap.is_local_loopback {
                        ui.separator();
                        if ui.checkbox(&mut u.use_test_card, "Virtual Test Card").changed() {
                            if u.use_test_card {
                                u.test_card =
                                    Some(TestCardController::start(u.target_device.clone()));
                            } else {
                                if let Some(mut tc) = u.test_card.take() {
                                    tc.stop();
                                }
                                u.simulate_fullscreen = false;
                            }
                        }
                        if u.use_test_card
                            && ui.checkbox(&mut u.simulate_fullscreen, "Simulate Fullscreen Game").changed()
                        {
                            if let Some(tc) = &u.test_card {
                                tc.set_fullscreen(u.simulate_fullscreen);
                            }
                        }
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let disc = egui::Button::new("Disconnect")
                            .fill(egui::Color32::from_rgb(175, 55, 55));
                        if ui.add(disc).clicked() {
                            stop.store(true, Ordering::Relaxed);
                            closed.store(true, Ordering::Relaxed);
                            if let Some(mut tc) = u.test_card.take() {
                                tc.stop();
                            }
                        }
                    });
                });
                ui.add_space(2.0);
            });

            egui::CentralPanel::default()
                .frame(egui::Frame::NONE.fill(egui::Color32::BLACK))
                .show(ui, |ui| {
                    let avail = ui.available_rect_before_wrap();
                    let ppp = vctx.pixels_per_point();
                    let pw = ((avail.width() * ppp).round() as u32 & !1).clamp(640, 7680);
                    let ph = ((avail.height() * ppp).round() as u32 & !1).clamp(480, 4320);

                    if u.live_resize {
                        if (pw, ph) != u.last_phys {
                            u.last_phys = (pw, ph);
                            u.last_resize_at = Some(Instant::now());
                        }
                        if let Some(at) = u.last_resize_at {
                            if at.elapsed() >= Duration::from_millis(250) {
                                u.last_resize_at = None;
                                let req = DisplayRequest {
                                    width: pw,
                                    height: ph,
                                    scale_permille: (ppp * 1000.0).round() as u16,
                                    refresh_mhz: 60_000,
                                };
                                if u.last_sent_req != Some(req) {
                                    u.last_sent_req = Some(req);
                                    let _ = to_net.send(ToNet::Ctrl(ClientMsg::Resize(req)));
                                }
                            }
                        }
                    }

                    let draw_rect = if let Some(tex) = &u.tex {
                        let dst = if snap.resize_frozen && snap.stream_size.0 > 0 && snap.stream_size.1 > 0 {
                            fit_aspect(avail, snap.stream_size.0 as f32, snap.stream_size.1 as f32)
                        } else {
                            avail
                        };
                        ui.painter().image(
                            tex.id(),
                            dst,
                            egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                            egui::Color32::WHITE,
                        );
                        dst
                    } else {
                        ui.painter().text(
                            avail.center(),
                            egui::Align2::CENTER_CENTER,
                            snap.error.as_deref().unwrap_or("Waiting for first video frame..."),
                            egui::FontId::proportional(18.0),
                            egui::Color32::LIGHT_GRAY,
                        );
                        avail
                    };

                    if u.show_overlay {
                        let path_str = if snap.path.is_known() {
                            &snap.path.label
                        } else {
                            "Negotiating"
                        };
                        let overlay = format!(
                            "{} | {:?} {}x{} | {} fps | dec p50 {:.2}ms p99 {:.2}ms\nPath: {} | RTT {:.1}ms | FEC rec {} lost {} | audio {} pkt/s ({:.1} dBFS){}",
                            snap.decoder_name,
                            snap.codec.unwrap_or(Codec::Hevc),
                            snap.stream_size.0,
                            snap.stream_size.1,
                            snap.fps,
                            snap.decode_p50_ms,
                            snap.decode_p99_ms,
                            path_str,
                            snap.rtt_ms,
                            snap.fec_recovered,
                            snap.frames_lost,
                            snap.audio_pkts_s,
                            snap.audio_peak_dbfs,
                            if snap.resize_frozen { " | FROZEN (Fullscreen)" } else { "" },
                        );
                        let box_pos = avail.min + egui::vec2(12.0, 12.0);
                        let galley = ui.painter().layout_no_wrap(
                            overlay,
                            egui::FontId::monospace(12.0),
                            egui::Color32::WHITE,
                        );
                        let pad = egui::vec2(10.0, 6.0);
                        let bg_rect = egui::Rect::from_min_size(box_pos, galley.size() + pad * 2.0);
                        ui.painter().rect_filled(
                            bg_rect,
                            6.0,
                            egui::Color32::from_rgba_unmultiplied(15, 18, 26, 205),
                        );
                        ui.painter().galley(box_pos + pad, galley, egui::Color32::WHITE);
                    }

                    // Handle OS drag-and-drop onto the stream viewer window -> WindowDrop (Inbox + CF_HDROP).
                    let (hovered_files, dropped_files): (usize, Vec<std::path::PathBuf>) =
                        vctx.input(|i| {
                            (
                                i.raw.hovered_files.len(),
                                i.raw
                                    .dropped_files
                                    .iter()
                                    .map(|df| df.path().to_path_buf())
                                    .filter(|p| p.is_file())
                                    .collect(),
                            )
                        });
                    if hovered_files > 0 {
                        let banner =
                            format!("Drop {hovered_files} file(s) to send to Host Inbox & CF_HDROP");
                        let bp = avail.center() - egui::vec2(180.0, 20.0);
                        ui.painter().rect_filled(
                            egui::Rect::from_min_size(bp, egui::vec2(360.0, 40.0)),
                            8.0,
                            egui::Color32::from_rgba_unmultiplied(30, 95, 175, 225),
                        );
                        ui.painter().text(
                            avail.center(),
                            egui::Align2::CENTER_CENTER,
                            banner,
                            egui::FontId::proportional(15.0),
                            egui::Color32::WHITE,
                        );
                    }
                    if !dropped_files.is_empty() {
                        if !snap.is_local_loopback {
                            if let Some(mgr) =
                                shared_c.lock().ok().and_then(|sg| sg.file_mgr.clone())
                            {
                                if let Some((offer_id, entries)) =
                                    mgr.clipboard().register_local_file_offer(&dropped_files)
                                {
                                    let pos = vctx
                                        .input(|i| i.pointer.latest_pos())
                                        .unwrap_or_else(|| draw_rect.center());
                                    let nx = ((pos.x - draw_rect.left())
                                        / draw_rect.width().max(1.0))
                                    .clamp(0.0, 1.0);
                                    let ny = ((pos.y - draw_rect.top())
                                        / draw_rect.height().max(1.0))
                                    .clamp(0.0, 1.0);
                                    let x_norm = (nx * 65535.0) as u16;
                                    let y_norm = (ny * 65535.0) as u16;
                                    let files = entries
                                        .into_iter()
                                        .map(|e| reach_proto::control::DragFileMeta {
                                            id: e.id,
                                            name: e.name,
                                            size: e.size,
                                            modified_unix: e.modified_unix,
                                        })
                                        .collect();
                                    let _ = to_net.send(ToNet::Ctrl(ClientMsg::DragInEnter {
                                        offer_id,
                                        files,
                                        x_norm,
                                        y_norm,
                                    }));
                                    let _ = to_net.send(ToNet::Ctrl(ClientMsg::DragInDrop {
                                        x_norm,
                                        y_norm,
                                    }));
                                }
                            }
                        } else if let Some(ftx) =
                            shared_c.lock().ok().and_then(|sg| sg.client_file_tx.clone())
                        {
                            for path in dropped_files {
                                let _ = ftx.send(crate::net_cfg::OutboundFileRequest {
                                    path,
                                    purpose: reach_files::FileTransferPurpose::WindowDrop,
                                });
                            }
                        }
                    }

                    // Input forwarding when enabled and cursor/focus is in the stream area.
                    let focused = vctx.input(|i| i.focused);
                    if !focused && u.was_focused {
                        release_held(&mut u.held_keys, &to_net);
                    }
                    u.was_focused = focused;

                    if u.forward_input && focused && !ctrl_alt_i && !ctrl_alt_z && !ctrl_alt_s && !ctrl_alt_r {
                        let resp = ui.interact(
                            draw_rect,
                            ui.scope_id().with("reach_video_surface"),
                            egui::Sense::click_and_drag(),
                        );
                        let hovered = resp.hovered() || resp.dragged();
                        let events = vctx.input(|i| i.raw.events.clone());
                        for ev in events {
                            match ev {
                                egui::Event::PointerMoved(pos) if hovered => {
                                    let nx = ((pos.x - draw_rect.left()) / draw_rect.width().max(1.0)).clamp(0.0, 1.0);
                                    let ny = ((pos.y - draw_rect.top()) / draw_rect.height().max(1.0)).clamp(0.0, 1.0);
                                    u.abs_seq = u.abs_seq.wrapping_add(1);
                                    let _ = to_net.send(ToNet::MouseAbs(MouseAbs {
                                        seq: u.abs_seq,
                                        x: (nx * 65535.0) as u16,
                                        y: (ny * 65535.0) as u16,
                                    }));
                                }
                                egui::Event::PointerButton { pos, button, pressed, .. }
                                    if hovered && draw_rect.contains(pos) =>
                                {
                                    let mb = match button {
                                        egui::PointerButton::Primary => Some(MouseButton::Left),
                                        egui::PointerButton::Secondary => Some(MouseButton::Right),
                                        egui::PointerButton::Middle => Some(MouseButton::Middle),
                                        egui::PointerButton::Extra1 => Some(MouseButton::Back),
                                        egui::PointerButton::Extra2 => Some(MouseButton::Forward),
                                    };
                                    if let Some(b) = mb {
                                        let _ = to_net.send(ToNet::Ctrl(ClientMsg::Button {
                                            button: b,
                                            down: pressed,
                                        }));
                                    }
                                }
                                egui::Event::MouseWheel { delta, unit, .. } if hovered => {
                                    let scale = match unit {
                                        egui::MouseWheelUnit::Point => 2.5,
                                        egui::MouseWheelUnit::Line => 120.0,
                                        egui::MouseWheelUnit::Page => 360.0,
                                    };
                                    let dx = (delta.x * scale) as i32;
                                    let dy = (delta.y * scale) as i32;
                                    if dx != 0 || dy != 0 {
                                        let _ = to_net.send(ToNet::Ctrl(ClientMsg::Scroll { dx, dy }));
                                    }
                                }
                                egui::Event::Key { key, physical_key, pressed, repeat, .. } if !repeat => {
                                    let k = physical_key.unwrap_or(key);
                                    if let Some(hid) = egui_key_to_hid(k) {
                                        if pressed {
                                            u.held_keys.insert(hid);
                                        } else {
                                            u.held_keys.remove(&hid);
                                        }
                                        let _ = to_net.send(ToNet::Ctrl(ClientMsg::Key {
                                            usage: hid,
                                            down: pressed,
                                        }));
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                });
        });
    }
}

impl Drop for WinViewerController {
    fn drop(&mut self) {
        self.stop();
    }
}

fn release_held(held: &mut HashSet<u16>, to_net: &mpsc::Sender<ToNet>) {
    if !held.is_empty() {
        held.clear();
        let _ = to_net.send(ToNet::Ctrl(ClientMsg::ReleaseAll));
    }
}

fn fit_aspect(bounds: egui::Rect, sw: f32, sh: f32) -> egui::Rect {
    let bw = bounds.width().max(1.0);
    let bh = bounds.height().max(1.0);
    let scale = (bw / sw).min(bh / sh);
    let rw = sw * scale;
    let rh = sh * scale;
    egui::Rect::from_center_size(bounds.center(), egui::vec2(rw, rh))
}

async fn run_viewer_client(
    ticket: ConnectionTicket,
    is_local_loopback: bool,
    prefs: PerHostSettings,
    mute_initial: bool,
    from_ui: mpsc::Receiver<ToNet>,
    stop: Arc<AtomicBool>,
    closed: Arc<AtomicBool>,
    vs: Arc<Mutex<ViewerShared>>,
    shared: SharedHandle,
    egui_ctx: egui::Context,
) -> Result<()> {
    let codecs = prefs.codec.apply_to_supported(&supported_client_codecs());
    tracing::info!("Windows viewer advertising codecs: {codecs:?} ({})", prefs.presentation.short_tag());

    let client_key =
        crate::identity::client_secret_key_for_target(&ticket.endpoint_id, is_local_loopback);
    let (builder, relay_label) = crate::net_cfg::endpoint_builder(false);
    tracing::info!("Windows viewer relay mode: {relay_label}");
    let ep = builder
        .secret_key(client_key)
        .alpns(vec![reach_proto::ALPN.to_vec()])
        .bind()
        .await
        .context("bind viewer iroh endpoint")?;
    let _ = tokio::time::timeout(Duration::from_secs(3), ep.online()).await;

    let ticket_for_auth = ticket.clone();
    let id: EndpointId = ticket.endpoint_id.parse().context("parse host endpoint_id")?;
    let mut t_addrs: Vec<TransportAddr> = ticket.addrs.into_iter().map(TransportAddr::Ip).collect();
    if let Some(r) = ticket.relay_url.and_then(|s| s.parse::<RelayUrl>().ok()) {
        t_addrs.push(TransportAddr::Relay(r));
    }
    let target = if t_addrs.is_empty() {
        EndpointAddr::from(id)
    } else {
        EndpointAddr::from_parts(id, t_addrs)
    };

    let conn = ep.connect(target, reach_proto::ALPN).await.context("connect to host")?;
    let initial_path = crate::net_cfg::describe_connection_path(&conn);
    if let Ok(mut g) = vs.lock() {
        g.connected = true;
        g.path = initial_path.clone();
        g.stats_line = format!("Connected to {} ({}) — waiting for stream...", ticket.host_name, initial_path.label);
    }
    if let Ok(mut sg) = shared.lock() {
        sg.client_path = initial_path;
        sg.client_status_line = format!("Viewer connected to {}", ticket.host_name);
    }

    let (mut send_stream, mut recv_stream) = conn.open_bi().await.context("open_bi control")?;
    let hello = ClientMsg::Hello {
        version: reach_proto::PROTOCOL_VERSION,
        caps: ClientCaps {
            codecs,
            max_width: 7680,
            max_height: 4320,
            cursor_forwarding: false,
            relative_mouse: false,
        },
        display: DisplayRequest {
            width: 1280,
            height: 720,
            scale_permille: 1000,
            refresh_mhz: 60_000,
        },
    };
    let mut wire = Vec::new();
    encode_frame(&hello, &mut wire)?;
    encode_frame(
        &ClientMsg::SetStreamPrefs {
            max_bitrate_mbps: prefs.max_bitrate_mbps,
            live_resize: prefs.live_resize,
        },
        &mut wire,
    )?;
    send_stream.write_all(&wire).await?;

    let epoch = Instant::now();
    let rtt_us = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let fec_rec_atomic = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let fec_lost_atomic = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let audio_pkts_atomic = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let audio_peak_bits = Arc::new(std::sync::atomic::AtomicU32::new((-120.0f32).to_bits()));

    // WASAPI speaker player (started muted in local loopback mode so there's no echo).
    let player = Arc::new(WasapiPlayer::start(mute_initial).ok());
    let (ctrl_tx, mut ctrl_rx) = tokio::sync::mpsc::unbounded_channel::<ClientMsg>();
    let file_bridge = shared
        .lock()
        .ok()
        .and_then(|g| g.file_mgr.clone())
        .map(|mgr| {
            mgr.set_allow_incoming(prefs.allow_files);
            mgr.clipboard().set_enabled(prefs.allow_clipboard);
            let (tx, bridge) = crate::net_cfg::FileSessionBridge::start(
                mgr,
                conn.clone(),
                stop.clone(),
                Some(egui_ctx.clone()),
                !is_local_loopback,
            );
            if let Ok(mut sg) = shared.lock() {
                sg.client_file_tx = Some(tx);
            }
            bridge
        });

    // Outbound UI -> net thread.
    let stop_tx = stop.clone();
    let conn_tx = conn.clone();
    let ctrl_tx_c = ctrl_tx.clone();
    let player_mute = player.clone();
    std::thread::Builder::new()
        .name("reach-viewer-tx".into())
        .spawn(move || {
            let mut dgram = Vec::with_capacity(64);
            while !stop_tx.load(Ordering::Relaxed) {
                match from_ui.recv_timeout(Duration::from_millis(50)) {
                    Ok(ToNet::Ctrl(m)) => {
                        let _ = ctrl_tx_c.send(m);
                    }
                    Ok(ToNet::MouseAbs(m)) => {
                        dgram.clear();
                        m.encode(&mut dgram);
                        let _ = conn_tx.send_datagram(Bytes::copy_from_slice(&dgram));
                    }
                    Ok(ToNet::MuteSpeakers(muted)) => {
                        if let Some(p) = player_mute.as_ref() {
                            p.set_muted(muted);
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
        })?;

    // Control stream writer + 1s RTT Ping.
    let stop_writer = stop.clone();
    let ctrl_ping = ctrl_tx.clone();
    tokio::spawn(async move {
        let mut wire = Vec::with_capacity(512);
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        loop {
            tokio::select! {
                _ = tick.tick() => {
                    let _ = ctrl_ping.send(ClientMsg::Ping { client_ts_us: epoch.elapsed().as_micros() as u64 });
                }
                msg = ctrl_rx.recv() => {
                    let Some(m) = msg else { break };
                    wire.clear();
                    if encode_frame(&m, &mut wire).is_ok() && send_stream.write_all(&wire).await.is_err() {
                        break;
                    }
                }
            }
            if stop_writer.load(Ordering::Relaxed) {
                break;
            }
        }
    });

    // Video decode thread.
    let (vframe_tx, vframe_rx) = mpsc::channel::<(Vec<u8>, u64)>();
    let (vcodec_tx, vcodec_rx) = mpsc::channel::<(Codec, u32, u32)>();
    let stop_vdec = stop.clone();
    let vs_vdec = vs.clone();
    let shared_vdec = shared.clone();
    let ctx_vdec = egui_ctx.clone();
    let rtt_c = rtt_us.clone();
    let fec_rec_c = fec_rec_atomic.clone();
    let fec_lost_c = fec_lost_atomic.clone();
    let apkt_c = audio_pkts_atomic.clone();
    let apeak_c = audio_peak_bits.clone();
    let ctrl_kf = ctrl_tx.clone();
    let conn_vdec = conn.clone();

    let vdec_thread = std::thread::Builder::new()
        .name("reach-viewer-vdec".into())
        .spawn(move || {
            let mut dec: Option<Box<dyn reach_media::VideoDecoder>> = None;
            let mut cur_dim = (0u32, 0u32);
            let mut rgba_buf = Vec::new();
            let mut hist = Histogram::<u64>::new_with_bounds(1, 10_000_000, 3).unwrap();
            let mut fps = 0u64;
            let mut frame_seq = 0u64;
            let mut last_rep = Instant::now();
            let mut last_kf_req = Instant::now() - Duration::from_secs(1);

            while !stop_vdec.load(Ordering::Relaxed) {
                while let Ok((c, w, h)) = vcodec_rx.try_recv() {
                    if dec.as_ref().map(|d| d.codec()) != Some(c) || cur_dim != (w, h) {
                        match create_decoder_with_size(c, w, h) {
                            Ok(d) => {
                                tracing::info!("Windows viewer decoder: {} ({c:?} {w}x{h})", d.name());
                                cur_dim = (w, h);
                                if let Ok(mut g) = vs_vdec.lock() {
                                    g.decoder_name = d.name().to_string();
                                    g.codec = Some(c);
                                    g.stream_size = (w, h);
                                }
                                dec = Some(d);
                                let _ = ctrl_kf.send(ClientMsg::RequestKeyframe);
                                last_kf_req = Instant::now();
                            }
                            Err(e) => {
                                tracing::error!("viewer decoder init failed ({c:?}): {e:#}");
                                if let Ok(mut g) = vs_vdec.lock() {
                                    g.error = Some(format!("{e:#}"));
                                }
                                stop_vdec.store(true, Ordering::Relaxed);
                                return;
                            }
                        }
                    }
                }

                match vframe_rx.recv_timeout(Duration::from_millis(25)) {
                    Ok((data, pts_us)) => {
                        let Some(d) = dec.as_mut() else { continue };
                        let t0 = Instant::now();
                        match d.decode(&data, pts_us) {
                            Ok(Some(bgra)) => {
                                let _ = hist.record(t0.elapsed().as_micros().max(1) as u64);
                                bgra_to_color_image(&bgra, &mut rgba_buf, &mut frame_seq, &vs_vdec);
                                fps += 1;
                                ctx_vdec.request_repaint_of(viewer_viewport_id());
                            }
                            Ok(None) => {}
                            Err(e) => {
                                tracing::warn!("viewer decode error: {e:#}");
                                if last_kf_req.elapsed() >= Duration::from_millis(500) {
                                    let _ = ctrl_kf.send(ClientMsg::RequestKeyframe);
                                    last_kf_req = Instant::now();
                                }
                            }
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }

                if last_rep.elapsed() >= Duration::from_secs(1) {
                    let dec_name = dec.as_ref().map(|d| d.name()).unwrap_or("none");
                    let p50 = hist.value_at_quantile(0.5) as f64 / 1e3;
                    let p99 = hist.value_at_quantile(0.99) as f64 / 1e3;
                    let rtt = rtt_c.load(Ordering::Relaxed) as f64 / 1e3;
                    let fec_r = fec_rec_c.load(Ordering::Relaxed);
                    let fec_l = fec_lost_c.load(Ordering::Relaxed);
                    let apkts = apkt_c.swap(0, Ordering::Relaxed);
                    let apeak = f32::from_bits(apeak_c.swap((-120.0f32).to_bits(), Ordering::Relaxed));
                    let path = crate::net_cfg::describe_connection_path(&conn_vdec);

                    let line = format!(
                        "[{p_lbl}] {dec_name} {}x{} | {fps} fps | dec {p50:.2}/{p99:.2}ms | rtt {rtt:.1}ms | audio {apkts} pkt/s ({apeak:.1} dBFS) | {}",
                        cur_dim.0,
                        cur_dim.1,
                        prefs.presentation.short_tag(),
                        p_lbl = path.label,
                    );
                    reach_log::set_section("Windows Stream Viewer", &line);
                    if let Ok(mut g) = vs_vdec.lock() {
                        g.fps = fps;
                        g.decode_p50_ms = p50;
                        g.decode_p99_ms = p99;
                        g.rtt_ms = rtt;
                        g.fec_recovered = fec_r;
                        g.frames_lost = fec_l;
                        g.audio_pkts_s = apkts;
                        g.audio_peak_dbfs = apeak;
                        g.path = path.clone();
                        g.stats_line = line.clone();
                    }
                    if let Ok(mut sg) = shared_vdec.lock() {
                        sg.client_path = path;
                        sg.client_status_line = line;
                    }
                    ctx_vdec.request_repaint();
                    ctx_vdec.request_repaint_of(viewer_viewport_id());
                    fps = 0;
                    hist.reset();
                    last_rep = Instant::now();
                }
            }
        })?;

    // Audio decode thread.
    let (a_tx, a_rx) = mpsc::channel::<(u32, Vec<u8>)>();
    let stop_adec = stop.clone();
    let player_c = player.clone();
    let apkt_a = audio_pkts_atomic.clone();
    let apeak_a = audio_peak_bits.clone();
    let adec_thread = std::thread::Builder::new()
        .name("reach-viewer-adec".into())
        .spawn(move || {
            let Ok(mut opus) = AudioOpusDecoder::new() else { return };
            let mut pcm = Vec::with_capacity(2048);
            while !stop_adec.load(Ordering::Relaxed) {
                match a_rx.recv_timeout(Duration::from_millis(25)) {
                    Ok((seq, bytes)) => {
                        pcm.clear();
                        if opus.decode_packet(seq, &bytes, &mut pcm).is_ok() && !pcm.is_empty() {
                            let pk = peak_dbfs(&pcm);
                            let prev = f32::from_bits(apeak_a.load(Ordering::Relaxed));
                            if pk > prev {
                                apeak_a.store(pk.to_bits(), Ordering::Relaxed);
                            }
                            apkt_a.fetch_add(1, Ordering::Relaxed);
                            if let Some(p) = player_c.as_ref() {
                                p.push_samples(&pcm);
                            }
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
        })?;

    // Reader loop: control + video/audio datagrams.
    let mut dec_ctrl = FrameDecoder::new();
    let mut ctrl_buf = [0u8; 8192];
    let mut reasm = Reassembler::new();
    let mut last_lost = 0u64;

    while !stop.load(Ordering::Relaxed) {
        tokio::select! {
            r = recv_stream.read(&mut ctrl_buf) => {
                match r {
                    Ok(Some(n)) => {
                        dec_ctrl.push(&ctrl_buf[..n]);
                        while let Ok(Some(msg)) = dec_ctrl.next::<HostMsg>() {
                            match msg {
                                HostMsg::StreamStart { codec, width, height, .. } => {
                                    let _ = vcodec_tx.send((codec, width, height));
                                }
                                HostMsg::ResizeFrozen(frozen) => {
                                    if let Ok(mut g) = vs.lock() {
                                        g.resize_frozen = frozen;
                                    }
                                    egui_ctx.request_repaint_of(viewer_viewport_id());
                                }
                                HostMsg::Pong { client_ts_us, .. } => {
                                    let now_us = epoch.elapsed().as_micros() as u64;
                                    rtt_us.store(now_us.saturating_sub(client_ts_us), Ordering::Relaxed);
                                }
                                HostMsg::TakenOver => {
                                    tracing::info!("session taken over by another device");
                                    if let Ok(mut g) = vs.lock() {
                                        g.error = Some("Session taken over by another device.".into());
                                        g.stats_line = "Taken over by another device".into();
                                    }
                                    if let Ok(mut sg) = shared.lock() {
                                        sg.client_status_line =
                                            "Session taken over by another device".into();
                                    }
                                    stop.store(true, Ordering::Relaxed);
                                    egui_ctx.request_repaint();
                                    egui_ctx.request_repaint_of(viewer_viewport_id());
                                }
                                HostMsg::AuthRequired { host_name, pairing_open, message } => {
                                    tracing::info!("host requires pairing: {message}");
                                    if let Ok(mut sg) = shared.lock() {
                                        sg.auth_prompt = Some(crate::state::AuthPromptState {
                                            ticket: ticket_for_auth.clone(),
                                            host_name,
                                            pairing_open,
                                            message: message.clone(),
                                            prefilled_pin: String::new(),
                                        });
                                        sg.client_status_line = format!("Pairing required: {message}");
                                    }
                                    closed.store(true, Ordering::Relaxed);
                                    stop.store(true, Ordering::Relaxed);
                                    egui_ctx.request_repaint();
                                }
                                HostMsg::Error { message } => {
                                    if let Ok(mut g) = vs.lock() {
                                        g.error = Some(message.clone());
                                        g.stats_line = format!("Host error: {message}");
                                    }
                                    if let Ok(mut sg) = shared.lock() {
                                        sg.client_status_line = format!("Host error: {message}");
                                    }
                                    stop.store(true, Ordering::Relaxed);
                                    egui_ctx.request_repaint();
                                }
                                _ => {}
                            }
                        }
                    }
                    _ => break,
                }
            }
            d = conn.read_datagram() => {
                match d {
                    Ok(bytes) => match datagram::kind_of(&bytes) {
                        Ok(DatagramKind::Video) => {
                            if let Some(frame) = reasm.push(&bytes) {
                                let stats = reasm.stats();
                                fec_rec_atomic.store(stats.frames_recovered, Ordering::Relaxed);
                                fec_lost_atomic.store(stats.frames_lost, Ordering::Relaxed);
                                if stats.frames_lost > last_lost {
                                    last_lost = stats.frames_lost;
                                    let _ = ctrl_tx.send(ClientMsg::RequestKeyframe);
                                }
                                let _ = vframe_tx.send((frame.data, frame.capture_ts_us));
                            }
                        }
                        Ok(DatagramKind::Audio) => {
                            if let Ok((hdr, opus_bytes)) = AudioHeader::decode(&bytes) {
                                let _ = a_tx.send((hdr.seq, opus_bytes.to_vec()));
                            }
                        }
                        _ => {}
                    },
                    Err(_) => break,
                }
            }
        }
    }

    stop.store(true, Ordering::Relaxed);
    drop(vframe_tx);
    drop(a_tx);
    let _ = tokio::task::spawn_blocking(move || {
        let _ = vdec_thread.join();
        let _ = adec_thread.join();
    })
    .await;
    if let Some(fb) = file_bridge {
        fb.stop();
    }
    if let Ok(mut sg) = shared.lock() {
        sg.client_file_tx = None;
        sg.client_path = Default::default();
    }
    ep.close().await;
    Ok(())
}

fn bgra_to_color_image(
    bgra: &BgraFrame,
    rgba_buf: &mut Vec<u8>,
    frame_seq: &mut u64,
    vs: &Mutex<ViewerShared>,
) {
    bgra.to_rgba_bytes(rgba_buf);
    let img = egui::ColorImage::from_rgba_unmultiplied(
        [bgra.width as usize, bgra.height as usize],
        rgba_buf,
    );
    *frame_seq += 1;
    if let Ok(mut g) = vs.lock() {
        g.stream_size = (bgra.width, bgra.height);
        g.latest_seq = *frame_seq;
        g.latest_image = Some(img);
    }
}

fn egui_key_to_hid(k: egui::Key) -> Option<u16> {
    use egui::Key::*;
    Some(match k {
        Escape => 0x29,
        Tab => 0x2B,
        Backspace => 0x2A,
        Enter => 0x28,
        Space => 0x2C,
        Insert => 0x49,
        Delete => 0x4C,
        Home => 0x4A,
        End => 0x4D,
        PageUp => 0x4B,
        PageDown => 0x4E,
        ArrowRight => 0x4F,
        ArrowLeft => 0x50,
        ArrowDown => 0x51,
        ArrowUp => 0x52,
        Minus => 0x2D,
        Equals => 0x2E,
        OpenBracket => 0x2F,
        CloseBracket => 0x30,
        Backslash => 0x31,
        Semicolon => 0x33,
        Quote => 0x34,
        Backtick => 0x35,
        Comma => 0x36,
        Period => 0x37,
        Slash => 0x38,
        Num1 => 0x1E,
        Num2 => 0x1F,
        Num3 => 0x20,
        Num4 => 0x21,
        Num5 => 0x22,
        Num6 => 0x23,
        Num7 => 0x24,
        Num8 => 0x25,
        Num9 => 0x26,
        Num0 => 0x27,
        A => 0x04,
        B => 0x05,
        C => 0x06,
        D => 0x07,
        E => 0x08,
        F => 0x09,
        G => 0x0A,
        H => 0x0B,
        I => 0x0C,
        J => 0x0D,
        K => 0x0E,
        L => 0x0F,
        M => 0x10,
        N => 0x11,
        O => 0x12,
        P => 0x13,
        Q => 0x14,
        R => 0x15,
        S => 0x16,
        T => 0x17,
        U => 0x18,
        V => 0x19,
        W => 0x1A,
        X => 0x1B,
        Y => 0x1C,
        Z => 0x1D,
        F1 => 0x3A,
        F2 => 0x3B,
        F3 => 0x3C,
        F4 => 0x3D,
        F5 => 0x3E,
        F6 => 0x3F,
        F7 => 0x40,
        F8 => 0x41,
        F9 => 0x42,
        F10 => 0x43,
        F11 => 0x44,
        F12 => 0x45,
        _ => return None,
    })
}
