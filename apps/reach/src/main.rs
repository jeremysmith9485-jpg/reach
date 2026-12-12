#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

#[cfg(target_os = "linux")]
mod linux;
mod state;
mod ui;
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

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Reach")
            .with_inner_size([860.0, 640.0])
            .with_min_inner_size([620.0, 460.0])
            .with_icon(app_icon()),
        ..Default::default()
    };

    eframe::run_native(
        "Reach",
        options,
        Box::new(move |_cc| Ok(Box::new(ui::ReachApp::new(shared)))),
    )
    .map_err(|e| anyhow::anyhow!("eframe failed: {e}"))
}
