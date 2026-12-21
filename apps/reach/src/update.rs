//! Background GitHub Releases update checker and verified in-app self-updater.

use std::fmt::Write as _;
use std::io::Write as _;
use std::path::Path;
#[cfg(target_os = "linux")]
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use eframe::egui;
use reach_net::update::{
    find_checksums_asset, parse_github_release_json, parse_sha256sums, ReleaseAsset, UpdateInfo,
    LATEST_RELEASE_API_URL,
};
use sha2::{Digest, Sha256};

use crate::state::{SharedHandle, UpdateInstallState};

pub fn preferred_asset_for_current_runtime(info: &UpdateInfo) -> Option<&ReleaseAsset> {
    #[cfg(windows)]
    {
        let prefer_zip = std::env::current_exe()
            .ok()
            .map(|p| !is_program_files_install(&p))
            .unwrap_or(true);
        reach_net::update::select_windows_asset(info, prefer_zip)
    }
    #[cfg(not(windows))]
    {
        let is_appimage = std::env::var_os("APPIMAGE").is_some();
        reach_net::update::select_linux_asset(info, is_appimage)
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

pub fn spawn_self_update(info: UpdateInfo, shared: SharedHandle, ctx: egui::Context) {
    {
        let Ok(mut g) = shared.lock() else { return };
        match g.update_install {
            UpdateInstallState::Downloading { .. }
            | UpdateInstallState::Verifying { .. }
            | UpdateInstallState::Applying { .. } => return,
            _ => {}
        }
        g.update_install = UpdateInstallState::Downloading {
            downloaded_bytes: 0,
            total_bytes: 0,
            label: format!("Preparing v{} update...", info.latest_version),
        };
    }
    ctx.request_repaint();

    std::thread::Builder::new()
        .name("reach-self-update".into())
        .spawn(move || {
            if let Err(e) = download_verify_and_apply(&info, &shared, &ctx) {
                tracing::error!("self-update failed: {e:#}");
                if let Ok(mut g) = shared.lock() {
                    g.update_install = UpdateInstallState::Failed(format!("{e:#}"));
                }
                ctx.request_repaint();
            }
        })
        .ok();
}

fn fetch_latest_release() -> Result<UpdateInfo> {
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

fn set_install_state(shared: &SharedHandle, ctx: &egui::Context, state: UpdateInstallState) {
    if let Ok(mut g) = shared.lock() {
        g.update_install = state;
    }
    ctx.request_repaint();
}

fn download_verify_and_apply(
    info: &UpdateInfo,
    shared: &SharedHandle,
    ctx: &egui::Context,
) -> Result<()> {
    let asset = preferred_asset_for_current_runtime(info)
        .context("No compatible release asset found for this platform")?
        .clone();
    let sums_asset = find_checksums_asset(info)
        .context("Release is missing SHA256SUMS.txt; use Open in Browser to inspect release")?
        .clone();

    let staging_dir =
        std::env::temp_dir().join(format!("reach-update-{}", sanitize_tag(&info.latest_version)));
    let _ = std::fs::remove_dir_all(&staging_dir);
    std::fs::create_dir_all(&staging_dir)
        .with_context(|| format!("create update staging directory {}", staging_dir.display()))?;

    let staged_asset_path = staging_dir.join(&asset.name);
    let part_path = staging_dir.join(format!("{}.part", asset.name));

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;

    let computed_sha256 = rt.block_on(async {
        let client = reqwest::Client::builder()
            .user_agent(format!("Reach/{}", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(15))
            .build()?;

        set_install_state(
            shared,
            ctx,
            UpdateInstallState::Downloading {
                downloaded_bytes: 0,
                total_bytes: asset.size_bytes,
                label: format!("Fetching checksums for {}...", asset.name),
            },
        );
        let sums_text = client
            .get(&sums_asset.download_url)
            .send()
            .await
            .context("download SHA256SUMS.txt")?
            .error_for_status()
            .context("SHA256SUMS.txt HTTP error")?
            .text()
            .await
            .context("read SHA256SUMS.txt")?;
        let expected_sha256 = parse_sha256sums(&sums_text, &asset.name).with_context(|| {
            format!("Checksum for {} not found in SHA256SUMS.txt", asset.name)
        })?;

        let mut resp = client
            .get(&asset.download_url)
            .send()
            .await
            .with_context(|| format!("download {}", asset.name))?
            .error_for_status()
            .with_context(|| format!("HTTP error downloading {}", asset.name))?;
        let total_bytes = resp.content_length().unwrap_or(asset.size_bytes);
        let mut out = std::fs::File::create(&part_path)
            .with_context(|| format!("create {}", part_path.display()))?;
        let mut hasher = Sha256::new();
        let mut downloaded_bytes: u64 = 0;
        let mut last_ui_tick = Instant::now() - Duration::from_secs(1);

        while let Some(chunk) = resp.chunk().await.context("read update stream")? {
            out.write_all(&chunk).context("write update chunk")?;
            hasher.update(&chunk);
            downloaded_bytes += chunk.len() as u64;
            if last_ui_tick.elapsed() >= Duration::from_millis(100) {
                last_ui_tick = Instant::now();
                set_install_state(
                    shared,
                    ctx,
                    UpdateInstallState::Downloading {
                        downloaded_bytes,
                        total_bytes,
                        label: format!("Downloading {}...", asset.name),
                    },
                );
            }
        }
        out.sync_all().ok();
        drop(out);

        set_install_state(
            shared,
            ctx,
            UpdateInstallState::Verifying {
                label: format!("Verifying SHA-256 of {}...", asset.name),
            },
        );
        let actual_sha256 = bytes_to_hex(hasher.finalize().as_slice());
        if actual_sha256 != expected_sha256 {
            let _ = std::fs::remove_file(&part_path);
            bail!(
                "SHA-256 mismatch for {}: expected {}, got {}",
                asset.name,
                expected_sha256,
                actual_sha256
            );
        }

        std::fs::rename(&part_path, &staged_asset_path)
            .with_context(|| format!("finalize {}", staged_asset_path.display()))?;

        Ok::<String, anyhow::Error>(actual_sha256)
    })?;

    tracing::info!(
        "verified update {} (sha256={}) -> applying",
        asset.name,
        computed_sha256
    );
    set_install_state(
        shared,
        ctx,
        UpdateInstallState::Applying {
            label: format!("Applying v{} and restarting...", info.latest_version),
        },
    );

    apply_and_restart(&staging_dir, &staged_asset_path, &asset.name)
}

#[cfg(windows)]
fn is_program_files_install(exe_path: &Path) -> bool {
    let exe_lower = exe_path.to_string_lossy().to_ascii_lowercase();
    for env_key in ["ProgramFiles", "ProgramFiles(x86)"] {
        if let Ok(pf) = std::env::var(env_key) {
            let pf_lower = pf.trim_end_matches('\\').to_ascii_lowercase();
            if !pf_lower.is_empty() && exe_lower.starts_with(&pf_lower) {
                return true;
            }
        }
    }
    exe_lower.contains("\\program files\\") || exe_lower.contains("\\program files (x86)\\")
}

#[cfg(windows)]
fn terminate_other_same_session_reach_processes() {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
    use windows::Win32::System::Threading::{OpenProcess, TerminateProcess, PROCESS_TERMINATE};

    let my_pid = std::process::id();
    let mut my_session = 0u32;
    let have_my_session = unsafe { ProcessIdToSessionId(my_pid, &mut my_session).is_ok() };
    if !have_my_session {
        return;
    }

    let Ok(snap) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }) else {
        return;
    };
    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    if unsafe { Process32FirstW(snap, &mut entry).is_ok() } {
        loop {
            let pid = entry.th32ProcessID;
            if pid != my_pid {
                let len = entry
                    .szExeFile
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(entry.szExeFile.len());
                let name = String::from_utf16_lossy(&entry.szExeFile[..len]);
                if name.eq_ignore_ascii_case("Reach.exe") {
                    let mut other_session = u32::MAX;
                    if unsafe { ProcessIdToSessionId(pid, &mut other_session).is_ok() }
                        && other_session == my_session
                    {
                        if let Ok(hproc) = unsafe { OpenProcess(PROCESS_TERMINATE, false, pid) } {
                            let _ = unsafe { TerminateProcess(hproc, 0) };
                            let _ = unsafe { CloseHandle(hproc) };
                            tracing::info!("terminated stale Reach.exe pid={pid} before update");
                        }
                    }
                }
            }
            if unsafe { Process32NextW(snap, &mut entry).is_err() } {
                break;
            }
        }
    }
    let _ = unsafe { CloseHandle(snap) };
}

#[cfg(windows)]
fn apply_and_restart(staging_dir: &Path, staged_asset: &Path, asset_name: &str) -> Result<()> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    // Close any stale same-session Reach.exe processes so updates never leave zombie listeners
    // holding UDP discovery port 49872 (never touches ReachHost service running in Session 0).
    terminate_other_same_session_reach_processes();

    if asset_name.to_ascii_lowercase().ends_with(".msi") {
        std::process::Command::new("msiexec.exe")
            .args(["/i"])
            .arg(staged_asset)
            .arg("/passive")
            .spawn()
            .context("launch msiexec installer")?;
        std::process::exit(0);
    }

    let current_exe = std::env::current_exe().context("resolve current exe path")?;
    let extract_dir = staging_dir.join("extracted");
    let script_path = staging_dir.join("apply_update.ps1");
    let pid = std::process::id();

    let esc = |p: &Path| p.to_string_lossy().replace('\'', "''");
    let script = format!(
        r#"$ErrorActionPreference = 'Stop'
Wait-Process -Id {pid} -Timeout 25 -ErrorAction SilentlyContinue
Expand-Archive -Path '{zip}' -DestinationPath '{extract}' -Force
$newExe = Get-ChildItem -Path '{extract}' -Filter 'Reach.exe' -Recurse -File | Select-Object -First 1
if (-not $newExe) {{
    $newExe = Get-ChildItem -Path '{extract}' -Filter '*.exe' -Recurse -File | Select-Object -First 1
}}
if (-not $newExe) {{ exit 1 }}
$copied = $false
for ($i = 0; $i -lt 20; $i++) {{
    try {{
        Copy-Item -Path $newExe.FullName -Destination '{target}' -Force
        $copied = $true
        break
    }} catch {{
        Start-Sleep -Milliseconds 300
    }}
}}
if (-not $copied) {{ exit 1 }}
Start-Process -FilePath '{target}'
Remove-Item -Path '{staging}' -Recurse -Force -ErrorAction SilentlyContinue
"#,
        pid = pid,
        zip = esc(staged_asset),
        extract = esc(&extract_dir),
        target = esc(&current_exe),
        staging = esc(staging_dir),
    );
    std::fs::write(&script_path, script)
        .with_context(|| format!("write updater script {}", script_path.display()))?;

    std::process::Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-WindowStyle",
            "Hidden",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
        ])
        .arg(&script_path)
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .context("spawn PowerShell self-updater")?;

    std::process::exit(0);
}

#[cfg(target_os = "linux")]
fn apply_and_restart(staging_dir: &Path, staged_asset: &Path, asset_name: &str) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    if let Some(appimage_os) = std::env::var_os("APPIMAGE") {
        let appimage_path = PathBuf::from(&appimage_os);
        if asset_name.ends_with(".AppImage") {
            let parent = appimage_path
                .parent()
                .context("AppImage path has no parent directory")?;
            let sibling_tmp = parent.join(format!(".Reach-update-{}.tmp", std::process::id()));
            copy_and_atomic_replace(staged_asset, &sibling_tmp, &appimage_path).with_context(
                || {
                    format!(
                        "replace AppImage {} (ensure directory {} is writable)",
                        appimage_path.display(),
                        parent.display()
                    )
                },
            )?;
            let _ = std::fs::remove_dir_all(staging_dir);
            let mut cmd = std::process::Command::new(&appimage_path);
            for k in ["APPIMAGE", "APPDIR", "OWD", "ARGV0"] {
                cmd.env_remove(k);
            }
            cmd.spawn().context("relaunch updated AppImage")?;
            std::process::exit(0);
        }
    }

    let current_exe = std::env::current_exe().context("resolve current executable path")?;
    let exe_parent = current_exe
        .parent()
        .context("executable path has no parent directory")?;

    // Fail before unpacking if installed in a root-owned location (e.g. /usr/bin via pacman).
    let probe_path = exe_parent.join(format!(".reach-write-probe-{}", std::process::id()));
    std::fs::File::create(&probe_path).with_context(|| {
        format!(
            "Installed in read-only directory ({}); update via your package manager or download manually",
            exe_parent.display()
        )
    })?;
    let _ = std::fs::remove_file(&probe_path);

    let new_binary = if asset_name.to_ascii_lowercase().ends_with(".tar.gz") {
        let extract_dir = staging_dir.join("extracted");
        std::fs::create_dir_all(&extract_dir)?;
        let status = std::process::Command::new("tar")
            .arg("-xzf")
            .arg(staged_asset)
            .arg("-C")
            .arg(&extract_dir)
            .status()
            .context("extract update tarball with tar")?;
        if !status.success() {
            bail!("tar exited with status {status}");
        }
        let direct = extract_dir.join("reach");
        if direct.is_file() {
            direct
        } else {
            find_file_named(&extract_dir, "reach")
                .context("extracted archive did not contain 'reach' binary")?
        }
    } else {
        staged_asset.to_path_buf()
    };

    let sibling_tmp = exe_parent.join(format!(".reach-update-{}.tmp", std::process::id()));
    copy_and_atomic_replace(&new_binary, &sibling_tmp, &current_exe)?;
    let _ = std::fs::set_permissions(&current_exe, std::fs::Permissions::from_mode(0o755));
    let _ = std::fs::remove_dir_all(staging_dir);

    std::process::Command::new(&current_exe)
        .spawn()
        .context("relaunch updated Reach binary")?;
    std::process::exit(0);
}

#[cfg(target_os = "linux")]
fn find_file_named(dir: &Path, name: &str) -> Option<PathBuf> {
    let entries = std::fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_file() && p.file_name().and_then(|s| s.to_str()) == Some(name) {
            return Some(p);
        }
        if p.is_dir() {
            if let Some(found) = find_file_named(&p, name) {
                return Some(found);
            }
        }
    }
    None
}

#[allow(dead_code)]
fn copy_and_atomic_replace(src: &Path, sibling_tmp: &Path, dst: &Path) -> Result<()> {
    std::fs::copy(src, sibling_tmp)
        .with_context(|| format!("copy {} to {}", src.display(), sibling_tmp.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(sibling_tmp, std::fs::Permissions::from_mode(0o755))?;
    }
    if let Err(e) = std::fs::rename(sibling_tmp, dst) {
        let _ = std::fs::remove_file(sibling_tmp);
        return Err(e).with_context(|| format!("rename over {}", dst.display()));
    }
    Ok(())
}

fn sanitize_tag(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn bytes_to_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_hex_matches_known_digest() {
        let digest = Sha256::digest(b"hello");
        assert_eq!(
            bytes_to_hex(digest.as_slice()),
            "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
        );
    }

    #[test]
    fn atomic_file_replace_in_temp_dir() {
        let dir = std::env::temp_dir().join(format!("reach-upd-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let dst = dir.join("reach.bin");
        let src = dir.join("new.bin");
        let tmp = dir.join(".reach.tmp");
        std::fs::write(&dst, b"old-bytes").unwrap();
        std::fs::write(&src, b"new-bytes-v2").unwrap();

        copy_and_atomic_replace(&src, &tmp, &dst).unwrap();
        assert_eq!(std::fs::read(&dst).unwrap(), b"new-bytes-v2");
        assert!(!tmp.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn detects_program_files_installs() {
        assert!(is_program_files_install(Path::new(
            r"C:\Program Files\Reach\Reach.exe"
        )));
        assert!(is_program_files_install(Path::new(
            r"C:\Program Files (x86)\Reach\Reach.exe"
        )));
        assert!(!is_program_files_install(Path::new(
            r"C:\Users\Jerem\Downloads\Reach\dist\Reach.exe"
        )));
    }
}
