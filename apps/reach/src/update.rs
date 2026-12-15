//! Background GitHub Releases update checker for Desktop (Windows & Linux).

use std::time::Duration;

use eframe::egui;
use reach_net::update::{
    parse_github_release_json, PlatformKind, LATEST_RELEASE_API_URL,
};

use crate::state::SharedHandle;

pub fn current_platform() -> PlatformKind {
    #[cfg(windows)]
    {
        PlatformKind::Windows
    }
    #[cfg(not(windows))]
    {
        PlatformKind::Linux
    }
}

pub fn open_url_in_browser(url: &str) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let _ = std::process::Command::new("cmd")
            .args(["/C", "start", "", url])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
    }
    #[cfg(not(windows))]
    {
        let _ = std::process::Command::new("xdg-open").arg(url).spawn();
    }
}

pub fn spawn_update_check(shared: SharedHandle, ctx: egui::Context) {
    {
        let Ok(mut g) = shared.lock() else { return };
        if g.update_checking {
            return;
        }
        g.update_checking = true;
        g.update_status = "Checking for updates...".into();
    }
    ctx.request_repaint();

    std::thread::Builder::new()
        .name("reach-update-check".into())
        .spawn(move || {
            let result = fetch_latest_release();
            if let Ok(mut g) = shared.lock() {
                g.update_checking = false;
                match result {
                    Ok(info) => {
                        g.update_status = if info.update_available {
                            format!("Update available: v{}", info.latest_version)
                        } else {
                            format!("Up to date (v{})", info.current_version)
                        };
                        g.update_info = Some(info);
                    }
                    Err(e) => {
                        tracing::debug!("update check failed: {e:#}");
                        g.update_status = format!("Update check skipped: {e}");
                    }
                }
            }
            ctx.request_repaint();
        })
        .ok();
}

fn fetch_latest_release() -> anyhow::Result<reach_net::update::UpdateInfo> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(async {
        let client = reqwest::Client::builder()
            .user_agent(format!("Reach/{}", env!("CARGO_PKG_VERSION")))
            .timeout(Duration::from_secs(8))
            .build()?;
        let resp = client
            .get(LATEST_RELEASE_API_URL)
            .header("Accept", "application/vnd.github+json")
            .send()
            .await?
            .error_for_status()?;
        let body = resp.text().await?;
        parse_github_release_json(env!("CARGO_PKG_VERSION"), &body)
    })
}
