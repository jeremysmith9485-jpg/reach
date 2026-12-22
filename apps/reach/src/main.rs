#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod autostart;
mod clipboard;
mod hyprland_proto;
mod identity;
#[cfg(target_os = "linux")]
mod linux;
mod net_cfg;
mod pairing;
mod prefs;
mod shortcuts;
mod state;
mod theme;
mod tray;
mod ui;
mod update;
#[cfg(windows)]
mod win;

use clap::Parser;
use eframe::egui;

#[derive(Parser)]
#[command(name = "reach", version, about = "Reach low-latency remote desktop")]
struct Cli {
    /// Run non-destructive system/GPU/display probes, print diagnostic report, and exit.
    #[arg(long)]
    self_check: bool,
    /// Windows SCM service dispatcher entrypoint (do not invoke manually).
    #[arg(long, hide = true)]
    service_run: bool,
    /// Interactive console session agent spawned by ReachHost service (do not invoke manually).
    #[arg(long, hide = true)]
    session_agent: bool,
    /// Elevated action: install/update and start the ReachHost Windows background service.
    #[arg(long, hide = true)]
    service_install: bool,
    /// Elevated action: stop and uninstall the ReachHost Windows background service.
    #[arg(long, hide = true)]
    service_uninstall: bool,
    /// Run D3D11 Flip-Model Presenter & hardware decode diagnostic, print result, and exit.
    #[arg(long, hide = true)]
    diag_d3d11: bool,
    /// Run Windows native client input & OLE DnD diagnostic, print result, and exit.
    #[arg(long, hide = true)]
    diag_win_input: bool,
    /// Start hidden in the system tray (falls back to normal window if tray is unavailable).
    #[arg(long)]
    minimized: bool,
    /// Automatically start hosting on launch (unless background service is already running).
    #[arg(long)]
    auto_host: bool,
    /// Connect directly to a saved host (name, ID/prefix, `default`, or `reach1:` code) in a single viewer window.
    #[arg(long, value_name = "HOST_OR_DEFAULT")]
    connect: Option<String>,
    /// Optional pinned app ID or name to launch on connect (use with `--connect`).
    #[arg(long, value_name = "APP_ID_OR_NAME")]
    app: Option<String>,
    /// Launch `--app` in a dedicated seamless 1:1 resizable app window.
    #[arg(long)]
    seamless: bool,
}

fn app_icon() -> egui::IconData {
    let (width, height, rgba) = tray::app_icon_rgba();
    egui::IconData { rgba, width, height }
}

fn main() -> anyhow::Result<()> {
    #[cfg(windows)]
    unsafe {
        // Must run before any HWND (including eframe) is created so monitor rects and
        // GetSystemMetrics(SM_CXVIRTUALSCREEN) always report true physical pixels.
        let _ = windows::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(
            windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        );
    }

    let cli = Cli::parse();

    #[cfg(windows)]
    {
        if cli.service_run {
            return win::service::run_service_dispatcher();
        }
        if cli.session_agent {
            return win::service::run_session_agent();
        }
        if cli.service_install {
            unsafe {
                let _ = windows::Win32::System::Console::AttachConsole(
                    windows::Win32::System::Console::ATTACH_PARENT_PROCESS,
                );
            }
            return win::service::run_install();
        }
        if cli.service_uninstall {
            unsafe {
                let _ = windows::Win32::System::Console::AttachConsole(
                    windows::Win32::System::Console::ATTACH_PARENT_PROCESS,
                );
            }
            return win::service::run_uninstall();
        }
        if cli.diag_d3d11 {
            unsafe {
                let _ = windows::Win32::System::Console::AttachConsole(
                    windows::Win32::System::Console::ATTACH_PARENT_PROCESS,
                );
            }
            let report = win::diag::run_d3d11_presenter_diag()?;
            println!("{report}");
            return Ok(());
        }
        if cli.diag_win_input {
            unsafe {
                let _ = windows::Win32::System::Console::AttachConsole(
                    windows::Win32::System::Console::ATTACH_PARENT_PROCESS,
                );
            }
            let report = win::diag::run_win_client_input_dnd_diag()?;
            println!("{report}");
            return Ok(());
        }
    }

    let _instance_guard = if !cli.self_check && cli.connect.is_none() {
        let Some(guard) = tray::acquire_single_instance_guard(cli.minimized) else {
            return Ok(());
        };
        Some(guard)
    } else {
        None
    };

    reach_log::init("reach");
    let shared = state::new_shared();

    #[cfg(windows)]
    win::run_self_check(&shared);
    #[cfg(target_os = "linux")]
    linux::run_self_check(&shared);

    if cli.self_check {
        #[cfg(windows)]
        unsafe {
            let _ = windows::Win32::System::Console::AttachConsole(
                windows::Win32::System::Console::ATTACH_PARENT_PROCESS,
            );
        }
        print!("{}", reach_log::build_full_report());
        return Ok(());
    }

    if let Some(raw_target) = cli.connect.as_deref() {
        let trimmed = raw_target.trim();
        let store = reach_net::hosts::SavedHostStore::load(identity::saved_hosts_path()).ok();
        let resolved: Option<(
            reach_net::ticket::ConnectionTicket,
            reach_net::hosts::PerHostSettings,
            Option<reach_net::hosts::SavedHost>,
        )> = if let Ok(ticket) = reach_net::ticket::ConnectionTicket::decode(trimmed) {
            let saved = store.as_ref().and_then(|s| s.get(&ticket.endpoint_id)).cloned();
            let prefs = saved
                .as_ref()
                .map(|h| h.settings.clone())
                .unwrap_or_default();
            Some((ticket, prefs, saved))
        } else {
            store
                .as_ref()
                .and_then(|s| s.resolve_connect_target(trimmed))
                .cloned()
                .map(|h| (h.last_ticket.clone(), h.settings.clone(), Some(h)))
        };

        if let Some((ticket, prefs, saved_host)) = resolved {
            let initial_launch = cli.app.as_deref().map(|q| {
                let (app_id, app_name) = saved_host
                    .as_ref()
                    .and_then(|h| h.resolve_pinned_app(q))
                    .map(|a| (a.id.clone(), a.name.clone()))
                    .unwrap_or_else(|| (q.trim().to_string(), q.trim().to_string()));
                if cli.seamless {
                    state::InitialAppLaunch::SeamlessApp { app_id, app_name }
                } else {
                    state::InitialAppLaunch::DesktopApp { app_id }
                }
            });
            if let Ok(mut st) = reach_net::hosts::SavedHostStore::load(identity::saved_hosts_path()) {
                let _ = st.upsert_from_ticket(ticket.clone(), saved_host.is_some_and(|h| h.paired));
                st.mark_connected(&ticket.endpoint_id);
            }
            #[cfg(target_os = "linux")]
            {
                let _ = linux::wayland_window::run_direct_window(
                    shared.clone(),
                    linux::wayland_window::WindowMode::LiveStream {
                        ticket,
                        prefs,
                        initial_launch_app: initial_launch,
                    },
                );
            }
            #[cfg(windows)]
            {
                let target_dev = shared.lock().unwrap().host_settings.target_device.clone();
                let mut ctrl = win::viewer::WinViewerController::start(
                    ticket,
                    false,
                    prefs,
                    target_dev,
                    initial_launch,
                    shared.clone(),
                    egui::Context::default(),
                );
                ctrl.wait_until_closed();
            }
            let needs_pairing = shared.lock().ok().is_some_and(|g| g.auth_prompt.is_some());
            if !needs_pairing {
                return Ok(());
            }
        } else {
            if let Ok(mut g) = shared.lock() {
                g.client_status_line = format!(
                    "Could not find saved host '{trimmed}'. Open Reach to pair or connect once."
                );
            }
        }
    }

    let start_minimized = cli.minimized;
    let cli_auto_host = cli.auto_host;
    let title = format!("Reach v{}", env!("CARGO_PKG_VERSION"));
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(title.clone())
            .with_inner_size([960.0, 700.0])
            .with_min_inner_size([680.0, 500.0])
            .with_icon(app_icon()),
        ..Default::default()
    };

    let initial_prefs = shared.lock().unwrap().ui_prefs.clone();
    eframe::run_native(
        &title,
        options,
        Box::new(move |cc| {
            theme::apply_theme(
                &cc.egui_ctx,
                initial_prefs.theme_mode_enum(),
                initial_prefs.ui_scale,
            );
            Ok(Box::new(ui::ReachApp::new(
                shared,
                &cc.egui_ctx,
                start_minimized,
                cli_auto_host,
            )))
        }),
    )
    .map_err(|e| anyhow::anyhow!("eframe failed: {e}"))
}
