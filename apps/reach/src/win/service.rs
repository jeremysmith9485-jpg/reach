#![allow(unsafe_op_in_unsafe_fn)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Security::{
    DuplicateTokenEx, SecurityImpersonation, SetTokenInformation, TokenPrimary, TokenSessionId,
    TOKEN_ALL_ACCESS,
};
use windows::Win32::System::RemoteDesktop::WTSGetActiveConsoleSessionId;
use windows::Win32::System::Services::*;
use windows::Win32::System::StationsAndDesktops::{CloseDesktop, OpenInputDesktop, SetThreadDesktop};
use windows::Win32::System::Threading::{
    CreateProcessAsUserW, GetCurrentProcess, OpenProcessToken, TerminateProcess,
    WaitForSingleObject, CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, PROCESS_INFORMATION,
    STARTUPINFOW,
};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

use crate::state::HostSettings;
use crate::win::vdd::wide;

pub const SERVICE_NAME: &str = "ReachHost";
pub const SERVICE_DISPLAY_NAME: &str = "Reach Remote Desktop Host";
pub const PROGRAM_DATA_DIR: &str = r"C:\ProgramData\Reach";
pub const SERVICE_EXE_PATH: &str = r"C:\ProgramData\Reach\ReachService.exe";
pub const SERVICE_STATUS_PATH: &str = r"C:\ProgramData\Reach\service-status.txt";

static SERVICE_STOP_FLAG: AtomicBool = AtomicBool::new(false);
static STATUS_HANDLE_RAW: AtomicUsize = AtomicUsize::new(0);

/// Non-admin query of the Windows Service Control Manager for `ReachHost`.
pub fn query_service_status() -> (bool, String) {
    unsafe {
        let Ok(scm) = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT) else {
            return (false, "SCM Unavailable".into());
        };
        let name_w = wide(SERVICE_NAME);
        let svc_res = OpenServiceW(scm, PCWSTR(name_w.as_ptr()), SERVICE_QUERY_STATUS);
        let Ok(svc) = svc_res else {
            let _ = CloseServiceHandle(scm);
            return (false, "Not Installed".into());
        };
        let mut ssp = SERVICE_STATUS_PROCESS::default();
        let mut needed = 0u32;
        let bytes = std::slice::from_raw_parts_mut(
            (&mut ssp as *mut SERVICE_STATUS_PROCESS).cast::<u8>(),
            std::mem::size_of::<SERVICE_STATUS_PROCESS>(),
        );
        let ok = QueryServiceStatusEx(svc, SC_STATUS_PROCESS_INFO, Some(bytes), &mut needed).is_ok();
        let _ = CloseServiceHandle(svc);
        let _ = CloseServiceHandle(scm);
        if !ok {
            return (false, "Installed (Status Unknown)".into());
        }
        match ssp.dwCurrentState {
            SERVICE_RUNNING => (true, "Running (Auto-Start at Boot)".into()),
            SERVICE_START_PENDING => (false, "Starting...".into()),
            SERVICE_STOP_PENDING => (false, "Stopping...".into()),
            SERVICE_STOPPED => (false, "Installed (Stopped)".into()),
            other => (false, format!("Installed (State {})", other.0)),
        }
    }
}

pub fn write_service_status(ticket: Option<&str>, status: &str) {
    let dir = Path::new(PROGRAM_DATA_DIR);
    let _ = std::fs::create_dir_all(dir);
    let body = format!(
        "status={status}\nticket={}\n",
        ticket.unwrap_or("")
    );
    let _ = std::fs::write(SERVICE_STATUS_PATH, body);
}

pub fn read_service_ticket() -> Option<String> {
    let txt = std::fs::read_to_string(SERVICE_STATUS_PATH).ok()?;
    for line in txt.lines() {
        if let Some(t) = line.strip_prefix("ticket=") {
            let trimmed = t.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

/// Bind the current thread to whichever Windows desktop currently receives input
/// (`Default`, `Winlogon` lock screen, or UAC `SecureDesktop`).
pub fn attach_to_input_desktop() {
    unsafe {
        if let Ok(desk) = OpenInputDesktop(
            Default::default(),
            false,
            windows::Win32::System::StationsAndDesktops::DESKTOP_ACCESS_FLAGS(0x01FF),
        ) {
            let _ = SetThreadDesktop(desk);
            let _ = CloseDesktop(desk);
        }
    }
}

pub fn launch_install_uac() -> Result<()> {
    launch_self_elevated("--service-install")
}

pub fn launch_uninstall_uac() -> Result<()> {
    launch_self_elevated("--service-uninstall")
}

fn launch_self_elevated(flag: &str) -> Result<()> {
    let exe = std::env::current_exe().context("resolve current_exe")?;
    let cmd = format!(
        "-NoProfile -ExecutionPolicy Bypass -Command \"& '{}' {flag}; Write-Host ''; Read-Host 'Press Enter to close'\"",
        exe.display()
    );
    let verb = wide("runas");
    let file = wide("powershell.exe");
    let params = wide(&cmd);
    let res = unsafe {
        ShellExecuteW(
            None,
            PCWSTR(verb.as_ptr()),
            PCWSTR(file.as_ptr()),
            PCWSTR(params.as_ptr()),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    if (res.0 as usize) <= 32 {
        bail!("ShellExecuteW(runas) failed with code {}", res.0 as isize);
    }
    Ok(())
}

fn run_sc(args: &[&str]) -> Result<String> {
    let out = Command::new("sc.exe")
        .args(args)
        .output()
        .with_context(|| format!("run sc.exe {:?}", args))?;
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    let combined = if stderr.is_empty() { stdout } else { format!("{stdout}\n{stderr}") };
    if !out.status.success() {
        bail!("sc.exe {:?} failed ({}): {combined}", args, out.status);
    }
    Ok(combined)
}

/// Elevated CLI entrypoint: `--service-install`.
pub fn run_install() -> Result<()> {
    println!("Installing / updating {SERVICE_NAME} ({SERVICE_DISPLAY_NAME})...");
    let _ = Command::new("sc.exe").args(["stop", SERVICE_NAME]).output();
    for _ in 0..20 {
        let (running, _) = query_service_status();
        if !running {
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }

    std::fs::create_dir_all(PROGRAM_DATA_DIR).context("create C:\\ProgramData\\Reach")?;
    let exe = std::env::current_exe().context("current_exe")?;
    let dst = PathBuf::from(SERVICE_EXE_PATH);
    if exe != dst {
        std::fs::copy(&exe, &dst)
            .with_context(|| format!("copy {} -> {}", exe.display(), dst.display()))?;
    }

    let _ = Command::new("sc.exe").args(["delete", SERVICE_NAME]).output();
    std::thread::sleep(Duration::from_millis(300));

    let bin_path = format!("\"{SERVICE_EXE_PATH}\" --service-run");
    run_sc(&[
        "create",
        SERVICE_NAME,
        "binPath=",
        &bin_path,
        "start=",
        "auto",
        "DisplayName=",
        SERVICE_DISPLAY_NAME,
        "obj=",
        "LocalSystem",
    ])?;
    let _ = run_sc(&[
        "description",
        SERVICE_NAME,
        "Reach low-latency remote desktop host service (runs on boot, lock screen, and UAC prompts).",
    ]);
    let _ = run_sc(&[
        "failure",
        SERVICE_NAME,
        "reset=",
        "86400",
        "actions=",
        "restart/3000/restart/3000/restart/5000",
    ]);
    run_sc(&["start", SERVICE_NAME])?;
    println!("Success: {SERVICE_NAME} installed and started.");
    Ok(())
}

/// Elevated CLI entrypoint: `--service-uninstall`.
pub fn run_uninstall() -> Result<()> {
    println!("Stopping and removing {SERVICE_NAME}...");
    let _ = Command::new("sc.exe").args(["stop", SERVICE_NAME]).output();
    for _ in 0..20 {
        let (running, _) = query_service_status();
        if !running {
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    let _ = run_sc(&["delete", SERVICE_NAME]);
    let _ = std::fs::remove_file(SERVICE_STATUS_PATH);
    let _ = std::fs::remove_file(SERVICE_EXE_PATH);
    println!("Success: {SERVICE_NAME} stopped and uninstalled.");
    Ok(())
}

/// Windows SCM entrypoint: `--service-run` (Session 0 supervisor).
pub fn run_service_dispatcher() -> Result<()> {
    let mut name_w = wide(SERVICE_NAME);
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: PWSTR(name_w.as_mut_ptr()),
            lpServiceProc: Some(service_main),
        },
        SERVICE_TABLE_ENTRYW::default(),
    ];
    unsafe {
        StartServiceCtrlDispatcherW(table.as_ptr()).context("StartServiceCtrlDispatcherW")?;
    }
    Ok(())
}

unsafe fn set_scm_state(state: SERVICE_STATUS_CURRENT_STATE, wait_hint_ms: u32) {
    let raw = STATUS_HANDLE_RAW.load(Ordering::Acquire);
    if raw == 0 {
        return;
    }
    let handle = SERVICE_STATUS_HANDLE(raw as *mut _);
    let accepted = if state == SERVICE_RUNNING {
        SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN
    } else {
        0
    };
    let status = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: accepted,
        dwWin32ExitCode: 0,
        dwServiceSpecificExitCode: 0,
        dwCheckPoint: 0,
        dwWaitHint: wait_hint_ms,
    };
    let _ = SetServiceStatus(handle, &status);
}

unsafe extern "system" fn service_ctrl_handler(
    ctrl: u32,
    _event_type: u32,
    _event_data: *mut std::ffi::c_void,
    _context: *mut std::ffi::c_void,
) -> u32 {
    match ctrl {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
            SERVICE_STOP_FLAG.store(true, Ordering::SeqCst);
            set_scm_state(SERVICE_STOP_PENDING, 4000);
            0
        }
        _ => 0,
    }
}

unsafe extern "system" fn service_main(_argc: u32, _argv: *mut PWSTR) {
    let name_w = wide(SERVICE_NAME);
    let Ok(handle) = RegisterServiceCtrlHandlerExW(
        PCWSTR(name_w.as_ptr()),
        Some(service_ctrl_handler),
        None,
    ) else {
        return;
    };
    STATUS_HANDLE_RAW.store(handle.0 as usize, Ordering::Release);
    set_scm_state(SERVICE_START_PENDING, 3000);
    set_scm_state(SERVICE_RUNNING, 0);
    write_service_status(None, "Supervisor running; starting console agent...");

    let mut child: Option<(HANDLE, u32)> = None;
    let mut last_spawn = Instant::now() - Duration::from_secs(10);

    while !SERVICE_STOP_FLAG.load(Ordering::Acquire) {
        let active_session = WTSGetActiveConsoleSessionId();

        // Check if existing agent died or console session switched.
        if let Some((hproc, sess)) = child {
            let exited = WaitForSingleObject(hproc, 0).0 == 0;
            if exited || (active_session != 0xFFFF_FFFF && active_session != sess) {
                if !exited {
                    let _ = TerminateProcess(hproc, 0);
                }
                let _ = CloseHandle(hproc);
                child = None;
            }
        }

        if child.is_none() && active_session != 0xFFFF_FFFF && last_spawn.elapsed() >= Duration::from_secs(2) {
            last_spawn = Instant::now();
            match spawn_session_agent(active_session) {
                Ok(hproc) => child = Some((hproc, active_session)),
                Err(e) => {
                    write_service_status(None, &format!("Waiting for session {active_session}: {e:#}"));
                }
            }
        }

        std::thread::sleep(Duration::from_millis(400));
    }

    if let Some((hproc, _)) = child.take() {
        let _ = TerminateProcess(hproc, 0);
        let _ = CloseHandle(hproc);
    }
    write_service_status(None, "Stopped");
    set_scm_state(SERVICE_STOPPED, 0);
}

unsafe fn spawn_session_agent(session_id: u32) -> Result<HANDLE> {
    let mut self_tok = HANDLE::default();
    OpenProcessToken(GetCurrentProcess(), TOKEN_ALL_ACCESS, &mut self_tok)
        .context("OpenProcessToken")?;

    let mut dup_tok = HANDLE::default();
    let dup_res = DuplicateTokenEx(
        self_tok,
        TOKEN_ALL_ACCESS,
        None,
        SecurityImpersonation,
        TokenPrimary,
        &mut dup_tok,
    );
    let _ = CloseHandle(self_tok);
    dup_res.context("DuplicateTokenEx")?;

    let sid = session_id;
    let set_res = SetTokenInformation(
        dup_tok,
        TokenSessionId,
        (&sid as *const u32).cast(),
        std::mem::size_of::<u32>() as u32,
    );
    if let Err(e) = set_res {
        let _ = CloseHandle(dup_tok);
        return Err(e).context("SetTokenInformation(TokenSessionId)");
    }

    let exe = std::env::current_exe().context("current_exe")?;
    let mut cmd_w = wide(&format!("\"{}\" --session-agent", exe.display()));
    let mut desktop_w = wide(r"winsta0\default");
    let si = STARTUPINFOW {
        cb: std::mem::size_of::<STARTUPINFOW>() as u32,
        lpDesktop: PWSTR(desktop_w.as_mut_ptr()),
        ..Default::default()
    };
    let mut pi = PROCESS_INFORMATION::default();
    let res = CreateProcessAsUserW(
        Some(dup_tok),
        PCWSTR::null(),
        Some(PWSTR(cmd_w.as_mut_ptr())),
        None,
        None,
        false,
        CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT,
        None,
        PCWSTR::null(),
        &si,
        &mut pi,
    );
    let _ = CloseHandle(dup_tok);
    res.context("CreateProcessAsUserW(--session-agent)")?;
    let _ = CloseHandle(pi.hThread);
    Ok(pi.hProcess)
}

/// Interactive console session agent entrypoint (`--session-agent`, runs as `SYSTEM`).
pub fn run_session_agent() -> Result<()> {
    reach_log::init("reach-service-agent");
    attach_to_input_desktop();
    let shared = crate::state::new_shared();
    crate::win::audio::restore_pending_audio_if_needed(true);
    crate::win::diag::refresh_system_sections(&shared);

    let settings = HostSettings::load(&crate::identity::host_settings_path(true));
    let stop = Arc::new(AtomicBool::new(false));
    let rt = tokio::runtime::Runtime::new().context("tokio runtime for service agent")?;
    tracing::info!("Reach service session agent started (PID {})", std::process::id());
    rt.block_on(crate::win::host::run_headless_host(
        shared,
        settings,
        stop,
        true,
    ))
}
