//! Windows unattended power helpers: dedicated-thread keep-awake guard and graceful remote reboot.

use std::os::windows::process::CommandExt;
use std::process::Command;
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, HANDLE, LUID};
use windows::Win32::Security::{
    AdjustTokenPrivileges, LookupPrivilegeValueW, SE_PRIVILEGE_ENABLED, SE_SHUTDOWN_NAME,
    TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
};
use windows::Win32::System::Power::{
    SetThreadExecutionState, ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED,
    EXECUTION_STATE,
};
use windows::Win32::System::Shutdown::{
    InitiateSystemShutdownExW, SHTDN_REASON_FLAG_PLANNED, SHTDN_REASON_MAJOR_APPLICATION,
    SHTDN_REASON_MINOR_MAINTENANCE,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const REFRESH_INTERVAL: Duration = Duration::from_secs(30);

/// Returns whether a remote `ClientMsg::RestartHostPc` request should be honored.
/// Never allows local loopback sessions or View-Only clients to restart the host PC.
pub fn can_accept_remote_reboot(is_loopback: bool, allow_input: bool) -> bool {
    !is_loopback && allow_input
}

/// RAII guard preventing Windows sleep/display-off while a remote client is actively streaming.
///
/// Win32's `SetThreadExecutionState` is **per-OS-thread**, so this guard spawns a dedicated
/// lightweight thread (`reach-keep-awake`) to set and later clear `ES_CONTINUOUS` on the exact
/// same OS thread, eliminating async `tokio` thread-migration leaks.
pub struct HostKeepAwakeGuard {
    stop_tx: Option<mpsc::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl HostKeepAwakeGuard {
    pub fn enter() -> Self {
        let active_flags = (ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED).0;
        let clear_flags = ES_CONTINUOUS.0;
        Self::enter_with_hook(active_flags, clear_flags, |flags| {
            unsafe {
                let _ = SetThreadExecutionState(EXECUTION_STATE(flags));
            }
        })
    }

    pub fn enter_with_hook<F>(active_flags: u32, clear_flags: u32, mut set_state: F) -> Self
    where
        F: FnMut(u32) + Send + 'static,
    {
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        let thread = std::thread::Builder::new()
            .name("reach-keep-awake".into())
            .spawn(move || {
                tracing::debug!("host keep-awake guard active (flags=0x{active_flags:x})");
                set_state(active_flags);
                loop {
                    match stop_rx.recv_timeout(REFRESH_INTERVAL) {
                        Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            set_state(active_flags);
                        }
                    }
                }
                set_state(clear_flags);
                tracing::debug!("host keep-awake guard cleared (flags=0x{clear_flags:x})");
            })
            .ok();
        Self {
            stop_tx: Some(stop_tx),
            thread,
        }
    }
}

impl Drop for HostKeepAwakeGuard {
    fn drop(&mut self) {
        drop(self.stop_tx.take());
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn enable_shutdown_privilege() -> Result<()> {
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
            &mut token,
        )
        .context("OpenProcessToken(TOKEN_ADJUST_PRIVILEGES)")?;

        let result = (|| -> Result<()> {
            let mut luid = LUID::default();
            LookupPrivilegeValueW(None, SE_SHUTDOWN_NAME, &mut luid)
                .context("LookupPrivilegeValueW(SE_SHUTDOWN_NAME)")?;

            let mut tp = TOKEN_PRIVILEGES {
                PrivilegeCount: 1,
                ..Default::default()
            };
            tp.Privileges[0].Luid = luid;
            tp.Privileges[0].Attributes = SE_PRIVILEGE_ENABLED;

            AdjustTokenPrivileges(token, false, Some(&tp), 0, None, None)
                .context("AdjustTokenPrivileges(SE_SHUTDOWN_NAME)")?;
            Ok(())
        })();

        let _ = CloseHandle(token);
        result
    }
}

/// Initiate a graceful (non-forced) Windows restart after dropping display/audio guards.
/// Falls back to `shutdown.exe /r /t 2` if `InitiateSystemShutdownExW` fails.
pub fn initiate_graceful_system_reboot() -> Result<()> {
    let priv_res = enable_shutdown_privilege();
    if let Err(e) = &priv_res {
        tracing::warn!("could not enable SeShutdownPrivilege ({e:#}); trying reboot anyway");
    }

    let msg_w: Vec<u16> = "Reach remote restart requested"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let reason = SHTDN_REASON_MAJOR_APPLICATION
        | SHTDN_REASON_MINOR_MAINTENANCE
        | SHTDN_REASON_FLAG_PLANNED;

    let api_res = unsafe {
        InitiateSystemShutdownExW(
            None,
            PCWSTR(msg_w.as_ptr()),
            2,
            false,
            true,
            reason,
        )
    };
    if api_res.is_ok() {
        tracing::info!("initiated graceful Windows restart via InitiateSystemShutdownExW");
        return Ok(());
    }
    tracing::warn!(
        "InitiateSystemShutdownExW failed ({:?}); falling back to shutdown.exe /r /t 2",
        api_res.err()
    );

    let status = Command::new("shutdown.exe")
        .args(["/r", "/t", "2", "/c", "Reach remote restart requested"])
        .creation_flags(CREATE_NO_WINDOW)
        .status()
        .context("spawn shutdown.exe")?;
    if !status.success() {
        bail!("shutdown.exe exited with status {status}");
    }
    tracing::info!("initiated graceful Windows restart via shutdown.exe");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use std::thread::ThreadId;

    #[test]
    fn can_accept_remote_reboot_blocks_loopback_and_view_only() {
        assert!(can_accept_remote_reboot(false, true));
        assert!(!can_accept_remote_reboot(true, true));
        assert!(!can_accept_remote_reboot(false, false));
        assert!(!can_accept_remote_reboot(true, false));
    }

    #[test]
    fn keep_awake_guard_sets_and_clears_on_same_os_thread() {
        let active = (ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED).0;
        let clear = ES_CONTINUOUS.0;
        let events: Arc<Mutex<Vec<(ThreadId, u32)>>> = Arc::new(Mutex::new(Vec::new()));
        let events_bg = Arc::clone(&events);

        let guard = HostKeepAwakeGuard::enter_with_hook(active, clear, move |flags| {
            events_bg.lock().unwrap().push((std::thread::current().id(), flags));
        });
        drop(guard);

        let log = events.lock().unwrap().clone();
        assert_eq!(log.len(), 2, "expected enter + clear calls, got {log:?}");
        assert_eq!(log[0].1, active);
        assert_eq!(log[1].1, clear);
        assert_eq!(
            log[0].0, log[1].0,
            "SetThreadExecutionState must be set and cleared on the same OS thread"
        );
    }
}
