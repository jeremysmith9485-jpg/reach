use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui;
use reach_net::discovery::LanScanner;
use reach_net::hosts::{CodecPref, PerHostSettings, PresentationMode, SavedHostStore};
use reach_net::relay::RelaySettingsStore;
use reach_net::ticket::ConnectionTicket;
use reach_net::trust::{short_id, PairingTicket, TrustedPeerStore};

use crate::net_cfg::PathKind;
use crate::state::HostOnlineState;
#[cfg(windows)]
use crate::state::{CaptureBackend, NetSimPreset};
use crate::state::{CodecChoice, SharedHandle};
use crate::theme::{self, Palette, ThemeMode};

#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tab {
    Host,
    Connect,
    Files,
    Settings,
}

struct WakingHostState {
    endpoint_id: String,
    host_name: String,
    ticket: ConnectionTicket,
    settings: PerHostSettings,
    started_at: Instant,
    cancel: Arc<AtomicBool>,
    status: Arc<Mutex<String>>,
    ready_to_connect: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
}

pub struct ReachApp {
    shared: SharedHandle,
    scanner: LanScanner,
    active_tab: Tab,
    manual_code: String,
    relay_url_input: String,
    clipboard_note: Option<String>,
    exported_path: Option<PathBuf>,
    show_logs: bool,
    expanded_host_settings: Option<String>,
    wol_mac_drafts: HashMap<String, String>,
    waking_host: Option<WakingHostState>,
    custom_app_name: String,
    custom_app_args: String,
    update_checked_on_start: bool,
    update_banner_dismissed: bool,
    theme_mode: ThemeMode,
    ui_scale: f32,
    default_show_hud: bool,
    show_viewer_corner_pill: bool,
    crisp_text_sharpening: bool,
    auto_prompt_link_handoff: bool,
    mic_push_to_talk: bool,
    ptt_hotkey: crate::prefs::PttHotkeyPreset,
    minimize_to_tray: bool,
    start_on_login: bool,
    auto_host_on_launch: bool,
    theme_dirty: bool,
    tray: Option<crate::tray::TrayHandle>,
    last_tray_status: Option<crate::tray::TrayStatus>,
    quitting: bool,
    auto_host_pending: bool,
    hide_to_tray_on_first_frame: bool,
    #[cfg(windows)]
    host_ctrl: Option<crate::win::host::HostController>,
    #[cfg(windows)]
    viewer_ctrl: Option<crate::win::viewer::WinViewerController>,
    #[cfg(windows)]
    open_loopback_when_ready: bool,
    #[cfg(target_os = "linux")]
    hypr_vdd: Option<crate::linux::hyprland::HyprlandVirtualDisplay>,
    #[cfg(target_os = "linux")]
    linux_host_ctrl: Option<crate::linux::host::LinuxHostController>,
    #[cfg(target_os = "linux")]
    hypr_test_w: u32,
    #[cfg(target_os = "linux")]
    hypr_test_h: u32,
    #[cfg(target_os = "linux")]
    hypr_test_scale_pct: u16,
}

impl ReachApp {
    pub fn new(
        shared: SharedHandle,
        ctx: &egui::Context,
        start_minimized: bool,
        cli_auto_host: bool,
    ) -> Self {
        #[cfg(windows)]
        let default_tab = Tab::Host;
        #[cfg(not(windows))]
        let default_tab = Tab::Connect;
        let actual_autostart = crate::autostart::is_enabled();
        let (
            initial_relay,
            theme_mode,
            ui_scale,
            default_show_hud,
            show_viewer_corner_pill,
            crisp_text_sharpening,
            auto_prompt_link_handoff,
            mic_push_to_talk,
            ptt_hotkey,
            minimize_to_tray,
            auto_host_on_launch,
            initial_status,
        ) = {
            let mut g = shared.lock().unwrap();
            if g.ui_prefs.start_on_login != actual_autostart {
                g.ui_prefs.start_on_login = actual_autostart;
                g.ui_prefs.save(&crate::identity::ui_prefs_path());
            }
            let st = crate::tray::TrayStatus {
                hosting: g.hosting,
                service_running: g.service_running,
                peer_connected: g.host_peer.is_some() || g.streaming_client,
                status_label: g.status_badge.clone(),
            };
            (
                g.custom_relay_url.clone(),
                g.ui_prefs.theme_mode_enum(),
                g.ui_prefs.ui_scale,
                g.ui_prefs.default_show_hud,
                g.ui_prefs.show_viewer_corner_pill,
                g.ui_prefs.crisp_text_sharpening,
                g.ui_prefs.auto_prompt_link_handoff,
                g.ui_prefs.mic_push_to_talk,
                crate::prefs::PttHotkeyPreset::from_id(&g.ui_prefs.ptt_hotkey),
                g.ui_prefs.minimize_to_tray,
                g.ui_prefs.auto_host_on_launch,
                st,
            )
        };

        let tray = crate::tray::TrayHandle::spawn(ctx.clone(), initial_status.clone());
        let hide_to_tray_on_first_frame = if start_minimized {
            if tray.is_some() {
                true
            } else {
                tracing::warn!(
                    "--minimized requested, but system tray is unavailable; keeping main window visible"
                );
                false
            }
        } else {
            false
        };
        let last_tray_status = tray.as_ref().map(|_| initial_status);

        Self {
            shared,
            scanner: LanScanner::start(),
            active_tab: default_tab,
            manual_code: String::new(),
            relay_url_input: initial_relay,
            clipboard_note: None,
            exported_path: None,
            show_logs: false,
            expanded_host_settings: None,
            wol_mac_drafts: HashMap::new(),
            waking_host: None,
            custom_app_name: String::new(),
            custom_app_args: String::new(),
            update_checked_on_start: false,
            update_banner_dismissed: false,
            theme_mode,
            ui_scale,
            default_show_hud,
            show_viewer_corner_pill,
            crisp_text_sharpening,
            auto_prompt_link_handoff,
            mic_push_to_talk,
            ptt_hotkey,
            minimize_to_tray,
            start_on_login: actual_autostart,
            auto_host_on_launch,
            theme_dirty: true,
            tray,
            last_tray_status,
            quitting: false,
            auto_host_pending: cli_auto_host || auto_host_on_launch,
            hide_to_tray_on_first_frame,
            #[cfg(windows)]
            host_ctrl: None,
            #[cfg(windows)]
            viewer_ctrl: None,
            #[cfg(windows)]
            open_loopback_when_ready: false,
            #[cfg(target_os = "linux")]
            hypr_vdd: None,
            #[cfg(target_os = "linux")]
            linux_host_ctrl: None,
            #[cfg(target_os = "linux")]
            hypr_test_w: 1920,
            #[cfg(target_os = "linux")]
            hypr_test_h: 1080,
            #[cfg(target_os = "linux")]
            hypr_test_scale_pct: 100,
        }
    }

    #[cfg(windows)]
    fn start_local_loopback_test(&mut self, ctx: &egui::Context) {
        if let Some(v) = &self.viewer_ctrl {
            if !v.is_closed() {
                self.clipboard_note = Some("Local Test Stream Window is already open.".into());
                return;
            }
        }
        let has_virt = self.shared.lock().unwrap().monitors.iter().any(|m| m.is_virtual);
        if !has_virt && self.shared.lock().unwrap().vdd_installed {
            match crate::win::vdd::ensure_virtual_display_active() {
                Ok(_) => crate::win::diag::refresh_system_sections(&self.shared),
                Err(e) => tracing::warn!("could not auto-enable virtual display: {e:#}"),
            }
        }
        let (ticket_opt, loopback_settings) = {
            let g = self.shared.lock().unwrap();
            // Never permanently overwrite saved host settings when launching single-PC loopback test!
            let mut s = g.host_settings.clone();
            s.solo_virtual_display = false;
            if let Some(virt) = g.monitors.iter().find(|m| m.is_virtual) {
                s.target_device = virt.device_name.clone();
            }
            let ticket = if g.service_running {
                g.service_ticket.clone().or_else(|| g.host_ticket.clone())
            } else {
                g.host_ticket.clone()
            };
            (ticket, s)
        };

        if let Some(code) = ticket_opt {
            self.open_loopback_when_ready = false;
            self.launch_win_viewer_code(&code, true, ctx);
        } else if self.shared.lock().unwrap().service_running {
            self.clipboard_note = Some(
                "ReachHost background service is running, wait a moment and click Refresh Displays."
                    .into(),
            );
        } else {
            if !self.shared.lock().unwrap().hosting {
                self.host_ctrl = Some(crate::win::host::HostController::start(
                    self.shared.clone(),
                    loopback_settings,
                    ctx.clone(),
                ));
            }
            self.open_loopback_when_ready = true;
            self.clipboard_note =
                Some("Starting host... Local Test Stream Window will open automatically.".into());
        }
    }

    fn connect_with_ticket(
        &mut self,
        ticket: ConnectionTicket,
        prefs_override: Option<PerHostSettings>,
        is_local_loopback: bool,
        initial_launch_app: Option<crate::state::InitialAppLaunch>,
        ctx: &egui::Context,
    ) {
        let mut effective_prefs = prefs_override.clone().unwrap_or_default();
        if !is_local_loopback {
            if let Ok(mut store) = SavedHostStore::load(crate::identity::saved_hosts_path()) {
                let id = ticket.endpoint_id.clone();
                let is_trusted = self
                    .shared
                    .lock()
                    .unwrap()
                    .trusted_hosts
                    .iter()
                    .any(|t| t.endpoint_id == id);
                if let Ok(saved) = store.upsert_from_ticket(ticket.clone(), is_trusted) {
                    if prefs_override.is_none() {
                        effective_prefs = saved.settings;
                    }
                }
                store.mark_connected(&id);
                if let Ok(mut g) = self.shared.lock() {
                    g.saved_hosts = store.hosts().to_vec();
                }
            }
        }

        #[cfg(windows)]
        {
            if let Some(mut old) = self.viewer_ctrl.take() {
                old.stop();
            }
            let target_dev = self.shared.lock().unwrap().host_settings.target_device.clone();
            self.viewer_ctrl = Some(crate::win::viewer::WinViewerController::start(
                ticket,
                is_local_loopback,
                effective_prefs,
                target_dev,
                initial_launch_app,
                self.shared.clone(),
                ctx.clone(),
            ));
        }

        #[cfg(target_os = "linux")]
        {
            let _ = is_local_loopback;
            crate::linux::wayland_window::spawn_window(
                self.shared.clone(),
                ctx.clone(),
                crate::linux::wayland_window::WindowMode::LiveStream {
                    ticket,
                    prefs: effective_prefs,
                    initial_launch_app,
                },
            );
        }
    }

    #[cfg(windows)]
    fn launch_win_viewer_code(&mut self, code: &str, is_local_loopback: bool, ctx: &egui::Context) {
        match ConnectionTicket::decode(code) {
            Ok(ticket) => self.connect_with_ticket(ticket, None, is_local_loopback, None, ctx),
            Err(e) => self.clipboard_note = Some(format!("Invalid connection code: {e:#}")),
        }
    }

    fn export_logs(&mut self) {
        match reach_log::export_to_downloads() {
            Ok(p) => {
                self.clipboard_note = Some(format!("Saved diagnostic report to {}", p.display()));
                self.exported_path = Some(p);
            }
            Err(e) => {
                self.clipboard_note = Some(format!("Export failed: {e:#}"));
            }
        }
    }

    fn copy_logs(&mut self) {
        let report = reach_log::build_full_report();
        match arboard::Clipboard::new().and_then(|mut cb| cb.set_text(report)) {
            Ok(()) => self.clipboard_note = Some("Copied full diagnostic report to clipboard".into()),
            Err(e) => self.clipboard_note = Some(format!("Clipboard copy failed: {e}")),
        }
    }

    fn copy_text(&mut self, text: &str, label: &str) {
        match arboard::Clipboard::new().and_then(|mut cb| cb.set_text(text.to_string())) {
            Ok(()) => self.clipboard_note = Some(format!("Copied {label} to clipboard")),
            Err(e) => self.clipboard_note = Some(format!("Clipboard copy failed: {e}")),
        }
    }

    fn handle_accessibility_shortcuts(&mut self, ctx: &egui::Context) {
        let (tab_num, zoom_delta, zoom_reset) = ctx.input(|i| {
            let mut t = None;
            if i.modifiers.alt {
                if i.key_pressed(egui::Key::Num1) {
                    t = Some(0);
                } else if i.key_pressed(egui::Key::Num2) {
                    t = Some(1);
                } else if i.key_pressed(egui::Key::Num3) {
                    t = Some(2);
                } else if i.key_pressed(egui::Key::Num4) {
                    t = Some(3);
                }
            }
            let mut zd = 0.0_f32;
            let mut zr = false;
            if i.modifiers.command || i.modifiers.ctrl {
                if i.key_pressed(egui::Key::Plus) || i.key_pressed(egui::Key::Equals) {
                    zd = 0.15;
                } else if i.key_pressed(egui::Key::Minus) {
                    zd = -0.15;
                } else if i.key_pressed(egui::Key::Num0) {
                    zr = true;
                }
            }
            (t, zd, zr)
        });

        if let Some(idx) = tab_num {
            #[cfg(windows)]
            {
                self.active_tab = match idx {
                    0 => Tab::Host,
                    1 => Tab::Connect,
                    2 => Tab::Files,
                    _ => Tab::Settings,
                };
            }
            #[cfg(not(windows))]
            {
                self.active_tab = match idx {
                    0 => Tab::Connect,
                    1 => Tab::Host,
                    2 => Tab::Files,
                    _ => Tab::Settings,
                };
            }
        }
        if zoom_reset {
            self.ui_scale = 1.0;
            self.theme_dirty = true;
            self.save_ui_prefs();
        } else if zoom_delta != 0.0 {
            self.ui_scale = (self.ui_scale + zoom_delta).clamp(0.85, 1.50);
            self.theme_dirty = true;
            self.save_ui_prefs();
        }
    }

    fn save_ui_prefs(&self) {
        if let Ok(mut g) = self.shared.lock() {
            g.ui_prefs.set_theme_mode_enum(self.theme_mode);
            g.ui_prefs.ui_scale = self.ui_scale;
            g.ui_prefs.default_show_hud = self.default_show_hud;
            g.ui_prefs.show_viewer_corner_pill = self.show_viewer_corner_pill;
            g.ui_prefs.crisp_text_sharpening = self.crisp_text_sharpening;
            g.ui_prefs.auto_prompt_link_handoff = self.auto_prompt_link_handoff;
            g.ui_prefs.mic_push_to_talk = self.mic_push_to_talk;
            g.ui_prefs.ptt_hotkey = self.ptt_hotkey.id().to_string();
            g.ui_prefs.minimize_to_tray = self.minimize_to_tray;
            g.ui_prefs.start_on_login = self.start_on_login;
            g.ui_prefs.auto_host_on_launch = self.auto_host_on_launch;
            g.ui_prefs.save(&crate::identity::ui_prefs_path());
        }
    }

    fn start_hosting(&mut self, ctx: &egui::Context) {
        #[cfg(windows)]
        {
            let (already_hosting, service_running, settings) = {
                let g = self.shared.lock().unwrap();
                (g.hosting, g.service_running, g.host_settings.clone())
            };
            if !already_hosting && !service_running {
                self.host_ctrl = Some(crate::win::host::HostController::start(
                    self.shared.clone(),
                    settings,
                    ctx.clone(),
                ));
            }
        }
        #[cfg(target_os = "linux")]
        {
            let (already_hosting, settings) = {
                let g = self.shared.lock().unwrap();
                (g.hosting, g.host_settings.clone())
            };
            if !already_hosting {
                self.linux_host_ctrl = Some(crate::linux::host::LinuxHostController::start(
                    self.shared.clone(),
                    settings,
                    Some(ctx.clone()),
                ));
            }
        }
        #[cfg(all(not(windows), not(target_os = "linux")))]
        let _ = ctx;
    }

    fn stop_hosting(&mut self) {
        #[cfg(windows)]
        {
            self.open_loopback_when_ready = false;
            if let Some(mut v) = self.viewer_ctrl.take() {
                v.stop();
            }
            if let Some(mut c) = self.host_ctrl.take() {
                c.stop();
            }
        }
        #[cfg(target_os = "linux")]
        {
            if let Some(mut ctrl) = self.linux_host_ctrl.take() {
                ctrl.stop();
            }
        }
    }

    fn start_wake_host(
        &mut self,
        saved: &reach_net::hosts::SavedHost,
        ticket: ConnectionTicket,
        ctx: &egui::Context,
    ) {
        if let Some(prev) = self.waking_host.take() {
            prev.cancel.store(true, Ordering::Relaxed);
        }
        let macs = saved.wol_macs.clone();
        if macs.is_empty() {
            self.clipboard_note = Some(format!(
                "No Wake-on-LAN MAC address saved for {}. Connect once or enter it in Settings.",
                saved.name
            ));
            return;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let status = Arc::new(Mutex::new(format!("Sending Wake-on-LAN to {}...", saved.name)));
        let ready_to_connect = Arc::new(AtomicBool::new(false));
        let finished = Arc::new(AtomicBool::new(false));

        let cancel_bg = cancel.clone();
        let status_bg = status.clone();
        let ready_bg = ready_to_connect.clone();
        let finished_bg = finished.clone();
        let shared_bg = self.shared.clone();
        let ctx_bg = ctx.clone();
        let ticket_bg = ticket.clone();
        let host_id = saved.endpoint_id.clone();
        let host_name = saved.name.clone();

        self.clipboard_note = Some(format!("Sending Wake-on-LAN magic packet to {}...", saved.name));
        self.waking_host = Some(WakingHostState {
            endpoint_id: saved.endpoint_id.clone(),
            host_name: saved.name.clone(),
            ticket,
            settings: saved.settings.clone(),
            started_at: Instant::now(),
            cancel,
            status,
            ready_to_connect,
            finished,
        });

        std::thread::Builder::new()
            .name("reach-wol-wake".into())
            .spawn(move || {
                if let Err(e) = reach_net::wol::send_wol_magic_packets(&macs, &ticket_bg.addrs) {
                    if let Ok(mut s) = status_bg.lock() {
                        *s = format!("Wake-on-LAN failed for {host_name}: {e:#}");
                    }
                    finished_bg.store(true, Ordering::Relaxed);
                    ctx_bg.request_repaint();
                    return;
                }
                let Ok(rt) = tokio::runtime::Runtime::new() else {
                    if let Ok(mut s) = status_bg.lock() {
                        *s = format!("Wake-on-LAN runtime error for {host_name}");
                    }
                    finished_bg.store(true, Ordering::Relaxed);
                    ctx_bg.request_repaint();
                    return;
                };
                rt.block_on(async move {
                    let start = Instant::now();
                    let total_window = Duration::from_secs(45);
                    let mut sent_second = false;
                    while start.elapsed() < total_window && !cancel_bg.load(Ordering::Relaxed) {
                        if !sent_second && start.elapsed() >= Duration::from_secs(5) {
                            sent_second = true;
                            let _ = reach_net::wol::send_wol_magic_packets(&macs, &ticket_bg.addrs);
                        }
                        let res = crate::pairing::probe_host_status(ticket_bg.clone()).await;
                        if cancel_bg.load(Ordering::Relaxed) {
                            return;
                        }
                        if res.online {
                            if let Ok(mut g) = shared_bg.lock() {
                                g.host_online_status.insert(
                                    host_id.clone(),
                                    HostOnlineState::OnlineRemote {
                                        busy: res.busy_with_peer,
                                    },
                                );
                            }
                            if let Ok(mut s) = status_bg.lock() {
                                *s = format!("{host_name} is awake — connecting...");
                            }
                            ready_bg.store(true, Ordering::Relaxed);
                            finished_bg.store(true, Ordering::Relaxed);
                            ctx_bg.request_repaint();
                            return;
                        }
                        for _ in 0..12 {
                            if cancel_bg.load(Ordering::Relaxed) || start.elapsed() >= total_window {
                                break;
                            }
                            tokio::time::sleep(Duration::from_millis(200)).await;
                        }
                    }
                    if !cancel_bg.load(Ordering::Relaxed) {
                        if let Ok(mut s) = status_bg.lock() {
                            *s = format!(
                                "{host_name} did not respond within 45s — verify Wake-on-LAN in BIOS/NIC"
                            );
                        }
                        finished_bg.store(true, Ordering::Relaxed);
                        ctx_bg.request_repaint();
                    }
                });
            })
            .ok();
    }

    fn request_quit(&mut self, ctx: &egui::Context) {
        self.quitting = true;
        if let Some(w) = self.waking_host.take() {
            w.cancel.store(true, Ordering::Relaxed);
        }
        self.stop_hosting();
        self.tray = None;
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }

    fn sync_tray_status(&mut self, snap: &crate::state::SharedState) {
        let Some(tray) = &self.tray else { return };
        let next = crate::tray::TrayStatus {
            hosting: snap.hosting,
            service_running: snap.service_running,
            peer_connected: snap.host_peer.is_some() || snap.streaming_client,
            status_label: snap.status_badge.clone(),
        };
        if self.last_tray_status.as_ref() != Some(&next) {
            tray.update_status(next.clone());
            self.last_tray_status = Some(next);
        }
    }

    fn apply_inbox_dir(&mut self, custom: Option<PathBuf>) {
        if let Ok(mut g) = self.shared.lock() {
            g.ui_prefs.custom_inbox_dir = custom
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned());
            let effective = g.ui_prefs.effective_inbox_dir();
            g.ui_prefs.save(&crate::identity::ui_prefs_path());
            if let Some(mgr) = &g.file_mgr {
                mgr.set_inbox_dir(effective.clone());
            }
            self.clipboard_note = Some(format!("Inbox folder set to {}", effective.display()));
        }
    }
}

impl eframe::App for ReachApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        ctx.request_repaint_after(std::time::Duration::from_millis(250));
        if !self.update_checked_on_start {
            self.update_checked_on_start = true;
            crate::update::spawn_update_check(self.shared.clone(), ctx.clone());
        }

        self.handle_accessibility_shortcuts(&ctx);
        if self.theme_dirty {
            theme::apply_theme(&ctx, self.theme_mode, self.ui_scale);
            self.theme_dirty = false;
        }
        let p = theme::palette(self.theme_mode);

        #[cfg(windows)]
        {
            if self.open_loopback_when_ready {
                let ready = self.shared.lock().unwrap().host_ticket.clone();
                if let Some(code) = ready {
                    self.open_loopback_when_ready = false;
                    self.launch_win_viewer_code(&code, true, &ctx);
                }
            }
            if let Some(v) = &mut self.viewer_ctrl {
                if v.is_closed() {
                    let mut old = self.viewer_ctrl.take().unwrap();
                    old.stop();
                } else {
                    v.show_viewport(&ctx, &self.shared);
                }
            }
        }

        if self.hide_to_tray_on_first_frame {
            self.hide_to_tray_on_first_frame = false;
            if self.tray.is_some() {
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
            }
        }

        while let Some(cmd) = self.tray.as_ref().and_then(|t| t.poll_command()) {
            match cmd {
                crate::tray::TrayCommand::ShowWindow => {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                }
                crate::tray::TrayCommand::ToggleHosting => {
                    let is_hosting = self.shared.lock().map(|g| g.hosting).unwrap_or(false);
                    if is_hosting {
                        self.stop_hosting();
                    } else {
                        self.start_hosting(&ctx);
                    }
                }
                crate::tray::TrayCommand::Quit => {
                    self.request_quit(&ctx);
                    return;
                }
            }
        }

        if ctx.input(|i| i.viewport().close_requested()) {
            if !self.quitting && self.minimize_to_tray && self.tray.is_some() {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
            } else {
                self.quitting = true;
                self.stop_hosting();
                self.tray = None;
            }
        }

        if self.auto_host_pending {
            self.auto_host_pending = false;
            self.start_hosting(&ctx);
        }

        if let Some(w) = &self.waking_host {
            let lan_awake_ticket = self
                .scanner
                .discovered_hosts()
                .into_iter()
                .find(|lh| lh.ticket.endpoint_id == w.endpoint_id)
                .map(|lh| lh.ticket);
            if let Some(lan_ticket) = lan_awake_ticket {
                w.cancel.store(true, Ordering::Relaxed);
                let finished = self.waking_host.take().unwrap();
                self.clipboard_note = Some(format!("{} is awake (LAN) — connecting...", finished.host_name));
                self.connect_with_ticket(lan_ticket, Some(finished.settings), false, None, &ctx);
            } else if w.ready_to_connect.load(Ordering::Relaxed) {
                let finished = self.waking_host.take().unwrap();
                self.clipboard_note = Some(format!("{} is awake — connecting...", finished.host_name));
                self.connect_with_ticket(finished.ticket, Some(finished.settings), false, None, &ctx);
            } else if w.finished.load(Ordering::Relaxed) {
                let finished = self.waking_host.take().unwrap();
                let final_msg = finished.status.lock().ok().map(|s| s.clone());
                if let Some(msg) = final_msg {
                    if !msg.is_empty() {
                        self.clipboard_note = Some(msg);
                    }
                }
            }
        }

        let snap = self.shared.lock().unwrap().clone();
        self.sync_tray_status(&snap);

        // Handle OS drag-and-drop onto the Reach window.
        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .map(|df| df.path().to_path_buf())
                .filter(|path| path.is_file())
                .collect()
        });
        if !dropped.is_empty() {
            let tx_opt = snap.client_file_tx.as_ref().or(snap.host_file_tx.as_ref());
            if let Some(tx) = tx_opt {
                let n = dropped.len();
                for path in dropped {
                    let _ = tx.send(crate::net_cfg::OutboundFileRequest {
                        path,
                        purpose: reach_files::FileTransferPurpose::WindowDrop,
                    });
                }
                self.clipboard_note = Some(format!(
                    "Queued {n} dropped file(s) for transfer (Inbox + CF_HDROP)."
                ));
                self.active_tab = Tab::Files;
            } else {
                self.clipboard_note =
                    Some("Drop received, but no remote session is currently connected.".into());
            }
        }

        let active_files = snap
            .file_mgr
            .as_ref()
            .map(|m| m.active_count())
            .unwrap_or(0);
        let active_badge = if active_files > 0 {
            Some(active_files.to_string())
        } else {
            None
        };

        // Sleek left navigation sidebar
        let sidebar_frame = egui::Frame::new()
            .fill(p.bg_topbar)
            .stroke(egui::Stroke::new(1.0, p.border_subtle))
            .inner_margin(egui::Margin::symmetric(12, 14));
        egui::Panel::left("reach_sidebar")
            .default_size(216.0)
            .resizable(false)
            .frame(sidebar_frame)
            .show(ui, |ui| {
                ui.vertical(|ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new("Reach")
                                .size(22.0)
                                .strong()
                                .color(p.text_primary),
                        );
                        theme::status_pill(
                            ui,
                            p.pill_bg,
                            p.text_secondary,
                            p.border_subtle,
                            &format!("v{}", env!("CARGO_PKG_VERSION")),
                        );
                    });
                    ui.label(
                        egui::RichText::new("Low-latency Remote Desktop")
                            .size(11.5)
                            .color(p.text_muted),
                    );
                    ui.add_space(16.0);

                    #[cfg(windows)]
                    {
                        if theme::sidebar_nav_button(
                            ui,
                            p,
                            self.active_tab == Tab::Host,
                            "Share PC",
                            None,
                        )
                        .on_hover_text("Share this Windows PC (Alt+1)")
                        .clicked()
                        {
                            self.active_tab = Tab::Host;
                        }
                        ui.add_space(4.0);
                        if theme::sidebar_nav_button(
                            ui,
                            p,
                            self.active_tab == Tab::Connect,
                            "Hosts",
                            None,
                        )
                        .on_hover_text("Connect to remote hosts (Alt+2)")
                        .clicked()
                        {
                            self.active_tab = Tab::Connect;
                        }
                    }
                    #[cfg(not(windows))]
                    {
                        if theme::sidebar_nav_button(
                            ui,
                            p,
                            self.active_tab == Tab::Connect,
                            "Hosts",
                            None,
                        )
                        .on_hover_text("Connect to remote hosts (Alt+1)")
                        .clicked()
                        {
                            self.active_tab = Tab::Connect;
                        }
                        ui.add_space(4.0);
                        if theme::sidebar_nav_button(
                            ui,
                            p,
                            self.active_tab == Tab::Host,
                            "Share PC",
                            None,
                        )
                        .on_hover_text("Host this PC (Alt+2)")
                        .clicked()
                        {
                            self.active_tab = Tab::Host;
                        }
                    }
                    ui.add_space(4.0);
                    if theme::sidebar_nav_button(
                        ui,
                        p,
                        self.active_tab == Tab::Files,
                        "Files",
                        active_badge.as_deref(),
                    )
                    .on_hover_text("File sharing, dropzone, and clipboard sync (Alt+3)")
                    .clicked()
                    {
                        self.active_tab = Tab::Files;
                    }
                    ui.add_space(4.0);
                    if theme::sidebar_nav_button(
                        ui,
                        p,
                        self.active_tab == Tab::Settings,
                        "Settings",
                        None,
                    )
                    .on_hover_text("Theme, Inbox folder, overlay & diagnostics (Alt+4)")
                    .clicked()
                    {
                        self.active_tab = Tab::Settings;
                    }
                });

                ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
                    ui.horizontal(|ui| {
                        if ui
                            .small_button("Quit Reach")
                            .on_hover_text("Stop hosting and exit Reach completely")
                            .clicked()
                        {
                            self.request_quit(&ctx);
                        }
                        if self.tray.is_some()
                            && ui
                                .small_button("Hide")
                                .on_hover_text("Hide window to the system tray")
                                .clicked()
                        {
                            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
                        }
                    });
                    ui.add_space(4.0);
                    ui.label(
                        egui::RichText::new("Alt+1..4 tabs · Ctrl+± zoom")
                            .size(11.0)
                            .color(p.text_muted),
                    );
                    ui.add_space(4.0);
                    let (badge_bg, badge_fg, badge_stroke) =
                        if snap.hosting || snap.streaming_client {
                            (p.bg_elevated, p.success_fg, p.success_fg)
                        } else if snap.busy_task.is_some() {
                            (p.warning_bg, p.warning_fg, p.warning_fg)
                        } else {
                            (p.pill_bg, p.text_secondary, p.border_subtle)
                        };
                    theme::status_pill(
                        ui,
                        badge_bg,
                        badge_fg,
                        badge_stroke,
                        &format!("● {}", snap.status_badge),
                    );
                });
            });

        // Clean top header strip
        let top_frame = egui::Frame::new()
            .fill(p.bg_topbar)
            .stroke(egui::Stroke::new(1.0, p.border_subtle))
            .inner_margin(egui::Margin::symmetric(16, 10));
        egui::Panel::top("reach_top_bar")
            .frame(top_frame)
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    let section_title = match self.active_tab {
                        Tab::Connect => "Hosts",
                        Tab::Host => "Share PC",
                        Tab::Files => "File Sharing & Clipboard",
                        Tab::Settings => "Settings",
                    };
                    ui.label(
                        egui::RichText::new(section_title)
                            .size(16.0)
                            .strong()
                            .color(p.text_primary),
                    );

                    if let Some(task) = &snap.busy_task {
                        ui.spinner();
                        ui.label(
                            egui::RichText::new(format!("Running: {task}"))
                                .size(12.5)
                                .color(p.warning_fg),
                        );
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let export_btn =
                            theme::filled_button("Export Logs", p.accent_fill, p.accent_on_fill);
                        if ui
                            .add(export_btn)
                            .on_hover_text("Save full diagnostic report to your Downloads folder")
                            .clicked()
                        {
                            self.export_logs();
                        }
                        if ui
                            .button("Copy Logs")
                            .on_hover_text("Copy diagnostic report to clipboard")
                            .clicked()
                        {
                            self.copy_logs();
                        }
                        if let Some(path) = self.exported_path.clone() {
                            if ui.button("Open Downloads").clicked() {
                                reach_log::reveal_file(&path);
                            }
                        }
                    });
                });

                if !self.update_banner_dismissed {
                    if let Some(info) = &snap.update_info {
                        if info.update_available {
                            ui.add_space(6.0);
                            theme::elevated_row_frame(p).show(ui, |ui| {
                                let dl_url =
                                    crate::update::preferred_asset_for_current_runtime(info)
                                        .map(|a| a.download_url.clone())
                                        .unwrap_or_else(|| info.release_url.clone());
                                match &snap.update_install {
                                    crate::state::UpdateInstallState::Idle => {
                                        ui.horizontal_wrapped(|ui| {
                                            ui.colored_label(
                                                p.success_fg,
                                                format!(
                                                    "Update available: v{} (you have v{})",
                                                    info.latest_version, info.current_version
                                                ),
                                            );
                                            if ui
                                                .add(theme::filled_button(
                                                    "Install Update & Restart",
                                                    p.success_fill,
                                                    p.success_on_fill,
                                                ))
                                                .clicked()
                                            {
                                                crate::update::spawn_self_update(
                                                    info.clone(),
                                                    self.shared.clone(),
                                                    ctx.clone(),
                                                );
                                            }
                                            if ui.button("Open in Browser").clicked() {
                                                crate::update::open_url_in_browser(&dl_url);
                                            }
                                            if ui.button("Release Notes").clicked() {
                                                crate::update::open_url_in_browser(&info.release_url);
                                            }
                                            if ui.button("Dismiss").clicked() {
                                                self.update_banner_dismissed = true;
                                            }
                                        });
                                    }
                                    crate::state::UpdateInstallState::Downloading {
                                        downloaded_bytes,
                                        total_bytes,
                                        label,
                                    } => {
                                        let frac = if *total_bytes > 0 {
                                            (*downloaded_bytes as f32 / *total_bytes as f32)
                                                .clamp(0.0, 1.0)
                                        } else {
                                            0.0
                                        };
                                        ui.horizontal_wrapped(|ui| {
                                            ui.spinner();
                                            ui.colored_label(
                                                p.accent_fg,
                                                format!(
                                                    "{label} ({:.1} / {:.1} MB)",
                                                    *downloaded_bytes as f64 / (1024.0 * 1024.0),
                                                    *total_bytes as f64 / (1024.0 * 1024.0)
                                                ),
                                            );
                                        });
                                        ui.add(egui::ProgressBar::new(frac).show_percentage());
                                    }
                                    crate::state::UpdateInstallState::Verifying { label }
                                    | crate::state::UpdateInstallState::Applying { label } => {
                                        ui.horizontal_wrapped(|ui| {
                                            ui.spinner();
                                            ui.colored_label(p.success_fg, label);
                                        });
                                    }
                                    crate::state::UpdateInstallState::Failed(msg) => {
                                        ui.horizontal_wrapped(|ui| {
                                            ui.colored_label(
                                                p.danger_fg,
                                                format!("Update failed: {msg}"),
                                            );
                                            if ui
                                                .add(theme::filled_button(
                                                    "Retry",
                                                    p.accent_fill,
                                                    p.accent_on_fill,
                                                ))
                                                .clicked()
                                            {
                                                crate::update::spawn_self_update(
                                                    info.clone(),
                                                    self.shared.clone(),
                                                    ctx.clone(),
                                                );
                                            }
                                            if ui.button("Open in Browser").clicked() {
                                                crate::update::open_url_in_browser(&dl_url);
                                            }
                                            if ui.button("Dismiss").clicked() {
                                                self.update_banner_dismissed = true;
                                            }
                                        });
                                    }
                                }
                            });
                        }
                    }
                }

                if let Some(note) = &self.clipboard_note {
                    ui.add_space(4.0);
                    ui.label(
                        egui::RichText::new(note)
                            .size(12.5)
                            .strong()
                            .color(p.success_fg),
                    );
                }
            });

        // Bottom collapsible compact live log panel (collapsed by default for a clean viewport)
        let log_frame = egui::Frame::new()
            .fill(p.bg_topbar)
            .stroke(egui::Stroke::new(1.0, p.border_subtle))
            .inner_margin(egui::Margin::symmetric(14, 6));
        egui::Panel::bottom("reach_logs_panel")
            .frame(log_frame)
            .resizable(self.show_logs)
            .default_size(if self.show_logs { 185.0 } else { 32.0 })
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.checkbox(&mut self.show_logs, "Live Logs");
                    if let Some(path) = reach_log::session_log_path() {
                        ui.label(
                            egui::RichText::new(format!("Session file: {}", path.display()))
                                .size(11.5)
                                .color(p.text_muted),
                        );
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            egui::RichText::new("Alt+1..4 tabs · Ctrl+± text zoom")
                                .size(11.5)
                                .color(p.text_muted),
                        );
                    });
                });
                if self.show_logs {
                    ui.add_space(4.0);
                    let lines = reach_log::recent_lines(180);
                    egui::ScrollArea::vertical()
                        .stick_to_bottom(true)
                        .max_height(150.0)
                        .show(ui, |ui| {
                            for line in &lines {
                                ui.monospace(line);
                            }
                        });
                }
            });

        // Main content area
        let central_frame = egui::Frame::new()
            .fill(p.bg_canvas)
            .inner_margin(egui::Margin::symmetric(16, 14));
        egui::CentralPanel::default()
            .frame(central_frame)
            .show(ui, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| match self.active_tab {
                    Tab::Host => self.ui_host(ui, &ctx, &snap, p),
                    Tab::Connect => self.ui_connect(ui, &ctx, &snap, p),
                    Tab::Files => self.ui_files(ui, &ctx, &snap, p),
                    Tab::Settings => self.ui_settings(ui, &ctx, &snap, p),
                });
            });
    }
}

impl ReachApp {
    fn ui_host(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        snap: &crate::state::SharedState,
        p: Palette,
    ) {
        #[cfg(target_os = "linux")]
        {
            ui.heading("Host This Linux PC (Wayland / Hyprland)");
            ui.label(
                egui::RichText::new(format!(
                    "This PC: {} ({})",
                    snap.device_name,
                    short_id(&snap.device_id)
                ))
                .color(p.text_secondary),
            );
            ui.add_space(8.0);

            theme::section_card(
                ui,
                p,
                "Linux Host Streaming",
                Some("Screencopy / DMA-BUF + NVENC / VA-API / OpenH264"),
                |ui| {
                    ui.horizontal_wrapped(|ui| {
                        if !snap.hosting {
                            let btn = theme::filled_button(
                                "  Start Linux Hosting  ",
                                p.success_fill,
                                p.success_on_fill,
                            );
                            if ui.add(btn).clicked() {
                                let settings = self.shared.lock().unwrap().host_settings.clone();
                                self.linux_host_ctrl =
                                    Some(crate::linux::host::LinuxHostController::start(
                                        self.shared.clone(),
                                        settings,
                                        Some(ctx.clone()),
                                    ));
                            }
                        } else if ui
                            .add(theme::filled_button(
                                "  Stop Linux Hosting  ",
                                p.danger_fill,
                                p.danger_on_fill,
                            ))
                            .clicked()
                        {
                            if let Some(mut ctrl) = self.linux_host_ctrl.take() {
                                ctrl.stop();
                            }
                        }
                        ui.label(
                            egui::RichText::new(format!("Status: {}", snap.status_badge))
                                .color(p.text_secondary),
                        );
                    });

                    if !snap.host_stats_line.is_empty() {
                        ui.monospace(&snap.host_stats_line);
                    }
                    if !snap.host_audio_stats.is_empty() {
                        ui.label(
                            egui::RichText::new(format!("Audio: {}", snap.host_audio_stats))
                                .size(12.0)
                                .color(p.text_muted),
                        );
                    }
                    if snap.host_gamepad_count > 0 {
                        ui.label(
                            egui::RichText::new(format!(
                                "Virtual Gamepads Active: {}",
                                snap.host_gamepad_count
                            ))
                            .size(12.0)
                            .color(p.accent_fg),
                        );
                    }

                    if let Some(ticket) = &snap.host_ticket {
                        ui.add_space(6.0);
                        ui.horizontal_wrapped(|ui| {
                            ui.label("Connection Ticket:");
                            if ui.button("Copy Ticket").clicked() {
                                ctx.copy_text(ticket.clone());
                                self.clipboard_note = Some("Copied Linux host ticket!".into());
                            }
                            if self.linux_host_ctrl.is_some() && snap.active_pairing.is_none() {
                                if ui
                                    .add(theme::filled_button(
                                        "Pair New Device (6-digit PIN + QR)",
                                        p.accent_fill,
                                        p.accent_on_fill,
                                    ))
                                    .clicked()
                                {
                                    if let Some(ctrl) = &self.linux_host_ctrl {
                                        if let Err(e) = ctrl.start_pairing(&self.shared) {
                                            self.clipboard_note = Some(format!("Pair failed: {e:#}"));
                                        }
                                    }
                                }
                            }
                        });
                        let mut ro = ticket.clone();
                        ui.add(egui::TextEdit::singleline(&mut ro).desired_width(f32::INFINITY));
                    }

                    if let Some(pair) = &snap.active_pairing {
                        ui.separator();
                        let rem = pair
                            .expires_at_unix
                            .saturating_sub(reach_net::trust::now_unix_secs());
                        ui.horizontal_wrapped(|ui| {
                            ui.vertical(|ui| {
                                ui.label(
                                    egui::RichText::new(format!("PIN: {}", pair.pin_display))
                                        .size(28.0)
                                        .monospace()
                                        .strong()
                                        .color(p.accent_fg),
                                );
                                ui.label(
                                    egui::RichText::new(format!("Expires in {}s", rem))
                                        .size(12.0)
                                        .color(p.text_secondary),
                                );
                                ui.horizontal(|ui| {
                                    if ui.button("Copy Pairing Code").clicked() {
                                        ctx.copy_text(pair.pairing_code.clone());
                                        self.clipboard_note = Some("Copied pairing code!".into());
                                    }
                                    if ui.button("Cancel Pairing").clicked() {
                                        if let Some(ctrl) = &self.linux_host_ctrl {
                                            ctrl.cancel_pairing(&self.shared);
                                        }
                                    }
                                });
                            });
                            draw_qr_code(ui, pair.qr_size, &pair.qr_modules, 148.0);
                        });
                    }

                    ui.separator();
                    ui.collapsing("Stream Settings (saved automatically; applies next Start)", |ui| {
                        let mut g = self.shared.lock().unwrap();
                        let before = g.host_settings.clone();
                        let s = &mut g.host_settings;
                        ui.horizontal_wrapped(|ui| {
                            ui.label("Target Output:");
                            let cur_lbl =
                                if s.target_device.is_empty() || s.target_device == "AUTO_VIRTUAL" {
                                    "Auto (Hyprland Virtual Display)".to_string()
                                } else {
                                    s.target_device.clone()
                                };
                            egui::ComboBox::from_id_salt("linux_host_output")
                                .selected_text(cur_lbl)
                                .show_ui(ui, |ui| {
                                    ui.selectable_value(
                                        &mut s.target_device,
                                        String::new(),
                                        "Auto (Hyprland Virtual Display)",
                                    );
                                    for m in &snap.monitors {
                                        ui.selectable_value(
                                            &mut s.target_device,
                                            m.device_name.clone(),
                                            m.display_label(),
                                        );
                                    }
                                });
                        });
                        ui.horizontal_wrapped(|ui| {
                            ui.label("Codec:");
                            egui::ComboBox::from_id_salt("linux_host_codec")
                                .selected_text(s.codec.label())
                                .show_ui(ui, |ui| {
                                    for c in [
                                        CodecChoice::Auto,
                                        CodecChoice::Av1,
                                        CodecChoice::Hevc,
                                        CodecChoice::H264,
                                    ] {
                                        ui.selectable_value(&mut s.codec, c, c.label());
                                    }
                                });
                        });
                        ui.add(
                            egui::Slider::new(&mut s.bitrate_mbps, 5..=120)
                                .text("Max Bitrate (Mbps)"),
                        );
                        ui.horizontal(|ui| {
                            let fps_label = match s.target_fps {
                                0 => "Auto (Match Client)".to_string(),
                                15 => "15 Hz (Low BW)".to_string(),
                                30 => "30 Hz (Stability)".to_string(),
                                hz => format!("{hz} Hz"),
                            };
                            egui::ComboBox::from_label("Target Refresh")
                                .selected_text(fps_label)
                                .show_ui(ui, |ui| {
                                    for (hz, lbl) in [
                                        (0u32, "Auto (Match Client)"),
                                        (15, "15 Hz (Low BW)"),
                                        (30, "30 Hz (Stability)"),
                                        (60, "60 Hz"),
                                        (120, "120 Hz"),
                                        (144, "144 Hz"),
                                    ] {
                                        ui.selectable_value(&mut s.target_fps, hz, lbl);
                                    }
                                });
                        });
                        ui.horizontal_wrapped(|ui| {
                            ui.checkbox(&mut s.adaptive_bitrate, "Adaptive Bitrate & FEC");
                            ui.checkbox(&mut s.hdr_p010, "HDR 10-bit (P010 HEVC/AV1)");
                            ui.checkbox(
                                &mut s.enable_audio,
                                "Stream Desktop Audio (PipeWire Monitor)",
                            );
                            ui.add_enabled(
                                s.enable_audio,
                                egui::Checkbox::new(
                                    &mut s.mute_host_speakers,
                                    "Mute Host Speakers While Streaming (PipeWire Null Sink)",
                                ),
                            );
                            ui.checkbox(
                                &mut s.auto_lock_on_disconnect,
                                "Auto-Lock Session on Disconnect (loginctl)",
                            );
                            ui.checkbox(&mut s.enable_gamepads, "Virtual Gamepads (uinput)");
                            ui.checkbox(&mut s.live_resize_virtual, "Live Client-Driven Resize");
                            ui.checkbox(&mut s.freeze_on_fullscreen, "Freeze Resize in Fullscreen");
                        });
                        if g.host_settings != before {
                            g.host_settings.save(&crate::identity::host_settings_path(false));
                        }
                    });

                    if !snap.trusted_peers.is_empty() {
                        ui.separator();
                        ui.collapsing(
                            format!("Trusted Devices ({})", snap.trusted_peers.len()),
                            |ui| {
                                for peer in &snap.trusted_peers {
                                    let mut perms = peer.permissions;
                                    let mut perms_changed = false;
                                    theme::elevated_row_frame(p).show(ui, |ui| {
                                        ui.horizontal(|ui| {
                                            ui.strong(&peer.name);
                                            ui.label(
                                                egui::RichText::new(format!(
                                                    "({})",
                                                    short_id(&peer.endpoint_id)
                                                ))
                                                .monospace()
                                                .color(p.text_secondary),
                                            );
                                            if !perms.allow_input {
                                                theme::status_pill(
                                                    ui,
                                                    egui::Color32::from_rgb(58, 38, 12),
                                                    egui::Color32::from_rgb(251, 191, 36),
                                                    egui::Color32::from_rgb(251, 191, 36),
                                                    "VIEW-ONLY",
                                                );
                                            }
                                            ui.with_layout(
                                                egui::Layout::right_to_left(egui::Align::Center),
                                                |ui| {
                                                    if ui
                                                        .add(theme::filled_button(
                                                            "Revoke",
                                                            p.danger_fill,
                                                            p.danger_on_fill,
                                                        ))
                                                        .clicked()
                                                    {
                                                        if let Some(ctrl) = &self.linux_host_ctrl {
                                                            let _ = ctrl.revoke_peer(
                                                                &peer.endpoint_id,
                                                                &self.shared,
                                                            );
                                                        } else {
                                                            let _ =
                                                                crate::linux::host::revoke_peer_offline(
                                                                    &peer.endpoint_id,
                                                                    &self.shared,
                                                                );
                                                        }
                                                    }
                                                },
                                            );
                                        });
                                        ui.horizontal_wrapped(|ui| {
                                            let mut vo = !perms.allow_input;
                                            if ui.checkbox(&mut vo, "View-Only").changed() {
                                                perms.allow_input = !vo;
                                                perms_changed = true;
                                            }
                                            if ui.checkbox(&mut perms.allow_files, "Files").changed() {
                                                perms_changed = true;
                                            }
                                            if ui
                                                .checkbox(&mut perms.allow_clipboard, "Clipboard")
                                                .changed()
                                            {
                                                perms_changed = true;
                                            }
                                            if ui
                                                .checkbox(
                                                    &mut perms.allow_mic_gamepads,
                                                    "Mic & Gamepads",
                                                )
                                                .changed()
                                            {
                                                perms_changed = true;
                                            }
                                        });
                                    });
                                    if perms_changed {
                                        let res = if let Some(ctrl) = &self.linux_host_ctrl {
                                            ctrl.update_peer_permissions(
                                                &peer.endpoint_id,
                                                perms,
                                                &self.shared,
                                            )
                                        } else {
                                            crate::linux::host::update_peer_permissions_offline(
                                                &peer.endpoint_id,
                                                perms,
                                                &self.shared,
                                            )
                                        };
                                        if let Err(e) = res {
                                            self.clipboard_note =
                                                Some(format!("Permission update failed: {e:#}"));
                                        }
                                    }
                                    ui.add_space(4.0);
                                }
                            },
                        );
                    }
                },
            );

            self.ui_pinned_apps_section(ui, &snap, p);

            theme::section_card(
                ui,
                p,
                "Hyprland Outputs & Virtual Display",
                Some("Manual headless output probe & resize test"),
                |ui| {
                    if !snap.hyprland_status.is_empty() {
                        ui.monospace(&snap.hyprland_status);
                    } else {
                        ui.label(
                            egui::RichText::new("Click Refresh Outputs to probe Hyprland IPC.")
                                .color(p.text_secondary),
                        );
                    }
                    ui.add_space(6.0);
                    ui.horizontal_wrapped(|ui| {
                        if self.hypr_vdd.is_none() {
                            let btn = theme::filled_button(
                                "  Create Headless Virtual Display (Reach-1)  ",
                                p.success_fill,
                                p.success_on_fill,
                            );
                            if ui.add(btn).clicked() {
                                match crate::linux::hyprland::HyprlandIpc::discover().and_then(
                                    |ipc| {
                                        crate::linux::hyprland::HyprlandVirtualDisplay::create(
                                            ipc, "Reach-1",
                                        )
                                    },
                                ) {
                                    Ok(vdd) => {
                                        let name = vdd.output_name().to_string();
                                        if let Ok(mut g) = self.shared.lock() {
                                            g.hyprland_virtual_output = Some(name.clone());
                                        }
                                        self.hypr_vdd = Some(vdd);
                                        crate::linux::diag::run_all_probes(&self.shared);
                                        self.clipboard_note = Some(format!(
                                            "Created Hyprland headless output {name}."
                                        ));
                                    }
                                    Err(e) => {
                                        self.clipboard_note =
                                            Some(format!("Hyprland headless create failed: {e:#}"));
                                    }
                                }
                            }
                        } else {
                            let btn = theme::filled_button(
                                "  Remove Virtual Display  ",
                                p.danger_fill,
                                p.danger_on_fill,
                            );
                            if ui.add(btn).clicked() {
                                if let Some(mut vdd) = self.hypr_vdd.take() {
                                    let _ = vdd.remove();
                                }
                                if let Ok(mut g) = self.shared.lock() {
                                    g.hyprland_virtual_output = None;
                                }
                                crate::linux::diag::run_all_probes(&self.shared);
                                self.clipboard_note =
                                    Some("Removed Hyprland virtual display.".into());
                            }
                        }
                        if ui.button("Refresh Outputs").clicked() {
                            crate::linux::diag::run_all_probes(&self.shared);
                        }
                    });

                    if let Some(vdd) = &mut self.hypr_vdd {
                        ui.separator();
                        ui.horizontal_wrapped(|ui| {
                            ui.label("Width:");
                            ui.add(
                                egui::DragValue::new(&mut self.hypr_test_w)
                                    .range(640..=7680)
                                    .speed(8),
                            );
                            ui.label("Height:");
                            ui.add(
                                egui::DragValue::new(&mut self.hypr_test_h)
                                    .range(480..=4320)
                                    .speed(8),
                            );
                            ui.label("Scale %:");
                            ui.add(
                                egui::DragValue::new(&mut self.hypr_test_scale_pct)
                                    .range(50..=400)
                                    .speed(5),
                            );
                            if ui.button("Apply Size & Scale").clicked() {
                                let req = reach_proto::control::DisplayRequest {
                                    width: self.hypr_test_w,
                                    height: self.hypr_test_h,
                                    scale_permille: self.hypr_test_scale_pct * 10,
                                    refresh_mhz: 60_000,
                                };
                                match vdd.apply_display_request(req) {
                                    Ok(ap) => {
                                        crate::linux::diag::run_all_probes(&self.shared);
                                        self.clipboard_note = Some(format!(
                                            "Applied {} -> {}x{} scale {:.2} in {:.1} ms",
                                            ap.output_name,
                                            ap.width,
                                            ap.height,
                                            ap.scale,
                                            ap.elapsed_ms
                                        ));
                                    }
                                    Err(e) => {
                                        self.clipboard_note = Some(format!("Resize failed: {e:#}"));
                                    }
                                }
                            }
                        });
                        ui.horizontal_wrapped(|ui| {
                            for (lbl, pw, ph, psc) in [
                                ("1920x1080 @ 100%", 1920u32, 1080u32, 100u16),
                                ("1718x1398 @ 125%", 1718, 1398, 125),
                                ("2560x1440 @ 150%", 2560, 1440, 150),
                            ] {
                                if ui.button(lbl).clicked() {
                                    self.hypr_test_w = pw;
                                    self.hypr_test_h = ph;
                                    self.hypr_test_scale_pct = psc;
                                    let req = reach_proto::control::DisplayRequest {
                                        width: pw,
                                        height: ph,
                                        scale_permille: psc * 10,
                                        refresh_mhz: 60_000,
                                    };
                                    if let Ok(ap) = vdd.apply_display_request(req) {
                                        crate::linux::diag::run_all_probes(&self.shared);
                                        self.clipboard_note = Some(format!(
                                            "Applied {} -> {}x{} scale {:.2} in {:.1} ms",
                                            ap.output_name,
                                            ap.width,
                                            ap.height,
                                            ap.scale,
                                            ap.elapsed_ms
                                        ));
                                    }
                                }
                            }
                        });
                    }
                },
            );
            return;
        }

        #[cfg(all(not(windows), not(target_os = "linux")))]
        {
            let _ = (ctx, snap, p);
            ui.label("Hosting is supported on Windows and Linux (Hyprland).");
            return;
        }

        #[cfg(windows)]
        {
            ui.heading("Host This Windows PC");
            ui.label(
                egui::RichText::new(format!(
                    "This PC: {} ({}) — Start hosting, pair your Linux/Android device once, then connect anytime.",
                    snap.device_name,
                    short_id(&snap.device_id)
                ))
                .color(p.text_secondary),
            );
            ui.add_space(10.0);

            theme::section_card(
                ui,
                p,
                "Broadcast & Connection Control",
                Some("Host desktop capture, virtual display, audio, and local loopback verification"),
                |ui| {
                    ui.horizontal_wrapped(|ui| {
                        if snap.service_running {
                            theme::status_pill(
                                ui,
                                p.bg_elevated,
                                p.success_fg,
                                p.success_fg,
                                "● ReachHost Background Service active (Login/Lock Screen/UAC supported)",
                            );
                        } else if !snap.hosting {
                            let btn = theme::filled_button(
                                "  Start Hosting  ",
                                p.success_fill,
                                p.success_on_fill,
                            );
                            if ui.add(btn).clicked() {
                                let settings = self.shared.lock().unwrap().host_settings.clone();
                                self.host_ctrl = Some(crate::win::host::HostController::start(
                                    self.shared.clone(),
                                    settings,
                                    ctx.clone(),
                                ));
                            }
                        } else {
                            let btn = theme::filled_button(
                                "  Stop Hosting  ",
                                p.danger_fill,
                                p.danger_on_fill,
                            );
                            if ui.add(btn).clicked() {
                                self.open_loopback_when_ready = false;
                                if let Some(mut v) = self.viewer_ctrl.take() {
                                    v.stop();
                                }
                                if let Some(mut c) = self.host_ctrl.take() {
                                    c.stop();
                                }
                            }
                        }

                        let lb_label = if snap.hosting || snap.service_running {
                            "  Open Local Test Stream Window  "
                        } else {
                            "  Start & Open Local Test Stream Window  "
                        };
                        if ui
                            .add(theme::filled_button(
                                lb_label,
                                p.accent_fill,
                                p.accent_on_fill,
                            ))
                            .clicked()
                        {
                            self.start_local_loopback_test(&ctx);
                        }

                        if ui.button("Refresh Displays").clicked() {
                            crate::win::diag::refresh_system_sections(&self.shared);
                        }
                        if ui.button("Copy NodeId").clicked() {
                            self.copy_text(&snap.device_id, "NodeId");
                        }

                        if snap.vdd_installed && !snap.monitors.iter().any(|m| m.is_virtual) {
                            if ui.button("Enable Virtual Display (Extend)").clicked() {
                                crate::win::diag::spawn_enable_virtual_display(
                                    self.shared.clone(),
                                    ctx.clone(),
                                );
                            }
                        }
                    });

                    if snap.vdd_installed && !snap.monitors.iter().any(|m| m.is_virtual) {
                        ui.add_space(6.0);
                        ui.colored_label(
                            p.text_secondary,
                            "Reach Virtual Display is installed and standing by (disabled while idle — it will switch on automatically when a remote device connects).",
                        );
                    }

                    if snap.vdd_needs_update {
                        ui.add_space(6.0);
                        theme::elevated_row_frame(p).show(ui, |ui| {
                            ui.colored_label(
                                p.warning_fg,
                                "Older ReachVDD v1 driver detected — live resolution resizing is blocked (SETMODE_ACCESS_DENIED) until updated.",
                            );
                            if ui.button("Update Virtual Display Driver Now (Admin UAC)").clicked() {
                                match crate::win::vdd::launch_driver_install_uac() {
                                    Ok(path) => {
                                        self.clipboard_note = Some(format!(
                                            "Opened driver updater ({}). Approve UAC, wait for completion, then click Refresh Displays.",
                                            path.display()
                                        ));
                                    }
                                    Err(e) => {
                                        self.clipboard_note =
                                            Some(format!("Driver launch error: {e:#}"))
                                    }
                                }
                            }
                        });
                    }

                    let shown_ticket = snap.host_ticket.as_ref().or(snap.service_ticket.as_ref());
                    if let Some(ticket) = shown_ticket {
                        ui.add_space(8.0);
                        theme::elevated_row_frame(p).show(ui, |ui| {
                            ui.strong(if snap.service_running {
                                "Background Service Connection Code:"
                            } else {
                                "Connection Code (for internet / manual connect):"
                            });
                            ui.horizontal_wrapped(|ui| {
                                let mut preview = ticket.clone();
                                ui.add(
                                    egui::TextEdit::singleline(&mut preview)
                                        .desired_width(420.0)
                                        .interactive(false),
                                );
                                if ui.button("Copy Code").clicked() {
                                    self.copy_text(ticket, "Connection Code");
                                }
                            });
                            if !snap.host_stats_line.is_empty() {
                                ui.monospace(&snap.host_stats_line);
                            }
                            if snap.host_peer.is_some() && snap.host_path.is_known() {
                                let (col, kind_lbl) = match snap.host_path.kind {
                                    PathKind::Direct => (p.success_fg, "Direct"),
                                    PathKind::Relay => (p.warning_fg, "Relay"),
                                    PathKind::Unknown => (p.text_secondary, "Path"),
                                };
                                ui.colored_label(
                                    col,
                                    format!("● Connection Path ({kind_lbl}): {}", snap.host_path.label),
                                );
                            }
                            if !snap.host_audio_stats.is_empty() {
                                ui.monospace(&snap.host_audio_stats);
                            }
                            if !snap.host_mic_stats.is_empty() {
                                ui.monospace(&snap.host_mic_stats);
                            }
                            if snap.host_gamepad_count > 0 {
                                ui.colored_label(
                                    p.accent_fg,
                                    format!(
                                        "Active Virtual Xbox 360 Controllers: {} ({})",
                                        snap.host_gamepad_count,
                                        if snap.vigem_available {
                                            "ViGEmBus"
                                        } else {
                                            "Driver missing"
                                        }
                                    ),
                                );
                            }
                            if snap.host_resize_frozen {
                                let app_name =
                                    snap.host_fullscreen_app.as_deref().unwrap_or("Fullscreen App");
                                ui.colored_label(
                                    p.warning_fg,
                                    format!(
                                        "Virtual display resize FROZEN while '{app_name}' is fullscreen"
                                    ),
                                );
                            }
                        });
                    }
                },
            );

            if let Some((ok, msg)) = &snap.pairing_feedback {
                let col = if *ok { p.success_fg } else { p.warning_fg };
                ui.colored_label(col, msg);
                ui.add_space(4.0);
            }

            theme::section_card(
                ui,
                p,
                "Pair New Device (One-Time PIN / QR Code)",
                Some("Unpaired devices are rejected cleanly until verified with a 6-digit PIN"),
                |ui| {
                    if !snap.hosting {
                        ui.label(
                            egui::RichText::new(
                                "Start Hosting above to generate a 6-digit pairing PIN & QR code.",
                            )
                            .color(p.text_secondary),
                        );
                    } else if let Some(pair) = &snap.active_pairing {
                        let rem = pair
                            .expires_at_unix
                            .saturating_sub(reach_net::trust::now_unix_secs());
                        let mins = rem / 60;
                        let secs = rem % 60;
                        ui.horizontal_wrapped(|ui| {
                            draw_qr_code(ui, pair.qr_size, &pair.qr_modules, 164.0);
                            ui.vertical(|ui| {
                                ui.label("Enter this 6-digit PIN on your remote device:");
                                ui.label(
                                    egui::RichText::new(&pair.pin_display)
                                        .size(32.0)
                                        .monospace()
                                        .strong()
                                        .color(p.accent_fg),
                                );
                                ui.label(
                                    egui::RichText::new(format!(
                                        "Expires in {mins}m {secs:02}s (single-use, max 5 tries)"
                                    ))
                                    .size(12.0)
                                    .color(p.text_secondary),
                                );
                                ui.add_space(6.0);
                                ui.horizontal_wrapped(|ui| {
                                    if ui.button("Copy Pairing Code (reachpair1:...)").clicked() {
                                        self.copy_text(&pair.pairing_code, "Pairing Code");
                                    }
                                    if ui.button("New PIN").clicked() {
                                        if let Some(hc) = &self.host_ctrl {
                                            if let Err(e) = hc.start_pairing(&self.shared) {
                                                self.clipboard_note =
                                                    Some(format!("Pairing error: {e:#}"));
                                            }
                                        }
                                    }
                                    if ui.button("Cancel Pairing").clicked() {
                                        if let Some(hc) = &self.host_ctrl {
                                            hc.cancel_pairing(&self.shared);
                                        }
                                    }
                                });
                            });
                        });
                    } else {
                        ui.horizontal_wrapped(|ui| {
                            let btn = theme::filled_button(
                                "  Pair New Device (PIN / QR)  ",
                                p.accent_fill,
                                p.accent_on_fill,
                            );
                            if ui.add(btn).clicked() {
                                if let Some(hc) = &self.host_ctrl {
                                    if let Err(e) = hc.start_pairing(&self.shared) {
                                        self.clipboard_note = Some(format!("Pairing error: {e:#}"));
                                    }
                                }
                            }
                            ui.label(
                                egui::RichText::new("Generates a 5-minute 6-digit PIN + QR code.")
                                    .color(p.text_secondary),
                            );
                        });
                    }
                },
            );

            theme::section_card(
                ui,
                p,
                &format!("Paired & Trusted Devices ({})", snap.trusted_peers.len()),
                None,
                |ui| {
                    if snap.trusted_peers.is_empty() {
                        ui.label(
                            egui::RichText::new(
                                "No remote devices paired yet. Unpaired devices are rejected until paired with a PIN.",
                            )
                            .color(p.text_secondary),
                        );
                    } else {
                        for peer in &snap.trusted_peers {
                            let mut perms = peer.permissions;
                            let mut perms_changed = false;
                            theme::elevated_row_frame(p).show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.strong(&peer.name);
                                    ui.label(
                                        egui::RichText::new(format!(
                                            "({})",
                                            short_id(&peer.endpoint_id)
                                        ))
                                        .monospace()
                                        .color(p.text_secondary),
                                    );
                                    if !perms.allow_input {
                                        theme::status_pill(
                                            ui,
                                            egui::Color32::from_rgb(58, 38, 12),
                                            egui::Color32::from_rgb(251, 191, 36),
                                            egui::Color32::from_rgb(251, 191, 36),
                                            "VIEW-ONLY",
                                        );
                                    }
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            let revoke_btn = theme::filled_button(
                                                "Revoke",
                                                p.danger_fill,
                                                p.danger_on_fill,
                                            );
                                            if ui.add(revoke_btn).clicked() {
                                                let res = if let Some(hc) = &self.host_ctrl {
                                                    hc.revoke_peer(&peer.endpoint_id, &self.shared)
                                                } else {
                                                    crate::win::host::revoke_peer_offline(
                                                        &peer.endpoint_id,
                                                        &self.shared,
                                                    )
                                                };
                                                match res {
                                                    Ok(()) => {
                                                        self.clipboard_note = Some(format!(
                                                            "Revoked access for {}",
                                                            peer.name
                                                        ));
                                                    }
                                                    Err(e) => {
                                                        self.clipboard_note =
                                                            Some(format!("Revoke failed: {e:#}"));
                                                    }
                                                }
                                            }
                                        },
                                    );
                                });
                                ui.horizontal_wrapped(|ui| {
                                    let mut vo = !perms.allow_input;
                                    if ui.checkbox(&mut vo, "View-Only").changed() {
                                        perms.allow_input = !vo;
                                        perms_changed = true;
                                    }
                                    if ui.checkbox(&mut perms.allow_files, "Files").changed() {
                                        perms_changed = true;
                                    }
                                    if ui
                                        .checkbox(&mut perms.allow_clipboard, "Clipboard")
                                        .changed()
                                    {
                                        perms_changed = true;
                                    }
                                    if ui
                                        .checkbox(&mut perms.allow_mic_gamepads, "Mic & Gamepads")
                                        .changed()
                                    {
                                        perms_changed = true;
                                    }
                                });
                            });
                            if perms_changed {
                                let res = if let Some(hc) = &self.host_ctrl {
                                    hc.update_peer_permissions(
                                        &peer.endpoint_id,
                                        perms,
                                        &self.shared,
                                    )
                                } else {
                                    crate::win::host::update_peer_permissions_offline(
                                        &peer.endpoint_id,
                                        perms,
                                        &self.shared,
                                    )
                                };
                                if let Err(e) = res {
                                    self.clipboard_note =
                                        Some(format!("Permission update failed: {e:#}"));
                                }
                            }
                            ui.add_space(4.0);
                        }
                    }
                },
            );

            self.ui_pinned_apps_section(ui, &snap, p);

            theme::section_card(
                ui,
                p,
                "Stream Settings",
                Some("Saved automatically across restarts — encoder, display, adaptive FEC & audio"),
                |ui| {
                    let mut g = self.shared.lock().unwrap();
                    let before = g.host_settings.clone();
                    let monitors = g.monitors.clone();
                    let s = &mut g.host_settings;

                    let cur_label = if s.target_device.is_empty() {
                        "Auto (Virtual Display — switch on join)".to_string()
                    } else {
                        monitors
                            .iter()
                            .find(|m| m.device_name == s.target_device)
                            .map(|m| m.display_label())
                            .unwrap_or_else(|| s.target_device.clone())
                    };
                    egui::ComboBox::from_label("Target Display")
                        .selected_text(cur_label)
                        .show_ui(ui, |ui| {
                            if cfg!(target_os = "linux") || snap.vdd_installed {
                                ui.selectable_value(
                                    &mut s.target_device,
                                    String::new(),
                                    "Auto (Virtual Display — switch on join)",
                                );
                            }
                            for m in &monitors {
                                ui.selectable_value(
                                    &mut s.target_device,
                                    m.device_name.clone(),
                                    m.display_label(),
                                );
                            }
                        });

                    egui::ComboBox::from_label("Screen Capturer")
                        .selected_text(s.capture_backend.label())
                        .show_ui(ui, |ui| {
                            ui.selectable_value(
                                &mut s.capture_backend,
                                CaptureBackend::Wgc,
                                CaptureBackend::Wgc.label(),
                            );
                            ui.selectable_value(
                                &mut s.capture_backend,
                                CaptureBackend::Dda,
                                CaptureBackend::Dda.label(),
                            );
                        });

                    egui::ComboBox::from_label("Video Codec")
                        .selected_text(s.codec.label())
                        .show_ui(ui, |ui| {
                            for c in [
                                CodecChoice::Auto,
                                CodecChoice::Av1,
                                CodecChoice::Hevc,
                                CodecChoice::H264,
                            ] {
                                ui.selectable_value(&mut s.codec, c, c.label());
                            }
                        });

                    ui.add(
                        egui::Slider::new(&mut s.bitrate_mbps, 5..=120).text("Max Mbps bitrate"),
                    );
                    let host_fps_lbl = match s.target_fps {
                        0 => "Auto (Match Client)".to_string(),
                        15 => "15 Hz (Low BW)".to_string(),
                        30 => "30 Hz (Stability)".to_string(),
                        hz => format!("{hz} Hz"),
                    };
                    egui::ComboBox::from_label("Target Refresh Rate")
                        .selected_text(host_fps_lbl)
                        .show_ui(ui, |ui| {
                            for (hz, lbl) in [
                                (0u32, "Auto (Match Client)"),
                                (15, "15 Hz (Low BW)"),
                                (30, "30 Hz (Stability)"),
                                (60, "60 Hz"),
                                (120, "120 Hz"),
                                (144, "144 Hz"),
                            ] {
                                ui.selectable_value(&mut s.target_fps, hz, lbl);
                            }
                        });
                    ui.checkbox(&mut s.hdr_p010, "HDR 10-bit (P010 for HEVC / AV1)");
                    ui.checkbox(
                        &mut s.adaptive_bitrate,
                        "Adaptive Bitrate & FEC (auto-scale on congestion or packet loss)",
                    );
                    egui::ComboBox::from_label("Network Impairment Simulator")
                        .selected_text(s.net_sim.label())
                        .show_ui(ui, |ui| {
                            for preset in [
                                NetSimPreset::Off,
                                NetSimPreset::Loss2Pct,
                                NetSimPreset::StarlinkJitter,
                                NetSimPreset::Tight10Mbps,
                            ] {
                                ui.selectable_value(&mut s.net_sim, preset, preset.label());
                            }
                        });
                    ui.checkbox(
                        &mut s.gpu_priority,
                        "Raise GPU Scheduling Priority (recommended for games)",
                    );
                    ui.checkbox(
                        &mut s.enable_audio,
                        "Stream system audio (WASAPI Loopback -> Opus 5ms)",
                    );
                    ui.add_enabled(
                        s.enable_audio,
                        egui::Checkbox::new(
                            &mut s.mute_host_speakers,
                            "Mute host PC speakers while streaming (routes to silent virtual sink & restores on disconnect)",
                        ),
                    );
                    let cur_silent_label = if s.silent_audio_device_id.is_empty() {
                        "Auto-detect Silent Sink (Steam Streaming Speakers / VB-Cable)".to_string()
                    } else {
                        snap.audio_render_devices
                            .iter()
                            .find(|d| d.id == s.silent_audio_device_id)
                            .map(|d| d.name.clone())
                            .unwrap_or_else(|| "Selected Sink (missing)".to_string())
                    };
                    ui.add_enabled_ui(s.enable_audio && s.mute_host_speakers, |ui| {
                        egui::ComboBox::from_label("Silent Speaker Sink")
                            .selected_text(cur_silent_label)
                            .show_ui(ui, |ui| {
                                ui.selectable_value(
                                    &mut s.silent_audio_device_id,
                                    String::new(),
                                    "Auto-detect Silent Sink (Steam Streaming Speakers / VB-Cable)",
                                );
                                for d in &snap.audio_render_devices {
                                    let is_silent = crate::win::audio::classify_silent_sink_priority(
                                        &d.name,
                                        &d.id,
                                        &s.virtual_mic_device_id,
                                    )
                                    .is_some();
                                    let lbl = if is_silent {
                                        format!("★ {} [Silent Sink]", d.name)
                                    } else {
                                        d.name.clone()
                                    };
                                    ui.selectable_value(
                                        &mut s.silent_audio_device_id,
                                        d.id.clone(),
                                        lbl,
                                    );
                                }
                            });
                    });
                    ui.checkbox(
                        &mut s.live_resize_virtual,
                        "Live-resize Virtual Display to match client window",
                    );
                    ui.checkbox(
                        &mut s.freeze_on_fullscreen,
                        "Freeze Virtual Display resolution while a fullscreen game is active",
                    );
                    ui.checkbox(
                        &mut s.solo_virtual_display,
                        "Switch displays on remote connect (keep Virtual Display disabled while idle; switch off physical screens during remote sessions)",
                    );
                    ui.checkbox(
                        &mut s.keep_awake_while_streaming,
                        "Keep this PC awake while a remote device is connected (normal Windows sleep resumes on disconnect)",
                    );
                    ui.checkbox(
                        &mut s.auto_lock_on_disconnect,
                        "Auto-lock Windows when remote session disconnects",
                    );
                    ui.label(
                        egui::RichText::new(
                            "Note: Remote unlock on Windows requires the ReachHost background service (Settings -> Advanced Diagnostics).",
                        )
                        .size(11.5)
                        .color(p.text_muted),
                    );
                    ui.checkbox(
                        &mut s.allow_clipboard,
                        "Sync clipboard (text & images) with connected client",
                    );
                    ui.checkbox(
                        &mut s.enable_gamepads,
                        "Forward gamepads to virtual Xbox 360 controllers (ViGEmBus + rumble)",
                    );
                    ui.checkbox(
                        &mut s.allow_client_mic,
                        "Allow client microphone forwarding -> Virtual Mic (5ms Opus)",
                    );

                    let cur_mic_label = if s.virtual_mic_device_id.is_empty() {
                        "Auto-detect Virtual Audio Cable (VB-CABLE / VoiceMeeter)".to_string()
                    } else {
                        snap.audio_render_devices
                            .iter()
                            .find(|d| d.id == s.virtual_mic_device_id)
                            .map(|d| d.name.clone())
                            .unwrap_or_else(|| "Selected Device (missing)".to_string())
                    };
                    egui::ComboBox::from_label("Virtual Mic Output Device")
                        .selected_text(cur_mic_label)
                        .show_ui(ui, |ui| {
                            ui.selectable_value(
                                &mut s.virtual_mic_device_id,
                                String::new(),
                                "Auto-detect Virtual Audio Cable (VB-CABLE / VoiceMeeter)",
                            );
                            for d in &snap.audio_render_devices {
                                let lbl = if d.is_virtual_cable {
                                    format!("★ {} [Virtual Cable]", d.name)
                                } else {
                                    d.name.clone()
                                };
                                ui.selectable_value(&mut s.virtual_mic_device_id, d.id.clone(), lbl);
                            }
                        });

                    ui.add_space(6.0);
                    let vcol = if snap.vigem_available {
                        p.success_fg
                    } else {
                        p.warning_fg
                    };
                    let vtxt = if snap.vigem_status.is_empty() {
                        "ViGEmBus Driver: Checking..."
                    } else {
                        snap.vigem_status.as_str()
                    };
                    ui.colored_label(vcol, format!("Gamepad Driver: {vtxt}"));

                    let mcol = if snap.virtual_mic_available {
                        p.success_fg
                    } else {
                        p.warning_fg
                    };
                    let mtxt = if snap.virtual_mic_status.is_empty() {
                        "Virtual Mic Sink: Checking..."
                    } else {
                        snap.virtual_mic_status.as_str()
                    };
                    let scol = if snap.silent_audio_available {
                        p.success_fg
                    } else {
                        p.warning_fg
                    };
                    let stxt = if snap.silent_audio_status.is_empty() {
                        "Checking...".to_string()
                    } else {
                        snap.silent_audio_status.clone()
                    };
                    ui.colored_label(scol, format!("Silent Speaker Sink: {stxt}"));
                    ui.colored_label(mcol, format!("Virtual Mic Sink: {mtxt}"));
                    if g.host_settings != before {
                        g.host_settings.save(&crate::identity::host_settings_path(false));
                    }
                },
            );

            self.ui_relay_config_box(ui, &snap, p);
        }
    }

    fn ui_relay_config_box(
        &mut self,
        ui: &mut egui::Ui,
        snap: &crate::state::SharedState,
        p: Palette,
    ) {
        theme::section_card(
            ui,
            p,
            "Internet Relay",
            Some("Use n0 default public relays or point to a self-hosted iroh-relay VPS"),
            |ui| {
                ui.label(format!("Active Relay Mode: {}", snap.relay_mode_label));
                ui.horizontal_wrapped(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.relay_url_input)
                            .hint_text("https://relay.yourdomain.com/ (blank = n0 public relays)")
                            .desired_width(380.0),
                    );
                    if ui.button("Save Relay URL").clicked() {
                        let raw = self.relay_url_input.trim().to_string();
                        let arg = if raw.is_empty() {
                            None
                        } else {
                            Some(raw.as_str())
                        };
                        match RelaySettingsStore::load(crate::identity::relay_config_path(false))
                            .and_then(|mut s| s.set_custom_url(arg))
                        {
                            Ok(_saved) => {
                                #[cfg(windows)]
                                if let Ok(mut svc_store) =
                                    RelaySettingsStore::load(crate::identity::relay_config_path(true))
                                {
                                    let _ = svc_store.set_custom_url(_saved.as_deref());
                                }
                                let (_m, label, url_str) =
                                    crate::net_cfg::configured_relay_mode(false);
                                self.relay_url_input = url_str.clone();
                                if let Ok(mut g) = self.shared.lock() {
                                    g.relay_mode_label = label.clone();
                                    g.custom_relay_url = url_str;
                                }
                                self.clipboard_note = Some(format!(
                                    "Saved relay mode: {label} (restart hosting if currently active)."
                                ));
                            }
                            Err(e) => {
                                self.clipboard_note = Some(format!("Invalid relay URL: {e:#}"));
                            }
                        }
                    }
                    if ui.button("Reset to n0 Default").clicked() {
                        if let Ok(mut s) =
                            RelaySettingsStore::load(crate::identity::relay_config_path(false))
                        {
                            let _ = s.set_custom_url(None);
                        }
                        #[cfg(windows)]
                        if let Ok(mut svc_store) =
                            RelaySettingsStore::load(crate::identity::relay_config_path(true))
                        {
                            let _ = svc_store.set_custom_url(None);
                        }
                        let (_m, label, url_str) = crate::net_cfg::configured_relay_mode(false);
                        self.relay_url_input.clear();
                        if let Ok(mut g) = self.shared.lock() {
                            g.relay_mode_label = label.clone();
                            g.custom_relay_url = url_str;
                        }
                        self.clipboard_note = Some("Reset to n0 Public Relays (Auto).".into());
                    }
                });
                ui.label(
                    egui::RichText::new(
                        "Self-host bundle: deploy/relay/ (iroh-relay Docker Compose + systemd + TLS).",
                    )
                    .size(12.0)
                    .color(p.text_muted),
                );
            },
        );
    }

    fn sync_host_pinned_apps(&self, store: &reach_net::apps::PinnedAppStore) {
        let apps = store.apps().to_vec();
        let wire = store.wire_apps();
        #[cfg(windows)]
        {
            let svc_path = crate::identity::pinned_apps_path(true);
            if svc_path != crate::identity::pinned_apps_path(false)
                && svc_path.parent().is_some_and(|d| d.exists())
            {
                if let Ok(raw) = std::fs::read(store.path()) {
                    let _ = std::fs::write(&svc_path, raw);
                }
            }
            if let Some(hc) = &self.host_ctrl {
                hc.notify_pinned_apps_changed(wire);
            }
        }
        #[cfg(target_os = "linux")]
        {
            if let Some(ctrl) = &self.linux_host_ctrl {
                ctrl.notify_pinned_apps_changed(wire);
            }
        }
        if let Ok(mut g) = self.shared.lock() {
            g.host_pinned_apps = apps;
        }
    }

    fn ui_pinned_apps_section(
        &mut self,
        ui: &mut egui::Ui,
        snap: &crate::state::SharedState,
        p: Palette,
    ) {
        theme::section_card(
            ui,
            p,
            &format!("Pinned Apps & Game Launchers ({})", snap.host_pinned_apps.len()),
            Some("Shown as one-tap quick-launch chips on connected clients. Launched apps stay running if you disconnect."),
            |ui| {
                if snap.host_pinned_apps.is_empty() {
                    ui.label(
                        egui::RichText::new(
                            "No pinned apps yet. Click Re-Scan Steam / Playnite or + Add App...",
                        )
                        .color(p.text_secondary),
                    );
                } else {
                    for app in &snap.host_pinned_apps {
                        theme::elevated_row_frame(p).show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.strong(&app.name);
                                let badge_lbl = if app.category == "game" { "GAME" } else { "APP" };
                                theme::status_pill(ui, p.bg_card, p.accent_fg, p.accent_fg, badge_lbl);
                                let mut cmd_preview = app.executable.clone();
                                if !app.args.is_empty() {
                                    cmd_preview.push(' ');
                                    cmd_preview.push_str(&app.args.join(" "));
                                }
                                ui.label(
                                    egui::RichText::new(cmd_preview)
                                        .size(11.5)
                                        .monospace()
                                        .color(p.text_muted),
                                );
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if ui
                                            .add(theme::filled_button(
                                                "Remove",
                                                p.danger_fill,
                                                p.danger_on_fill,
                                            ))
                                            .clicked()
                                        {
                                            match reach_net::apps::PinnedAppStore::load_or_detect(
                                                crate::identity::pinned_apps_path(false),
                                            ) {
                                                Ok(mut store) => match store.remove(&app.id) {
                                                    Ok(_) => {
                                                        self.sync_host_pinned_apps(&store);
                                                        self.clipboard_note =
                                                            Some(format!("Removed pinned app {}", app.name));
                                                    }
                                                    Err(e) => {
                                                        self.clipboard_note =
                                                            Some(format!("Failed removing app: {e:#}"));
                                                    }
                                                },
                                                Err(e) => {
                                                    self.clipboard_note =
                                                        Some(format!("Failed loading pinned apps: {e:#}"));
                                                }
                                            }
                                        }
                                    },
                                );
                            });
                        });
                        ui.add_space(4.0);
                    }
                }

                ui.add_space(6.0);
                ui.collapsing("Optional custom name & arguments", |ui| {
                    ui.horizontal(|ui| {
                        ui.label("Name:");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.custom_app_name)
                                .hint_text("Auto from file name")
                                .desired_width(180.0),
                        );
                        ui.label("Args:");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.custom_app_args)
                                .hint_text("e.g. -tenfoot --fullscreen")
                                .desired_width(220.0),
                        );
                    });
                });

                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .add(theme::filled_button(
                            "+ Add App...",
                            p.accent_fill,
                            p.accent_on_fill,
                        ))
                        .clicked()
                    {
                        #[cfg_attr(not(windows), allow(unused_mut))]
                        let mut dlg = rfd::FileDialog::new().set_title("Choose app or game launcher");
                        #[cfg(windows)]
                        {
                            dlg = dlg.add_filter("Executables", &["exe", "bat", "lnk"]);
                        }
                        if let Some(picked) = dlg.pick_file() {
                            let name = if self.custom_app_name.trim().is_empty() {
                                reach_net::apps::clean_display_name_from_path(&picked)
                            } else {
                                self.custom_app_name.trim().to_string()
                            };
                            let args = reach_net::apps::parse_simple_args(&self.custom_app_args);
                            let exe = picked.to_string_lossy().to_string();
                            match reach_net::apps::PinnedAppStore::load_or_detect(
                                crate::identity::pinned_apps_path(false),
                            ) {
                                Ok(mut store) => {
                                    match store.add_custom(name.clone(), exe, args, "app".into()) {
                                        Ok(_) => {
                                            self.custom_app_name.clear();
                                            self.custom_app_args.clear();
                                            self.sync_host_pinned_apps(&store);
                                            self.clipboard_note =
                                                Some(format!("Pinned app: {name}"));
                                        }
                                        Err(e) => {
                                            self.clipboard_note =
                                                Some(format!("Failed adding app: {e:#}"));
                                        }
                                    }
                                }
                                Err(e) => {
                                    self.clipboard_note =
                                        Some(format!("Failed loading pinned apps: {e:#}"));
                                }
                            }
                        }
                    }

                    if ui.button("Re-Scan Steam / Playnite").clicked() {
                        match reach_net::apps::PinnedAppStore::load_or_detect(
                            crate::identity::pinned_apps_path(false),
                        ) {
                            Ok(mut store) => match store.rescan_detected() {
                                Ok(added) => {
                                    self.sync_host_pinned_apps(&store);
                                    self.clipboard_note = Some(if added > 0 {
                                        format!("Re-scan found {added} new launcher(s).")
                                    } else {
                                        "Re-scan complete — no new Steam/Playnite launchers found.".into()
                                    });
                                }
                                Err(e) => {
                                    self.clipboard_note = Some(format!("Re-scan failed: {e:#}"));
                                }
                            },
                            Err(e) => {
                                self.clipboard_note =
                                    Some(format!("Failed loading pinned apps: {e:#}"));
                            }
                        }
                    }
                });
            },
        );
    }

    fn ui_connect(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        snap: &crate::state::SharedState,
        p: Palette,
    ) {
        ui.heading("Connect to a Host PC");
        ui.label(
            egui::RichText::new(format!(
                "This Device: {} ({})",
                snap.device_name,
                short_id(&snap.device_id)
            ))
            .color(p.text_secondary),
        );
        if !snap.client_status_line.is_empty() {
            let is_err = snap.client_status_line.starts_with("Client error:")
                || snap.client_status_line.starts_with("Disconnected:")
                || snap.client_status_line.starts_with("Viewer disconnected:");
            if is_err {
                theme::elevated_row_frame(p).show(ui, |ui| {
                    ui.colored_label(p.warning_fg, &snap.client_status_line);
                });
            } else {
                ui.monospace(&snap.client_status_line);
            }
        }
        ui.add_space(6.0);

        if snap.streaming_client {
            if snap.client_path.is_known() {
                let (col, kind_lbl) = match snap.client_path.kind {
                    PathKind::Direct => (p.success_fg, "Direct"),
                    PathKind::Relay => (p.warning_fg, "Relay"),
                    PathKind::Unknown => (p.text_secondary, "Path"),
                };
                ui.colored_label(
                    col,
                    format!("● Stream Path ({kind_lbl}): {}", snap.client_path.label),
                );
            }
            if let Some(ctrl_tx) = &snap.client_ctrl_tx {
                theme::section_card(
                    ui,
                    p,
                    "Live Capture Target (Multi-Monitor & Seamless App Windows)",
                    Some("Shortcuts: Ctrl+Alt+N cycles monitors · Ctrl+Alt+1..9 jumps directly"),
                    |ui| {
                        ui.horizontal(|ui| {
                            if ui.small_button("Refresh Sources").clicked() {
                                let _ = ctrl_tx.send(reach_proto::control::ClientMsg::ListCaptureSources);
                            }
                        });
                        if !snap.remote_monitors.is_empty() {
                            ui.label("Host Monitors:");
                            ui.horizontal_wrapped(|ui| {
                                for (i, m) in snap.remote_monitors.iter().enumerate() {
                                    let is_active = snap.remote_active_target.as_ref()
                                        == Some(&reach_proto::control::CaptureTarget::Monitor(
                                            m.id.clone(),
                                        ));
                                    let virt = if m.is_virtual {
                                        " [VDD]"
                                    } else if m.is_primary {
                                        " [Primary]"
                                    } else {
                                        ""
                                    };
                                    let lbl = format!(
                                        "{}: {} ({}x{}@{}Hz){virt}",
                                        i + 1,
                                        m.id,
                                        m.width,
                                        m.height,
                                        m.refresh_hz
                                    );
                                    if ui.selectable_label(is_active, lbl).clicked() {
                                        let _ = ctrl_tx.send(
                                            reach_proto::control::ClientMsg::SelectCaptureTarget(
                                                reach_proto::control::CaptureTarget::Monitor(
                                                    m.id.clone(),
                                                ),
                                            ),
                                        );
                                    }
                                }
                            });
                        }
                        ui.label("Seamless App Windows (Per-App WGC):");
                        if snap.remote_windows.is_empty() {
                            ui.label(
                                egui::RichText::new(
                                    "None reported yet (click Refresh Sources, or host is Linux/single-output).",
                                )
                                .size(12.0)
                                .color(p.text_muted),
                            );
                        } else {
                            ui.horizontal_wrapped(|ui| {
                                for w in &snap.remote_windows {
                                    let is_active = snap.remote_active_target.as_ref()
                                        == Some(&reach_proto::control::CaptureTarget::Window(w.hwnd));
                                    let short_title: String = w.title.chars().take(36).collect();
                                    let app = if w.app_name.is_empty() {
                                        String::new()
                                    } else {
                                        format!(" [{}]", w.app_name)
                                    };
                                    let lbl = format!("{short_title}{app} ({}x{})", w.width, w.height);
                                    if ui.selectable_label(is_active, lbl).clicked() {
                                        let _ = ctrl_tx.send(
                                            reach_proto::control::ClientMsg::SelectCaptureTarget(
                                                reach_proto::control::CaptureTarget::Window(w.hwnd),
                                            ),
                                        );
                                    }
                                }
                            });
                        }
                        if !snap.remote_pinned_apps.is_empty() {
                            ui.add_space(4.0);
                            ui.label("Launch on Host:");
                            ui.horizontal_wrapped(|ui| {
                                for app in &snap.remote_pinned_apps {
                                    if ui.small_button(format!("▶ {}", app.name)).clicked() {
                                        let _ = ctrl_tx.send(
                                            reach_proto::control::ClientMsg::LaunchApp {
                                                app_id: app.id.clone(),
                                            },
                                        );
                                    }
                                }
                            });
                        }
                    },
                );
            }
        }

        if let Some((ok, msg)) = &snap.pairing_feedback {
            let col = if *ok { p.success_fg } else { p.warning_fg };
            ui.colored_label(col, msg);
            ui.add_space(4.0);
        }

        if let Some(prompt) = &snap.auth_prompt {
            theme::section_card(
                ui,
                p,
                &format!(
                    "Device Pairing Required — {} ({})",
                    prompt.host_name,
                    short_id(&prompt.ticket.endpoint_id)
                ),
                Some(&prompt.message),
                |ui| {
                    let mut pin_edit = prompt.prefilled_pin.clone();
                    ui.horizontal_wrapped(|ui| {
                        ui.label("6-digit PIN:");
                        ui.add(
                            egui::TextEdit::singleline(&mut pin_edit)
                                .hint_text("123456")
                                .desired_width(110.0),
                        );
                        if pin_edit != prompt.prefilled_pin {
                            if let Ok(mut g) = self.shared.lock() {
                                if let Some(prm) = g.auth_prompt.as_mut() {
                                    prm.prefilled_pin = pin_edit.clone();
                                }
                            }
                        }
                        let busy = snap.busy_task.is_some();
                        let can_pair =
                            !busy && pin_edit.chars().filter(|c| c.is_ascii_digit()).count() == 6;
                        let pair_btn = theme::filled_button(
                            "  Confirm & Pair  ",
                            p.success_fill,
                            p.success_on_fill,
                        );
                        if ui.add_enabled(can_pair, pair_btn).clicked() {
                            crate::pairing::spawn_pair_request(
                                prompt.ticket.clone(),
                                pin_edit,
                                self.shared.clone(),
                                ctx.clone(),
                            );
                        }
                        if ui.button("Cancel").clicked() {
                            if let Ok(mut g) = self.shared.lock() {
                                g.auth_prompt = None;
                            }
                        }
                    });
                },
            );
        }

        let lan_hosts = self.scanner.discovered_hosts();

        {
            let mut ticket_changed = false;
            let mut g = self.shared.lock().unwrap();
            for (_id, st) in g.host_online_status.iter_mut() {
                if matches!(st, HostOnlineState::OnlineLan { .. })
                    && !lan_hosts.iter().any(|lh| &lh.ticket.endpoint_id == _id)
                {
                    *st = HostOnlineState::Unknown;
                }
            }
            for lh in &lan_hosts {
                g.host_online_status.insert(
                    lh.ticket.endpoint_id.clone(),
                    HostOnlineState::OnlineLan {
                        ip: lh.source_ip.ip().to_string(),
                    },
                );
                if let Some(sh) = g
                    .saved_hosts
                    .iter_mut()
                    .find(|s| s.endpoint_id == lh.ticket.endpoint_id)
                {
                    if sh.last_ticket != lh.ticket {
                        sh.last_ticket = lh.ticket.clone();
                        sh.name = lh.ticket.host_name.clone();
                        ticket_changed = true;
                    }
                }
            }
            if ticket_changed {
                if let Ok(mut store) = SavedHostStore::load(crate::identity::saved_hosts_path()) {
                    for lh in &lan_hosts {
                        if store.get(&lh.ticket.endpoint_id).is_some() {
                            let _ = store.upsert_from_ticket(lh.ticket.clone(), false);
                        }
                    }
                }
            }
        }
        let snap = self.shared.lock().unwrap().clone();

        theme::section_card(
            ui,
            p,
            &format!("Saved Hosts ({})", snap.saved_hosts.len()),
            Some("Configured hosts with per-device codec, refresh rate, and HDR preferences"),
            |ui| {
                ui.horizontal(|ui| {
                    let probe_list: Vec<_> = snap
                        .saved_hosts
                        .iter()
                        .filter(|h| {
                            !matches!(
                                snap.host_online_status.get(&h.endpoint_id),
                                Some(HostOnlineState::OnlineLan { .. })
                            )
                        })
                        .cloned()
                        .collect();
                    if ui
                        .add_enabled(!probe_list.is_empty(), egui::Button::new("Check Online Status"))
                        .clicked()
                    {
                        crate::pairing::spawn_probe_saved_hosts(
                            probe_list,
                            self.shared.clone(),
                            ctx.clone(),
                        );
                    }
                });

                if snap.saved_hosts.is_empty() {
                    ui.add_space(4.0);
                    ui.label(
                        egui::RichText::new(
                            "No saved hosts yet. Connect to or pair with a host below to pin it here.",
                        )
                        .color(p.text_secondary),
                    );
                } else {
                    ui.add_space(6.0);
                    for saved in &snap.saved_hosts {
                        let online = snap
                            .host_online_status
                            .get(&saved.endpoint_id)
                            .cloned()
                            .unwrap_or(HostOnlineState::Unknown);
                        let lan_match = lan_hosts
                            .iter()
                            .find(|lh| lh.ticket.endpoint_id == saved.endpoint_id);
                        let ticket = lan_match
                            .map(|lh| lh.ticket.clone())
                            .unwrap_or_else(|| saved.last_ticket.clone());

                        let (dot_col, status_txt) = match &online {
                            HostOnlineState::OnlineLan { ip } => {
                                (p.success_fg, format!("● Online (LAN {ip})"))
                            }
                            HostOnlineState::OnlineRemote { busy: true } => {
                                (p.warning_fg, "● Online (In Session)".into())
                            }
                            HostOnlineState::OnlineRemote { busy: false } => {
                                (p.success_fg, "● Online (Remote)".into())
                            }
                            HostOnlineState::Checking => {
                                (p.accent_fg, "◌ Checking...".into())
                            }
                            HostOnlineState::Offline => (p.text_muted, "○ Offline".into()),
                            HostOnlineState::Unknown => {
                                (p.text_secondary, "• Saved".into())
                            }
                        };

                        theme::elevated_row_frame(p).show(ui, |ui| {
                            ui.horizontal_wrapped(|ui| {
                                ui.colored_label(dot_col, status_txt);
                                ui.strong(&saved.name);
                                ui.label(
                                    egui::RichText::new(format!(
                                        "({})",
                                        short_id(&saved.endpoint_id)
                                    ))
                                    .monospace()
                                    .color(p.text_muted),
                                );
                                if saved.paired {
                                    theme::status_pill(
                                        ui,
                                        p.bg_card,
                                        p.success_fg,
                                        p.success_fg,
                                        "Paired",
                                    );
                                } else {
                                    theme::status_pill(
                                        ui,
                                        p.warning_bg,
                                        p.warning_fg,
                                        p.warning_fg,
                                        "Unpaired",
                                    );
                                }
                                if !saved.settings.live_resize {
                                    theme::status_pill(
                                        ui,
                                        p.warning_bg,
                                        p.warning_fg,
                                        p.warning_fg,
                                        "Fixed Size",
                                    );
                                }

                                let action_label = if matches!(
                                    online,
                                    HostOnlineState::OnlineRemote { busy: true }
                                ) {
                                    "Take Over"
                                } else {
                                    "Connect (Desktop)"
                                };
                                let conn_btn = theme::filled_button(
                                    action_label,
                                    p.success_fill,
                                    p.success_on_fill,
                                );
                                if ui.add_enabled(!snap.streaming_client, conn_btn).clicked() {
                                    self.connect_with_ticket(
                                        ticket.clone(),
                                        Some(saved.settings.clone()),
                                        false,
                                        None,
                                        ctx,
                                    );
                                }

                                let is_online = matches!(
                                    online,
                                    HostOnlineState::OnlineLan { .. }
                                        | HostOnlineState::OnlineRemote { .. }
                                );
                                let is_waking_this = self
                                    .waking_host
                                    .as_ref()
                                    .is_some_and(|w| w.endpoint_id == saved.endpoint_id);
                                if is_waking_this {
                                    if let Some(w) = &self.waking_host {
                                        let rem = 45u64.saturating_sub(w.started_at.elapsed().as_secs());
                                        ui.spinner();
                                        ui.colored_label(
                                            p.warning_fg,
                                            format!("Waking... ({rem}s)"),
                                        );
                                        if ui.button("Cancel").clicked() {
                                            w.cancel.store(true, Ordering::Relaxed);
                                            self.waking_host = None;
                                            self.clipboard_note =
                                                Some(format!("Cancelled Wake-on-LAN for {}", saved.name));
                                        }
                                    }
                                } else if !is_online && !saved.wol_macs.is_empty() {
                                    let wake_enabled =
                                        !snap.streaming_client && self.waking_host.is_none();
                                    if ui
                                        .add_enabled(wake_enabled, egui::Button::new("Wake PC"))
                                        .clicked()
                                    {
                                        self.start_wake_host(saved, ticket.clone(), ctx);
                                    }
                                }

                                if ui
                                    .button("Create Shortcut")
                                    .on_hover_text("Create a one-click desktop/launcher shortcut for this PC")
                                    .clicked()
                                {
                                    match crate::shortcuts::create_launcher_shortcut(
                                        &saved.name,
                                        &saved.endpoint_id,
                                        None,
                                        false,
                                    ) {
                                        Ok(sc) => {
                                            ctx.copy_text(sc.hyprland_hint.clone());
                                            self.clipboard_note = Some(format!(
                                                "Shortcut saved: {} (Hyprland bind copied to clipboard: {})",
                                                sc.primary_path.display(),
                                                sc.hyprland_hint
                                            ));
                                        }
                                        Err(e) => {
                                            self.clipboard_note = Some(format!("Could not create shortcut: {e:#}"));
                                        }
                                    }
                                }

                                let is_open =
                                    self.expanded_host_settings.as_deref() == Some(&saved.endpoint_id);
                                if ui
                                    .button(if is_open { "Hide Settings" } else { "Settings" })
                                    .clicked()
                                {
                                    self.expanded_host_settings = if is_open {
                                        None
                                    } else {
                                        Some(saved.endpoint_id.clone())
                                    };
                                }

                                if !saved.paired && ui.button("Pair (PIN)").clicked() {
                                    if let Ok(mut g) = self.shared.lock() {
                                        g.auth_prompt = Some(crate::state::AuthPromptState {
                                            ticket: ticket.clone(),
                                            host_name: saved.name.clone(),
                                            pairing_open: true,
                                            message: format!(
                                                "Click 'Pair New Device (PIN / QR)' on {} and enter the 6-digit PIN below.",
                                                saved.name
                                            ),
                                            prefilled_pin: String::new(),
                                        });
                                    }
                                }

                                if ui.button("Remove").clicked() {
                                    if let Ok(mut store) =
                                        SavedHostStore::load(crate::identity::saved_hosts_path())
                                    {
                                        let _ = store.remove(&saved.endpoint_id);
                                        if let Ok(mut g) = self.shared.lock() {
                                            g.saved_hosts = store.hosts().to_vec();
                                        }
                                    }
                                    if let Ok(mut tstore) = TrustedPeerStore::load(
                                        crate::identity::trusted_hosts_path(),
                                    ) {
                                        let _ = tstore.revoke(&saved.endpoint_id);
                                        if let Ok(mut g) = self.shared.lock() {
                                            g.trusted_hosts = tstore.peers().to_vec();
                                        }
                                    }
                                }
                            });

                            if !saved.pinned_apps.is_empty() {
                                ui.add_space(4.0);
                                ui.horizontal_wrapped(|ui| {
                                    ui.label(
                                        egui::RichText::new("Quick Launch:")
                                            .size(12.0)
                                            .color(p.text_secondary),
                                    );
                                    for app in &saved.pinned_apps {
                                        if ui
                                            .add_enabled(
                                                !snap.streaming_client,
                                                egui::Button::new(format!("▶ {}", app.name)).small(),
                                            )
                                            .clicked()
                                        {
                                            self.connect_with_ticket(
                                                ticket.clone(),
                                                Some(saved.settings.clone()),
                                                false,
                                                Some(crate::state::InitialAppLaunch::DesktopApp {
                                                    app_id: app.id.clone(),
                                                }),
                                                ctx,
                                            );
                                        }
                                        let seam_btn = ui
                                            .add_enabled(
                                                !snap.streaming_client,
                                                egui::Button::new("⧉").small(),
                                            )
                                            .on_hover_text(format!(
                                                "Open {} in a dedicated 1:1 resizable app window (right-click to create app shortcut)",
                                                app.name
                                            ));
                                        if seam_btn.clicked() {
                                            self.connect_with_ticket(
                                                ticket.clone(),
                                                Some(saved.settings.clone()),
                                                false,
                                                Some(crate::state::InitialAppLaunch::SeamlessApp {
                                                    app_id: app.id.clone(),
                                                    app_name: app.name.clone(),
                                                }),
                                                ctx,
                                            );
                                        }
                                        if seam_btn.secondary_clicked() {
                                            match crate::shortcuts::create_launcher_shortcut(
                                                &saved.name,
                                                &saved.endpoint_id,
                                                Some((&app.id, &app.name)),
                                                true,
                                            ) {
                                                Ok(sc) => {
                                                    ctx.copy_text(sc.hyprland_hint.clone());
                                                    self.clipboard_note = Some(format!(
                                                        "Seamless app shortcut saved: {} (Hyprland bind copied)",
                                                        sc.primary_path.display()
                                                    ));
                                                }
                                                Err(e) => {
                                                    self.clipboard_note = Some(format!(
                                                        "Could not create app shortcut: {e:#}"
                                                    ));
                                                }
                                            }
                                        }
                                    }
                                });
                            }

                            if self.expanded_host_settings.as_deref() == Some(&saved.endpoint_id) {
                                ui.add_space(6.0);
                                let mut edited = saved.settings.clone();
                                let prev = edited.clone();
                                ui.indent(format!("host_cfg_{}", saved.endpoint_id), |ui| {
                                    egui::ComboBox::from_id_salt(format!(
                                        "codec_{}",
                                        saved.endpoint_id
                                    ))
                                    .selected_text(edited.codec.label())
                                    .show_ui(ui, |ui| {
                                        for c in [
                                            CodecPref::Auto,
                                            CodecPref::Av1,
                                            CodecPref::Hevc,
                                            CodecPref::H264,
                                        ] {
                                            ui.selectable_value(&mut edited.codec, c, c.label());
                                        }
                                    });
                                    ui.add(
                                        egui::Slider::new(&mut edited.max_bitrate_mbps, 5..=120)
                                            .text("Max Mbps bitrate"),
                                    );
                                    let client_fps_lbl = match edited.target_fps {
                                        0 => "Auto (Match Display)".to_string(),
                                        15 => "15 Hz (Low BW)".to_string(),
                                        30 => "30 Hz (Stability)".to_string(),
                                        hz => format!("{hz} Hz"),
                                    };
                                    egui::ComboBox::from_id_salt(format!(
                                        "fps_{}",
                                        saved.endpoint_id
                                    ))
                                    .selected_text(client_fps_lbl)
                                    .show_ui(ui, |ui| {
                                        for (hz, lbl) in [
                                            (0u32, "Auto (Match Display)"),
                                            (15, "15 Hz (Low BW)"),
                                            (30, "30 Hz (Stability)"),
                                            (60, "60 Hz"),
                                            (120, "120 Hz"),
                                            (144, "144 Hz"),
                                        ] {
                                            ui.selectable_value(&mut edited.target_fps, hz, lbl);
                                        }
                                    });
                                    let scale_lbl = match edited.display_scale_pct {
                                        0 => "Auto (Match Client DPI)".to_string(),
                                        pct => format!("{pct}%"),
                                    };
                                    egui::ComboBox::from_id_salt(format!(
                                        "scale_{}",
                                        saved.endpoint_id
                                    ))
                                    .selected_text(format!("Display Scale: {scale_lbl}"))
                                    .show_ui(ui, |ui| {
                                        for (pct, lbl) in [
                                            (0u16, "Auto (Match Client DPI)"),
                                            (100, "100%"),
                                            (125, "125%"),
                                            (150, "150%"),
                                            (175, "175%"),
                                            (200, "200%"),
                                        ] {
                                            ui.selectable_value(
                                                &mut edited.display_scale_pct,
                                                pct,
                                                lbl,
                                            );
                                        }
                                    });
                                    egui::ComboBox::from_id_salt(format!(
                                        "pres_{}",
                                        saved.endpoint_id
                                    ))
                                    .selected_text(edited.presentation.label())
                                    .show_ui(ui, |ui| {
                                        for pr in [
                                            PresentationMode::LowestLatency,
                                            PresentationMode::Smooth,
                                        ] {
                                            ui.selectable_value(
                                                &mut edited.presentation,
                                                pr,
                                                pr.label(),
                                            );
                                        }
                                    });
                                    ui.checkbox(&mut edited.hdr_enabled, "Prefer HDR 10-bit (P010 PQ)");
                                    ui.checkbox(&mut edited.audio_enabled, "Enable host audio");
                                    ui.checkbox(
                                        &mut edited.live_resize,
                                        "Live-resize host display to match window",
                                    );
                                    ui.checkbox(
                                        &mut edited.allow_files,
                                        "Allow file transfers for this host",
                                    );
                                    ui.checkbox(
                                        &mut edited.allow_clipboard,
                                        "Allow clipboard sync (text & image)",
                                    );
                                    ui.add_space(4.0);
                                    ui.horizontal(|ui| {
                                        ui.label("Wake-on-LAN MAC(s):");
                                        let draft = self
                                            .wol_mac_drafts
                                            .entry(saved.endpoint_id.clone())
                                            .or_insert_with(|| saved.wol_macs.join(", "));
                                        ui.add(
                                            egui::TextEdit::singleline(draft)
                                                .hint_text("Auto-detected on connect (AA:BB:CC:DD:EE:FF)")
                                                .desired_width(240.0),
                                        );
                                        if ui.button("Save MAC").clicked() {
                                            let trimmed = draft.trim().to_string();
                                            let parsed = reach_net::wol::parse_mac_csv(&trimmed);
                                            if !trimmed.is_empty() && parsed.is_empty() {
                                                self.clipboard_note = Some(
                                                    "Invalid MAC address — use AA:BB:CC:DD:EE:FF".into(),
                                                );
                                            } else if let Ok(mut store) = SavedHostStore::load(
                                                crate::identity::saved_hosts_path(),
                                            ) {
                                                let _ = store.update_wol_macs(
                                                    &saved.endpoint_id,
                                                    parsed.clone(),
                                                );
                                                *draft = parsed.join(", ");
                                                if let Ok(mut g) = self.shared.lock() {
                                                    g.saved_hosts = store.hosts().to_vec();
                                                }
                                                self.clipboard_note = Some(if parsed.is_empty() {
                                                    format!(
                                                        "Cleared Wake-on-LAN MACs for {}",
                                                        saved.name
                                                    )
                                                } else {
                                                    format!(
                                                        "Saved {} Wake-on-LAN MAC(s) for {}",
                                                        parsed.len(),
                                                        saved.name
                                                    )
                                                });
                                            }
                                        }
                                    });
                                });
                                if edited != prev {
                                    if let Ok(mut store) =
                                        SavedHostStore::load(crate::identity::saved_hosts_path())
                                    {
                                        let _ = store.update_settings(&saved.endpoint_id, edited);
                                        if let Ok(mut g) = self.shared.lock() {
                                            g.saved_hosts = store.hosts().to_vec();
                                        }
                                    }
                                }
                            }
                        });
                        ui.add_space(6.0);
                    }
                }
            },
        );

        theme::section_card(
            ui,
            p,
            "Discovered on Local Network",
            Some("Automatic LAN UDP discovery on port 49872"),
            |ui| {
                if let Some(err) = self.scanner.bind_error() {
                    ui.label(
                        egui::RichText::new(format!("LAN listener note: {err}"))
                            .color(p.warning_fg),
                    );
                }
                if lan_hosts.is_empty() {
                    ui.label(
                        egui::RichText::new(
                            "Scanning UDP port 49872... Start Hosting on your PC to appear here automatically.",
                        )
                        .color(p.text_secondary),
                    );
                } else {
                    for h in &lan_hosts {
                        theme::elevated_row_frame(p).show(ui, |ui| {
                            ui.horizontal_wrapped(|ui| {
                                let is_paired = snap
                                    .trusted_hosts
                                    .iter()
                                    .any(|th| th.endpoint_id == h.ticket.endpoint_id);
                                let is_saved = snap
                                    .saved_hosts
                                    .iter()
                                    .any(|sh| sh.endpoint_id == h.ticket.endpoint_id);
                                let paired_tag = if is_paired { " [Paired]" } else { "" };
                                ui.strong(format!(
                                    "{} ({}){paired_tag}",
                                    h.ticket.host_name,
                                    h.source_ip.ip()
                                ));
                                let conn_btn = theme::filled_button(
                                    "Connect",
                                    p.success_fill,
                                    p.success_on_fill,
                                );
                                if ui.add_enabled(!snap.streaming_client, conn_btn).clicked() {
                                    self.connect_with_ticket(h.ticket.clone(), None, false, None, ctx);
                                }
                                if !is_saved && ui.button("Save Host").clicked() {
                                    if let Ok(mut store) =
                                        SavedHostStore::load(crate::identity::saved_hosts_path())
                                    {
                                        let _ =
                                            store.upsert_from_ticket(h.ticket.clone(), is_paired);
                                        if let Ok(mut g) = self.shared.lock() {
                                            g.saved_hosts = store.hosts().to_vec();
                                        }
                                    }
                                }
                                if !is_paired && ui.button("Pair (PIN)").clicked() {
                                    if let Ok(mut g) = self.shared.lock() {
                                        g.auth_prompt = Some(crate::state::AuthPromptState {
                                            ticket: h.ticket.clone(),
                                            host_name: h.ticket.host_name.clone(),
                                            pairing_open: true,
                                            message: format!(
                                                "Click 'Pair New Device (PIN / QR)' on {} and enter the 6-digit PIN below.",
                                                h.ticket.host_name
                                            ),
                                            prefilled_pin: String::new(),
                                        });
                                    }
                                }
                                if let Ok(code) = h.ticket.encode() {
                                    if ui.button("Copy Code").clicked() {
                                        self.copy_text(&code, "host code");
                                    }
                                }
                            });
                        });
                        ui.add_space(4.0);
                    }
                }
            },
        );

        theme::section_card(
            ui,
            p,
            "Connect or Pair by Code",
            Some("Paste a reach1:... connection code or reachpair1:... pairing ticket"),
            |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.manual_code)
                            .hint_text("Paste reach1:... or reachpair1:... code here")
                            .desired_width(420.0),
                    );
                    if ui.button("Paste").clicked() {
                        if let Ok(mut cb) = arboard::Clipboard::new() {
                            if let Ok(txt) = cb.get_text() {
                                self.manual_code = txt.trim().to_string();
                            }
                        }
                    }
                    let is_pair_code = self.manual_code.trim().starts_with("reachpair1:");
                    let can_act = !self.manual_code.trim().is_empty()
                        && (is_pair_code || !snap.streaming_client);
                    let action_label = if is_pair_code {
                        "Review Pairing"
                    } else {
                        "Connect"
                    };
                    if ui
                        .add_enabled(
                            can_act,
                            theme::filled_button(action_label, p.accent_fill, p.accent_on_fill),
                        )
                        .clicked()
                    {
                        let trimmed = self.manual_code.trim().to_string();
                        if is_pair_code {
                            match PairingTicket::decode(&trimmed) {
                                Ok(pt) => {
                                    let hname = pt.ticket.host_name.clone();
                                    let hid = short_id(&pt.ticket.endpoint_id);
                                    if let Ok(mut g) = self.shared.lock() {
                                        g.auth_prompt = Some(crate::state::AuthPromptState {
                                            ticket: pt.ticket,
                                            host_name: hname.clone(),
                                            pairing_open: true,
                                            message: format!("Confirm pairing with {hname} ({hid})?"),
                                            prefilled_pin: pt.pin,
                                        });
                                    }
                                }
                                Err(e) => {
                                    self.clipboard_note = Some(format!("Invalid pairing code: {e:#}"))
                                }
                            }
                        } else {
                            match ConnectionTicket::decode(&trimmed) {
                                Ok(ticket) => self.connect_with_ticket(ticket, None, false, None, ctx),
                                Err(e) => {
                                    self.clipboard_note = Some(format!("Invalid code: {e:#}"))
                                }
                            }
                        }
                    }
                });
            },
        );

        self.ui_relay_config_box(ui, &snap, p);

        #[cfg(any(target_os = "linux", windows))]
        {
            ui.label(
                egui::RichText::new(
                    "In-stream shortcuts: Ctrl+Alt+S stats · Ctrl+Alt+P Low-Lat/Smooth · Ctrl+Alt+M mouse mode · Ctrl+Alt+K Win/Forward-All · Ctrl+Alt+Z unlock mouse · Ctrl+Alt+A mute · Ctrl+Alt+R resize · Ctrl+Alt+V mic",
                )
                .size(11.5)
                .color(p.text_muted),
            );
        }
    }

    fn ui_settings(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        snap: &crate::state::SharedState,
        p: Palette,
    ) {
        theme::section_card(
            ui,
            p,
            "Appearance & Accessibility",
            Some("Saved automatically across restarts"),
            |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label("Theme:");
                    for mode in ThemeMode::all() {
                        if theme::tab_button(ui, p, self.theme_mode == mode, mode.short_label())
                            .clicked()
                        {
                            self.theme_mode = mode;
                            self.theme_dirty = true;
                            self.save_ui_prefs();
                        }
                    }
                });
                ui.add_space(8.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label("UI Scale:");
                    if ui.small_button("A-").clicked() {
                        self.ui_scale = (self.ui_scale - 0.10).clamp(0.85, 1.50);
                        self.theme_dirty = true;
                        self.save_ui_prefs();
                    }
                    if ui
                        .add(
                            egui::Slider::new(&mut self.ui_scale, 0.85..=1.50)
                                .step_by(0.05)
                                .custom_formatter(|v, _| format!("{:.0}%", v * 100.0)),
                        )
                        .changed()
                    {
                        self.theme_dirty = true;
                        self.save_ui_prefs();
                    }
                    if ui.small_button("A+").clicked() {
                        self.ui_scale = (self.ui_scale + 0.10).clamp(0.85, 1.50);
                        self.theme_dirty = true;
                        self.save_ui_prefs();
                    }
                    if ui.button("Reset 100%").clicked() {
                        self.ui_scale = 1.0;
                        self.theme_dirty = true;
                        self.save_ui_prefs();
                    }
                });
            },
        );

        theme::section_card(
            ui,
            p,
            "System Tray & Startup",
            Some("Keep Reach ready in the background across restarts and logins"),
            |ui| {
                let tray_available = self.tray.is_some();
                if ui
                    .checkbox(
                        &mut self.minimize_to_tray,
                        "Minimize to system tray when closing window",
                    )
                    .changed()
                {
                    self.save_ui_prefs();
                }
                if ui
                    .checkbox(
                        &mut self.start_on_login,
                        "Start minimized to tray & auto-host on login",
                    )
                    .changed()
                {
                    let target = self.start_on_login;
                    match crate::autostart::set_enabled(target) {
                        Ok(()) => {
                            self.save_ui_prefs();
                            self.clipboard_note = Some(if target {
                                "Enabled login autostart (minimized + auto-host).".into()
                            } else {
                                "Disabled login autostart.".into()
                            });
                        }
                        Err(e) => {
                            self.start_on_login = !target;
                            self.clipboard_note =
                                Some(format!("Could not update login autostart: {e:#}"));
                        }
                    }
                }
                if ui
                    .checkbox(
                        &mut self.auto_host_on_launch,
                        "Automatically start hosting whenever Reach opens",
                    )
                    .changed()
                {
                    self.save_ui_prefs();
                }
                ui.add_space(4.0);
                if tray_available {
                    ui.colored_label(p.success_fg, "● System Tray: Active");
                } else {
                    ui.colored_label(
                        p.warning_fg,
                        "● System Tray: Unavailable on this desktop (closing window will quit)",
                    );
                }
                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .add_enabled(tray_available, egui::Button::new("Hide to Tray"))
                        .clicked()
                    {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
                    }
                    if ui
                        .add(theme::filled_button(
                            "Quit Reach",
                            p.danger_fill,
                            p.danger_on_fill,
                        ))
                        .clicked()
                    {
                        self.request_quit(ctx);
                    }
                });
            },
        );

        theme::section_card(
            ui,
            p,
            "Stream Window & In-Stream Controls",
            Some("The stream window opens borderless with zero permanent chrome"),
            |ui| {
                if ui
                    .checkbox(
                        &mut self.default_show_hud,
                        "Show Performance Stats HUD at stream launch (Ctrl+Alt+S toggles anytime)",
                    )
                    .changed()
                {
                    self.save_ui_prefs();
                }
                if ui
                    .checkbox(
                        &mut self.show_viewer_corner_pill,
                        "Show subtle corner menu pill in stream window (OFF by default — press Ctrl+Alt+H anytime)",
                    )
                    .changed()
                {
                    self.save_ui_prefs();
                }
                if ui
                    .checkbox(
                        &mut self.crisp_text_sharpening,
                        "Crisp Text sharpening (subtle GPU CAS filter — toggle anytime in Ctrl+Alt+H)",
                    )
                    .changed()
                {
                    self.save_ui_prefs();
                }
                if ui
                    .checkbox(
                        &mut self.auto_prompt_link_handoff,
                        "Prompt to open copied http(s):// links in your local browser",
                    )
                    .changed()
                {
                    self.save_ui_prefs();
                }
                ui.add_space(4.0);
                if ui
                    .checkbox(
                        &mut self.mic_push_to_talk,
                        "Push-to-Talk microphone mode (hold hotkey to talk; default OFF uses Ctrl+Alt+V toggle)",
                    )
                    .changed()
                {
                    self.save_ui_prefs();
                }
                ui.horizontal(|ui| {
                    ui.label("Push-to-Talk Hotkey:");
                    let prev_key = self.ptt_hotkey;
                    egui::ComboBox::from_id_salt("ptt_hotkey_preset")
                        .selected_text(self.ptt_hotkey.label())
                        .show_ui(ui, |ui| {
                            for preset in crate::prefs::PttHotkeyPreset::ALL {
                                ui.selectable_value(&mut self.ptt_hotkey, preset, preset.label());
                            }
                        });
                    if self.ptt_hotkey != prev_key {
                        self.save_ui_prefs();
                    }
                });
                ui.add_space(6.0);
                theme::elevated_row_frame(p).show(ui, |ui| {
                    ui.label(
                        egui::RichText::new("In-Stream Overlay & Shortcuts (window stays 100% clean during normal use)")
                            .strong()
                            .color(p.text_primary),
                    );
                    ui.add_space(4.0);
                    ui.label(
                        egui::RichText::new(
                            "Ctrl+Alt+H  Clickable In-Session Overlay     ·   Ctrl+Alt+F  Send File to Host\n\
                             Ctrl+Alt+S  Toggle Stats HUD                 ·   Ctrl+Alt+A / V  Mute Audio / Mic\n\
                             Ctrl+Alt+M / Z  Mouse Mode / Unlock          ·   Ctrl+Alt+P / R  Latency / Resize\n\
                             Ctrl+Alt+N / 1..9  Switch Monitor",
                        )
                        .monospace()
                        .size(12.0)
                        .color(p.text_secondary),
                    );
                });
            },
        );

        if let Some(mgr) = &snap.file_mgr {
            let inbox = mgr.inbox_dir();
            theme::section_card(
                ui,
                p,
                "File Sharing Inbox",
                Some("Received files from any connected PC, Linux desktop, or Android tablet land here"),
                |ui| {
                    ui.monospace(inbox.display().to_string());
                    ui.add_space(6.0);
                    ui.horizontal_wrapped(|ui| {
                        if ui
                            .add(theme::filled_button(
                                "Open Inbox Folder",
                                p.accent_fill,
                                p.accent_on_fill,
                            ))
                            .clicked()
                        {
                            reach_files::open_folder(&inbox);
                        }
                        if ui.button("Change Folder...").clicked() {
                            if let Some(picked) = rfd::FileDialog::new()
                                .set_title("Choose Reach Inbox Folder")
                                .set_directory(&inbox)
                                .pick_folder()
                            {
                                self.apply_inbox_dir(Some(picked));
                            }
                        }
                        if snap.ui_prefs.custom_inbox_dir.is_some()
                            && ui.button("Reset Default (Downloads/Reach Inbox)").clicked()
                        {
                            self.apply_inbox_dir(None);
                        }
                    });
                },
            );
        }

        theme::section_card(
            ui,
            p,
            "Logs & Updates",
            Some("Check for new releases or export diagnostic logs when troubleshooting"),
            |ui| {
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .add_enabled(!snap.update_checking, egui::Button::new("Check for Updates"))
                        .clicked()
                    {
                        self.update_banner_dismissed = false;
                        crate::update::spawn_update_check(self.shared.clone(), ctx.clone());
                    }
                    if let Some(info) = &snap.update_info {
                        if info.update_available
                            && matches!(
                                snap.update_install,
                                crate::state::UpdateInstallState::Idle
                                    | crate::state::UpdateInstallState::Failed(_)
                            )
                        {
                            if ui
                                .add(theme::filled_button(
                                    &format!("Install v{} & Restart", info.latest_version),
                                    p.success_fill,
                                    p.success_on_fill,
                                ))
                                .clicked()
                            {
                                self.update_banner_dismissed = false;
                                crate::update::spawn_self_update(
                                    info.clone(),
                                    self.shared.clone(),
                                    ctx.clone(),
                                );
                            }
                        }
                    }
                    if ui.button("Export Logs to Downloads").clicked() {
                        self.export_logs();
                    }
                    if ui.button("Copy Full Log Report").clicked() {
                        self.copy_logs();
                    }
                    ui.checkbox(&mut self.show_logs, "Show Live Logs Drawer");
                });
                if !snap.update_status.is_empty() {
                    ui.add_space(4.0);
                    ui.label(
                        egui::RichText::new(&snap.update_status)
                            .size(12.0)
                            .color(p.text_secondary),
                    );
                }
            },
        );

        ui.add_space(4.0);
        egui::CollapsingHeader::new(
            egui::RichText::new("Advanced Diagnostics & Drivers (Developer Tools)")
                .strong()
                .color(p.text_secondary),
        )
        .default_open(false)
        .show(ui, |ui| {
            self.ui_advanced_diagnostics(ui, ctx, snap, p);
        });
    }

    fn ui_advanced_diagnostics(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        snap: &crate::state::SharedState,
        p: Palette,
    ) {
        #[cfg(windows)]
        {
            ui.heading("Windows Virtual Display & System Diagnostics");
            ui.label(
                egui::RichText::new(
                    "Run any verification check below, then click 'Export Logs' in the top bar.",
                )
                .color(p.text_secondary),
            );
            ui.add_space(8.0);

            let busy = snap.busy_task.is_some();

            theme::section_card(
                ui,
                p,
                "System Capabilities Overview",
                None,
                |ui| {
                    ui.label(format!(
                        "ReachVDD Driver: {} | Virtual Monitor Active: {} | Pipe: {} | Admin: {}",
                        if snap.vdd_installed { "Installed" } else { "Not Installed" },
                        if snap.monitors.iter().any(|m| m.is_virtual) {
                            "Yes"
                        } else {
                            "No (Detached)"
                        },
                        if snap.vdd_pipe_ok { "Ready" } else { "Not Responding" },
                        if snap.is_elevated { "Yes" } else { "No (normal user)" }
                    ));
                    ui.label(if snap.win_encoder_status.is_empty() {
                        "Hardware Encoder: Checking..."
                    } else {
                        snap.win_encoder_status.as_str()
                    });
                    ui.label(if snap.d3d11_presenter_status.is_empty() {
                        "D3D11 Flip-Model & D3D11VA: Checking..."
                    } else {
                        snap.d3d11_presenter_status.as_str()
                    });
                    ui.label(format!(
                        "Virtual Gamepad Driver (ViGEmBus): {}",
                        if snap.vigem_available {
                            "Installed & Ready"
                        } else {
                            "Not Installed (needed on Host for controller forwarding)"
                        }
                    ));
                    ui.label(format!(
                        "Silent Speaker Sink: {}",
                        if snap.silent_audio_status.is_empty() {
                            "Checking..."
                        } else {
                            snap.silent_audio_status.as_str()
                        }
                    ));
                    ui.label(if snap.virtual_mic_status.is_empty() {
                        "Virtual Mic Sink: Checking..."
                    } else {
                        snap.virtual_mic_status.as_str()
                    });
                },
            );

            theme::section_card(
                ui,
                p,
                "Display & Virtual Driver Checks",
                None,
                |ui| {
                    ui.horizontal_wrapped(|ui| {
                        if ui
                            .button("1. Install / Update Virtual Display Driver (Admin UAC)")
                            .clicked()
                        {
                            match crate::win::vdd::launch_driver_install_uac() {
                                Ok(path) => {
                                    self.clipboard_note = Some(format!(
                                        "Opened admin installer ({}). Approve UAC, wait for completion, then click Refresh Displays.",
                                        path.display()
                                    ));
                                }
                                Err(e) => {
                                    self.clipboard_note =
                                        Some(format!("Driver launch error: {e:#}"))
                                }
                            }
                        }
                        if ui
                            .add_enabled(
                                !busy,
                                egui::Button::new("1b. Enable Virtual Display (Extend Desktop)"),
                            )
                            .clicked()
                        {
                            crate::win::diag::spawn_enable_virtual_display(
                                self.shared.clone(),
                                ctx.clone(),
                            );
                        }
                        if ui
                            .add_enabled(
                                !busy,
                                egui::Button::new("2. Test Virtual Display Resize Sweep"),
                            )
                            .clicked()
                        {
                            crate::win::diag::spawn_resize_sweep(self.shared.clone(), ctx.clone());
                        }
                        if ui
                            .add_enabled(
                                !busy,
                                egui::Button::new("3. Test Solo Virtual Display (8s Auto-Restore)"),
                            )
                            .clicked()
                        {
                            crate::win::diag::spawn_solo_test(self.shared.clone(), ctx.clone());
                        }
                    });
                },
            );

            theme::section_card(
                ui,
                p,
                "Video, Audio & Input Benchmarks",
                None,
                |ui| {
                    ui.horizontal_wrapped(|ui| {
                        if ui
                            .add_enabled(
                                !busy,
                                egui::Button::new("4. Run 20s Game-Load Capture & Encode Benchmark"),
                            )
                            .clicked()
                        {
                            let s = self.shared.lock().unwrap().host_settings.clone();
                            let codec = s.codec.forced().unwrap_or(reach_proto::control::Codec::Hevc);
                            crate::win::diag::spawn_capture_benchmark(
                                self.shared.clone(),
                                ctx.clone(),
                                s.capture_backend,
                                s.target_device,
                                codec,
                            );
                        }
                        if ui
                            .add_enabled(
                                !busy,
                                egui::Button::new("5. Test Windows Audio & Opus 5ms (3s)"),
                            )
                            .clicked()
                        {
                            crate::win::diag::spawn_audio_test(self.shared.clone(), ctx.clone());
                        }
                        if ui.button("6. Open Local Loopback Stream Viewer").clicked() {
                            self.start_local_loopback_test(&ctx);
                        }
                        if ui
                            .add_enabled(
                                !busy,
                                egui::Button::new("15. Test Virtual Gamepad & Rumble Pipeline (4s)"),
                            )
                            .clicked()
                        {
                            crate::win::diag::spawn_gamepad_pipeline_test(
                                self.shared.clone(),
                                ctx.clone(),
                            );
                        }
                        if ui
                            .add_enabled(
                                !busy,
                                egui::Button::new(
                                    "16. Test Client Mic -> Host Virtual Mic Pipeline (4s)",
                                ),
                            )
                            .clicked()
                        {
                            crate::win::diag::spawn_mic_pipeline_test(
                                self.shared.clone(),
                                ctx.clone(),
                            );
                        }
                        if ui
                            .add_enabled(
                                !busy,
                                egui::Button::new(
                                    "17. Test D3D11 Flip-Model Presenter & Hardware Decode (4s)",
                                ),
                            )
                            .clicked()
                        {
                            crate::win::diag::spawn_d3d11_presenter_test(
                                self.shared.clone(),
                                ctx.clone(),
                            );
                        }
                        if ui
                            .add_enabled(
                                !busy,
                                egui::Button::new(
                                    "18. Test Windows Native Input, Cursor, Raw Mouse & OLE DnD (4s)",
                                ),
                            )
                            .clicked()
                        {
                            crate::win::diag::spawn_win_client_input_dnd_test(
                                self.shared.clone(),
                                ctx.clone(),
                            );
                        }
                    });
                },
            );

            theme::section_card(
                ui,
                p,
                "Networking, Pairing, Files & Clipboard Checks",
                None,
                |ui| {
                    ui.horizontal_wrapped(|ui| {
                        if ui
                            .add_enabled(
                                !busy,
                                egui::Button::new("7. Test ABR & FEC Under 2% Loss (6s)"),
                            )
                            .clicked()
                        {
                            crate::win::diag::spawn_abr_fec_test(self.shared.clone(), ctx.clone());
                        }
                        if ui
                            .add_enabled(
                                !busy,
                                egui::Button::new("8. Test PIN Pairing, Trusted Reconnect & Revoke (5s)"),
                            )
                            .clicked()
                        {
                            crate::win::diag::spawn_pairing_test(self.shared.clone(), ctx.clone());
                        }
                        if ui
                            .add_enabled(
                                !busy,
                                egui::Button::new("9. Test Session Takeover & Status Probe (5s)"),
                            )
                            .clicked()
                        {
                            crate::win::diag::spawn_takeover_test(self.shared.clone(), ctx.clone());
                        }
                        if ui
                            .add_enabled(
                                !busy,
                                egui::Button::new("10. Test Internet Relay & Direct Path Upgrade (8s)"),
                            )
                            .clicked()
                        {
                            crate::win::diag::spawn_relay_nat_test(self.shared.clone(), ctx.clone());
                        }
                        if ui
                            .add_enabled(
                                !busy,
                                egui::Button::new(
                                    "11. Test File Transfer, Resume & Non-Starvation (6s)",
                                ),
                            )
                            .clicked()
                        {
                            crate::win::diag::spawn_file_transfer_test(
                                self.shared.clone(),
                                ctx.clone(),
                            );
                        }
                        if ui
                            .add_enabled(
                                !busy,
                                egui::Button::new(
                                    "12. Test Bidirectional Clipboard Sync (Text + PNG Image)",
                                ),
                            )
                            .clicked()
                        {
                            crate::win::diag::spawn_clipboard_sync_test(
                                self.shared.clone(),
                                ctx.clone(),
                            );
                        }
                        if ui
                            .add_enabled(
                                !busy,
                                egui::Button::new(
                                    "13. Test Drop-to-Window (CF_HDROP) & Lazy Clipboard File Pull",
                                ),
                            )
                            .clicked()
                        {
                            crate::win::diag::spawn_lazy_clip_drop_test(
                                self.shared.clone(),
                                ctx.clone(),
                            );
                        }
                        if ui
                            .add_enabled(
                                !busy,
                                egui::Button::new(
                                    "14. Test Drag-Out Catcher & Remote OLE Drop Engine",
                                ),
                            )
                            .clicked()
                        {
                            crate::win::diag::spawn_ole_dnd_test(self.shared.clone(), ctx.clone());
                        }
                    });
                },
            );

            theme::section_card(
                ui,
                p,
                "Windows Background Service",
                Some("Boot auto-start, login screen, lock screen, and UAC prompt support"),
                |ui| {
                    ui.label(format!("ReachHost Service Status: {}", snap.service_status));
                    ui.horizontal_wrapped(|ui| {
                        if ui
                            .button("Install / Update Background Service (Admin UAC)")
                            .clicked()
                        {
                            match crate::win::service::launch_install_uac() {
                                Ok(()) => {
                                    self.clipboard_note = Some(
                                        "Opened Admin service installer. Approve UAC, wait for completion, then click Refresh Status."
                                            .into(),
                                    );
                                }
                                Err(e) => {
                                    self.clipboard_note =
                                        Some(format!("Service install launch failed: {e:#}"))
                                }
                            }
                        }
                        if ui
                            .button("Stop & Uninstall Background Service (Admin UAC)")
                            .clicked()
                        {
                            match crate::win::service::launch_uninstall_uac() {
                                Ok(()) => {
                                    self.clipboard_note = Some(
                                        "Opened Admin service uninstaller. Approve UAC, wait for completion, then click Refresh Status."
                                            .into(),
                                    );
                                }
                                Err(e) => {
                                    self.clipboard_note =
                                        Some(format!("Service uninstall launch failed: {e:#}"))
                                }
                            }
                        }
                        if ui.button("Refresh Status").clicked() {
                            crate::win::diag::refresh_system_sections(&self.shared);
                        }
                    });
                },
            );

            if !snap.last_diag_summary.is_empty() {
                theme::section_card(ui, p, "Latest Diagnostic Result", None, |ui| {
                    ui.monospace(&snap.last_diag_summary);
                });
            }
        }

        #[cfg(target_os = "linux")]
        {
            ui.heading("Hyprland, Vulkan & NVDEC Diagnostics");
            let busy = snap.busy_task.is_some();
            theme::section_card(
                ui,
                p,
                "Hardware & Wayland Verification",
                Some("Offline test window shortcuts: G = lock pointer · Esc = unlock · C = cursor · Q = close"),
                |ui| {
                    ui.horizontal_wrapped(|ui| {
                        if ui.button("Re-run System & GPU Check").clicked() {
                            crate::linux::diag::run_all_probes(&self.shared);
                        }
                        if ui
                            .add_enabled(
                                !busy,
                                egui::Button::new(
                                    "Test Hyprland Headless Virtual Display & Resize Sweep (6 modes)",
                                ),
                            )
                            .clicked()
                        {
                            crate::linux::diag::spawn_hyprland_resize_sweep(
                                self.shared.clone(),
                                ctx.clone(),
                            );
                        }
                        if ui
                            .add_enabled(
                                !busy,
                                egui::Button::new("Test Linux Capture & Encode Benchmark (4s)"),
                            )
                            .clicked()
                        {
                            crate::linux::diag::spawn_linux_capture_encode_bench(
                                self.shared.clone(),
                                ctx.clone(),
                            );
                        }
                        let btn = ui.add_enabled(
                            !snap.streaming_client,
                            theme::filled_button(
                                "Open Offline Hyprland Mouse & Tile Test Window",
                                p.accent_fill,
                                p.accent_on_fill,
                            ),
                        );
                        if btn.clicked() {
                            crate::linux::wayland_window::spawn_window(
                                self.shared.clone(),
                                ctx.clone(),
                                crate::linux::wayland_window::WindowMode::OfflineHyprlandTest,
                            );
                        }
                    });
                    ui.add_space(6.0);
                    ui.monospace(&snap.linux_diag_summary);
                },
            );
            if !snap.last_diag_summary.is_empty() {
                theme::section_card(ui, p, "Latest Diagnostic Result", None, |ui| {
                    ui.monospace(&snap.last_diag_summary);
                });
            }
        }
    }

    fn ui_files(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        snap: &crate::state::SharedState,
        p: Palette,
    ) {
        use reach_files::{format_bytes, format_speed, TransferDirection, TransferStatus};

        ui.heading("Quick File Transfers & Clipboard");
        let Some(mgr) = snap.file_mgr.clone() else {
            ui.label("File transfer manager unavailable.");
            return;
        };
        let inbox = mgr.inbox_dir();
        let dragging_over = ctx.input(|i| !i.raw.hovered_files.is_empty());

        let send_tx = snap.client_file_tx.clone().or_else(|| snap.host_file_tx.clone());
        let is_connected = send_tx.is_some();
        if snap.client_file_tx.is_some() {
            theme::status_pill(
                ui,
                p.bg_elevated,
                p.success_fg,
                p.success_fg,
                "● Connected to remote host — ready to send & receive files",
            );
        } else if snap.host_file_tx.is_some() {
            theme::status_pill(
                ui,
                p.bg_elevated,
                p.success_fg,
                p.success_fg,
                "● Client connected — ready to send & receive files",
            );
        } else {
            theme::status_pill(
                ui,
                p.warning_bg,
                p.warning_fg,
                p.warning_fg,
                "○ Not in an active session — connect to a PC to send files",
            );
        }
        ui.add_space(10.0);

        // Visual Dropzone + primary Send button
        theme::dropzone_frame(p, dragging_over).show(ui, |ui| {
            ui.vertical_centered(|ui| {
                let headline = if dragging_over {
                    "Drop to queue file(s) immediately!"
                } else {
                    "Drop files anywhere here to send"
                };
                ui.label(
                    egui::RichText::new(headline)
                        .size(17.0)
                        .strong()
                        .color(if dragging_over { p.accent_fg } else { p.text_primary }),
                );
                ui.label(
                    egui::RichText::new(
                        "Transfers run on a low-priority QUIC stream so video & mouse latency never hitch.",
                    )
                    .size(12.5)
                    .color(p.text_secondary),
                );
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    let send_btn = theme::filled_button(
                        "  Send File(s)...  ",
                        p.accent_fill,
                        p.accent_on_fill,
                    );
                    if ui.add_enabled(is_connected, send_btn).clicked() {
                        if let Some(tx) = send_tx.clone() {
                            let ctx_c = ctx.clone();
                            std::thread::spawn(move || {
                                if let Some(paths) = rfd::FileDialog::new().pick_files() {
                                    for path in paths {
                                        let _ = tx.send(crate::net_cfg::OutboundFileRequest {
                                            path,
                                            purpose: reach_files::FileTransferPurpose::Standard,
                                        });
                                    }
                                    ctx_c.request_repaint();
                                }
                            });
                        }
                    }
                });
            });
        });
        ui.add_space(8.0);

        theme::section_card(
            ui,
            p,
            "How File Sharing Works",
            Some("Three fast ways to move files between Windows, Linux, and Android"),
            |ui| {
                theme::elevated_row_frame(p).show(ui, |ui| {
                    ui.label(
                        egui::RichText::new("1. Drag & Drop onto Stream or Launcher")
                            .strong()
                            .color(p.text_primary),
                    );
                    ui.label(
                        egui::RichText::new(
                            "Drop files onto the stream window or this dropzone. Received files automatically save into the peer's Inbox.",
                        )
                        .size(12.5)
                        .color(p.text_secondary),
                    );
                });
                ui.add_space(4.0);
                theme::elevated_row_frame(p).show(ui, |ui| {
                    ui.label(
                        egui::RichText::new("2. In-Stream Quick Send (Ctrl+Alt+F or Ctrl+Alt+H)")
                            .strong()
                            .color(p.text_primary),
                    );
                    ui.label(
                        egui::RichText::new(
                            "While streaming, press Ctrl+Alt+F to pick files or Ctrl+Alt+H to open the Quick Menu. A toast notifies both ends on completion.",
                        )
                        .size(12.5)
                        .color(p.text_secondary),
                    );
                });
                ui.add_space(4.0);
                theme::elevated_row_frame(p).show(ui, |ui| {
                    ui.label(
                        egui::RichText::new("3. Shared Clipboard (Ctrl+C / Ctrl+V)")
                            .strong()
                            .color(p.text_primary),
                    );
                    ui.label(
                        egui::RichText::new(
                            "Copy text, screenshots, or file handles on one PC and paste directly on the other (files pull on-demand at paste time).",
                        )
                        .size(12.5)
                        .color(p.text_secondary),
                    );
                });
            },
        );

        theme::section_card(
            ui,
            p,
            "Inbox & Controls",
            Some(&format!("Current Inbox: {}", inbox.display())),
            |ui| {
                ui.horizontal_wrapped(|ui| {
                    if ui.button("Open Inbox Folder").clicked() {
                        reach_files::open_folder(&inbox);
                    }
                    if ui.button("Change Folder...").clicked() {
                        if let Some(picked) = rfd::FileDialog::new()
                            .set_title("Choose Reach Inbox Folder")
                            .set_directory(&inbox)
                            .pick_folder()
                        {
                            self.apply_inbox_dir(Some(picked));
                        }
                    }
                    if snap.ui_prefs.custom_inbox_dir.is_some()
                        && ui.button("Reset Default").clicked()
                    {
                        self.apply_inbox_dir(None);
                    }
                    if ui.button("Clear Finished").clicked() {
                        mgr.clear_finished();
                    }

                    let mut allow_inc = mgr.allow_incoming();
                    if ui.checkbox(&mut allow_inc, "Allow Incoming Files").changed() {
                        mgr.set_allow_incoming(allow_inc);
                    }
                });
            },
        );

        theme::section_card(
            ui,
            p,
            "Bidirectional Clipboard Sync",
            Some("Syncs plain text, PNG images, and lazy clipboard file handles"),
            |ui| {
                let clip_mgr = mgr.clipboard();
                let cb_status = clip_mgr.status();
                let mut allow_cb = cb_status.enabled;
                ui.horizontal_wrapped(|ui| {
                    if ui.checkbox(&mut allow_cb, "Allow Bidirectional Sync").changed() {
                        clip_mgr.set_enabled(allow_cb);
                    }
                    ui.label(
                        egui::RichText::new(format!(
                            "Synced: {} | Lazy pulls: {}",
                            cb_status.synced_count, cb_status.lazy_pulls_completed
                        ))
                        .color(p.text_secondary),
                    );
                });
                let dir_txt = match cb_status.last_direction {
                    Some(TransferDirection::Send) => "↑ Sent: ",
                    Some(TransferDirection::Receive) => "↓ Received: ",
                    None => "",
                };
                ui.label(
                    egui::RichText::new(format!("{dir_txt}{}", cb_status.last_summary))
                        .color(p.text_secondary),
                );
                if cb_status.remote_file_count > 0 {
                    let preview: Vec<String> =
                        cb_status.remote_file_names.iter().take(3).cloned().collect();
                    let more = if cb_status.remote_file_count > 3 {
                        format!(" +{} more", cb_status.remote_file_count - 3)
                    } else {
                        String::new()
                    };
                    ui.colored_label(
                        p.accent_fg,
                        format!(
                            "Paste ready ({} file(s), 0 B until paste): {}{more}",
                            cb_status.remote_file_count,
                            preview.join(", ")
                        ),
                    );
                }
            },
        );

        let transfers = mgr.snapshots();
        if transfers.is_empty() {
            theme::section_card(ui, p, "Transfer Queue", None, |ui| {
                ui.label(
                    egui::RichText::new("No file transfers yet in this session.")
                        .color(p.text_secondary),
                );
            });
            return;
        }

        theme::section_card(
            ui,
            p,
            &format!("Transfer Queue ({})", transfers.len()),
            None,
            |ui| {
                for t in transfers {
                    theme::elevated_row_frame(p).show(ui, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            let dir_tag = match t.direction {
                                TransferDirection::Send => "↑ Send",
                                TransferDirection::Receive => "↓ Recv",
                            };
                            let status_col = match t.status {
                                TransferStatus::Completed => p.success_fg,
                                TransferStatus::Failed | TransferStatus::Cancelled => p.danger_fg,
                                _ => p.accent_fg,
                            };
                            ui.strong(format!("{dir_tag}  {}", t.file_name));
                            ui.label(
                                egui::RichText::new(format!("[blake3:{}]", t.blake3_short))
                                    .monospace()
                                    .color(p.text_muted),
                            );
                            ui.colored_label(status_col, t.status.label());

                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if t.status.is_active() {
                                    if ui.button("Cancel").clicked() {
                                        mgr.cancel(t.transfer_id);
                                    }
                                } else if t.status == TransferStatus::Completed {
                                    if let Some(saved) = &t.saved_path {
                                        if ui.button("Show in Folder").clicked() {
                                            reach_log::reveal_file(saved);
                                        }
                                    }
                                }
                            });
                        });

                        let frac = if t.status == TransferStatus::Completed {
                            1.0
                        } else if t.total_bytes == 0 {
                            0.0
                        } else {
                            (t.transferred_bytes as f32 / t.total_bytes as f32).clamp(0.0, 1.0)
                        };
                        ui.add(egui::ProgressBar::new(frac).show_percentage());

                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                egui::RichText::new(format!(
                                    "{} / {}  |  Speed: {}",
                                    format_bytes(t.transferred_bytes),
                                    format_bytes(t.total_bytes),
                                    format_speed(t.speed_bps)
                                ))
                                .size(12.0)
                                .color(p.text_secondary),
                            );
                            if t.resumed_bytes > 0 {
                                ui.colored_label(
                                    p.success_fg,
                                    format!("(Resumed {})", format_bytes(t.resumed_bytes)),
                                );
                            }
                            if let Some(err) = &t.error {
                                ui.colored_label(p.danger_fg, err);
                            }
                        });
                    });
                    ui.add_space(4.0);
                }
            },
        );
    }
}

fn draw_qr_code(ui: &mut egui::Ui, size: usize, modules: &[bool], pixel_size: f32) {
    if size == 0 || modules.len() != size * size {
        return;
    }
    let (rect, _resp) = ui.allocate_exact_size(egui::vec2(pixel_size, pixel_size), egui::Sense::hover());
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 8.0, egui::Color32::WHITE);
    let quiet = 2.0_f32;
    let total = size as f32 + quiet * 2.0;
    let cell = pixel_size / total;
    for y in 0..size {
        for x in 0..size {
            if modules[y * size + x] {
                let min = egui::pos2(
                    rect.min.x + (x as f32 + quiet) * cell,
                    rect.min.y + (y as f32 + quiet) * cell,
                );
                let max = egui::pos2(min.x + cell + 0.35, min.y + cell + 0.35);
                painter.rect_filled(egui::Rect::from_min_max(min, max), 0.0, egui::Color32::BLACK);
            }
        }
    }
}
