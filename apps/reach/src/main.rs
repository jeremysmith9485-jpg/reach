#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod clipboard;
mod hyprland_proto;
mod identity;
#[cfg(target_os = "linux")]
mod linux;
mod net_cfg;
mod pairing;
mod prefs;
mod state;
mod theme;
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
}

fn app_icon() -> egui::IconData {
    let size = 32usize;
    let mut rgba = vec![0u8; size * size * 4];
    for y in 0..size {
        for x in 0..size {
            let idx = (y * size + x) * 4;
            let dx = x as f32 - 15.5;
            let dy = y as f32 - 15.5;
            let r = (dx * dx + dy * dy).sqrt();
            if r <= 14.5 {
                let inner = r < 7.0 && dx > -3.0;
                if inner {
                    rgba[idx..idx + 4].copy_from_slice(&[240, 248, 255, 255]);
                } else {
                    rgba[idx..idx + 4].copy_from_slice(&[45, 115, 215, 255]);
                }
            }
        }
    }
    egui::IconData { rgba, width: size as u32, height: size as u32 }
}

fn main() -> anyhow::Result<()> {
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
            Ok(Box::new(ui::ReachApp::new(shared)))
        }),
    )
    .map_err(|e| anyhow::anyhow!("eframe failed: {e}"))
}
