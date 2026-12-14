//! Windows virtual Xbox 360 controller backend powered by `ViGEmBus` via direct Win32
//! `DeviceIoControl` requests (pure Rust, zero C/C++ runtime DLLs required).
//!
//! Uses a dedicated overlapped `CreateFileW` handle per connected pad slot so unplugging or
//! cancelling one pad's `IOCTL_XUSB_REQUEST_NOTIFICATION` wait never disturbs other slots.

use std::ffi::c_void;
use std::mem::{size_of, zeroed};
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use anyhow::{bail, Context, Result};
use reach_input::gamepad::{
    GamepadReport, RumbleCallback, RumbleFeedback, UnavailableGamepadBackend, VirtualGamepadBackend,
    MAX_GAMEPADS,
};
use windows::core::GUID;
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInterfaces, SetupDiGetClassDevsW,
    SetupDiGetDeviceInterfaceDetailW, DIGCF_DEVICEINTERFACE, DIGCF_PRESENT,
    SP_DEVICE_INTERFACE_DATA, SP_DEVICE_INTERFACE_DETAIL_DATA_W,
};
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_IO_PENDING, ERROR_NO_MORE_ITEMS, HANDLE,
    INVALID_HANDLE_VALUE,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_OVERLAPPED, FILE_GENERIC_READ,
    FILE_GENERIC_WRITE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject, INFINITE};
use windows::Win32::System::IO::{CancelIoEx, DeviceIoControl, GetOverlappedResult, OVERLAPPED};

// Official ViGEmBus device interface GUID `{96E42B22-F5E9-42F8-B043-ED0F932F014F}`.
const GUID_DEVINTERFACE_BUSENUM_VIGEM: GUID =
    GUID::from_u128(0x96E42B22_F5E9_42F8_B043_ED0F932F014F);

const VIGEM_COMMON_VERSION: u32 = 0x0001;
const VIGEM_TARGET_XBOX360_WIRED: u32 = 0;
const XBOX360_VID: u16 = 0x045E;
const XBOX360_PID: u16 = 0x028E;

const fn ctl_code(device_type: u32, function: u32, method: u32, access: u32) -> u32 {
    (device_type << 16) | (access << 14) | (function << 2) | method
}

const FILE_DEVICE_BUS_EXTENDER: u32 = 0x0000_002A;
const METHOD_BUFFERED: u32 = 0;
const FILE_READ_DATA: u32 = 0x0001;
const FILE_WRITE_DATA: u32 = 0x0002;
const IOCTL_VIGEM_BASE: u32 = 0x801;

const IOCTL_VIGEM_PLUGIN_TARGET: u32 =
    ctl_code(FILE_DEVICE_BUS_EXTENDER, IOCTL_VIGEM_BASE, METHOD_BUFFERED, FILE_WRITE_DATA);
const IOCTL_VIGEM_UNPLUG_TARGET: u32 =
    ctl_code(FILE_DEVICE_BUS_EXTENDER, IOCTL_VIGEM_BASE + 1, METHOD_BUFFERED, FILE_WRITE_DATA);
const IOCTL_VIGEM_CHECK_VERSION: u32 =
    ctl_code(FILE_DEVICE_BUS_EXTENDER, IOCTL_VIGEM_BASE + 2, METHOD_BUFFERED, FILE_WRITE_DATA);
const IOCTL_VIGEM_WAIT_DEVICE_READY: u32 =
    ctl_code(FILE_DEVICE_BUS_EXTENDER, IOCTL_VIGEM_BASE + 3, METHOD_BUFFERED, FILE_WRITE_DATA);

const IOCTL_XUSB_REQUEST_NOTIFICATION: u32 = ctl_code(
    FILE_DEVICE_BUS_EXTENDER,
    IOCTL_VIGEM_BASE + 0x200,
    METHOD_BUFFERED,
    FILE_READ_DATA | FILE_WRITE_DATA,
);
const IOCTL_XUSB_SUBMIT_REPORT: u32 = ctl_code(
    FILE_DEVICE_BUS_EXTENDER,
    IOCTL_VIGEM_BASE + 0x201,
    METHOD_BUFFERED,
    FILE_WRITE_DATA,
);

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct VigemCheckVersion {
    size: u32,
    version: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct VigemPluginTarget {
    size: u32,
    serial_no: u32,
    target_type: u32,
    vendor_id: u16,
    product_id: u16,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct VigemUnplugTarget {
    size: u32,
    serial_no: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct VigemWaitDeviceReady {
    size: u32,
    serial_no: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct XusbReport {
    w_buttons: u16,
    b_left_trigger: u8,
    b_right_trigger: u8,
    s_thumb_lx: i16,
    s_thumb_ly: i16,
    s_thumb_rx: i16,
    s_thumb_ry: i16,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct XusbSubmitReport {
    size: u32,
    serial_no: u32,
    report: XusbReport,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct XusbRequestNotification {
    size: u32,
    serial_no: u32,
    large_motor: u8,
    small_motor: u8,
    led_number: u8,
}

#[derive(Debug, Clone)]
pub struct ViGEmProbe {
    pub available: bool,
    pub summary: String,
}

/// Probe whether the `ViGEmBus` kernel driver is installed and responds to version checks.
pub fn probe_vigem() -> ViGEmProbe {
    match find_vigem_device_path().and_then(|path| open_checked_bus_handle(&path)) {
        Ok(h) => {
            unsafe {
                let _ = CloseHandle(h);
            }
            ViGEmProbe {
                available: true,
                summary: "ViGEmBus Driver: Ready (Xbox 360 virtual controllers + rumble supported)".into(),
            }
        }
        Err(e) => ViGEmProbe {
            available: false,
            summary: format!(
                "ViGEmBus Driver: Not installed ({e:#}). Install ViGEmBus (nefarius/ViGEmBus) on host to enable virtual Xbox 360 controllers."
            ),
        },
    }
}

/// Choose live `ViGEmBackend` when `ViGEmBus` is present, or `UnavailableGamepadBackend` otherwise.
pub fn create_default_host_backend() -> Arc<dyn VirtualGamepadBackend> {
    let probe = probe_vigem();
    if probe.available {
        Arc::new(ViGEmBackend::new())
    } else {
        Arc::new(UnavailableGamepadBackend::new(probe.summary))
    }
}

fn find_vigem_device_path() -> Result<Vec<u16>> {
    unsafe {
        let info_set = SetupDiGetClassDevsW(
            Some(&GUID_DEVINTERFACE_BUSENUM_VIGEM),
            None,
            None,
            DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
        )
        .context("SetupDiGetClassDevsW")?;

        struct InfoGuard(windows::Win32::Devices::DeviceAndDriverInstallation::HDEVINFO);
        impl Drop for InfoGuard {
            fn drop(&mut self) {
                unsafe {
                    let _ = SetupDiDestroyDeviceInfoList(self.0);
                }
            }
        }
        let _guard = InfoGuard(info_set);

        let mut iface_data = SP_DEVICE_INTERFACE_DATA {
            cbSize: size_of::<SP_DEVICE_INTERFACE_DATA>() as u32,
            ..zeroed()
        };
        if let Err(e) = SetupDiEnumDeviceInterfaces(
            info_set,
            None,
            &GUID_DEVINTERFACE_BUSENUM_VIGEM,
            0,
            &mut iface_data,
        ) {
            if GetLastError() == ERROR_NO_MORE_ITEMS {
                bail!("no ViGEmBus device interface enumerated");
            }
            return Err(e).context("SetupDiEnumDeviceInterfaces");
        }

        let mut required_bytes = 0u32;
        let _ = SetupDiGetDeviceInterfaceDetailW(
            info_set,
            &iface_data,
            None,
            0,
            Some(&mut required_bytes),
            None,
        );
        if required_bytes == 0 {
            bail!("SetupDiGetDeviceInterfaceDetailW returned empty size");
        }

        let word_len = (required_bytes as usize).div_ceil(2).max(4);
        let mut buf = vec![0u16; word_len];
        let detail = buf.as_mut_ptr() as *mut SP_DEVICE_INTERFACE_DETAIL_DATA_W;
        (*detail).cbSize = size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;

        SetupDiGetDeviceInterfaceDetailW(
            info_set,
            &iface_data,
            Some(detail),
            required_bytes,
            None,
            None,
        )
        .context("SetupDiGetDeviceInterfaceDetailW")?;

        // `DevicePath` is a null-terminated UTF-16 string starting right after `cbSize` (DWORD).
        let path_start = detail.cast::<u32>().add(1).cast::<u16>();
        let max_chars = word_len.saturating_sub(2);
        let mut out = Vec::new();
        for i in 0..max_chars {
            let ch = *path_start.add(i);
            out.push(ch);
            if ch == 0 {
                break;
            }
        }
        if out.last().copied() != Some(0) {
            out.push(0);
        }
        Ok(out)
    }
}

fn open_checked_bus_handle(path_utf16: &[u16]) -> Result<HANDLE> {
    let handle = unsafe {
        CreateFileW(
            windows::core::PCWSTR(path_utf16.as_ptr()),
            (FILE_GENERIC_READ | FILE_GENERIC_WRITE).0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OVERLAPPED,
            None,
        )
        .context("CreateFileW(ViGEmBus)")?
    };
    if handle == INVALID_HANDLE_VALUE || handle.is_invalid() {
        bail!("invalid ViGEmBus handle");
    }

    let check = VigemCheckVersion {
        size: size_of::<VigemCheckVersion>() as u32,
        version: VIGEM_COMMON_VERSION,
    };
    if let Err(e) = ioctl_overlapped::<VigemCheckVersion, VigemCheckVersion>(
        handle,
        IOCTL_VIGEM_CHECK_VERSION,
        &check,
        None,
    ) {
        unsafe {
            let _ = CloseHandle(handle);
        }
        return Err(e).context("IOCTL_VIGEM_CHECK_VERSION");
    }
    Ok(handle)
}

fn ioctl_overlapped<In, Out>(
    handle: HANDLE,
    ioctl_code: u32,
    input: &In,
    mut output: Option<&mut Out>,
) -> Result<()> {
    unsafe {
        let ev = CreateEventW(None, true, false, None).context("CreateEventW")?;
        struct EventGuard(HANDLE);
        impl Drop for EventGuard {
            fn drop(&mut self) {
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
        let _guard = EventGuard(ev);

        let mut ov = OVERLAPPED {
            hEvent: ev,
            ..zeroed()
        };
        let (out_ptr, out_len) = match output.as_deref_mut() {
            Some(o) => (o as *mut Out as *mut c_void, size_of::<Out>() as u32),
            None => (null_mut(), 0),
        };
        let mut bytes_returned = 0u32;
        let res = DeviceIoControl(
            handle,
            ioctl_code,
            Some(input as *const In as *const c_void),
            size_of::<In>() as u32,
            if out_len > 0 { Some(out_ptr) } else { None },
            out_len,
            Some(&mut bytes_returned),
            Some(&mut ov),
        );
        if res.is_err() {
            let err = GetLastError();
            if err != ERROR_IO_PENDING {
                return res.context("DeviceIoControl");
            }
            let _ = WaitForSingleObject(ev, INFINITE);
        }
        GetOverlappedResult(handle, &ov, &mut bytes_returned, true)
            .context("GetOverlappedResult")?;
        Ok(())
    }
}

struct ViGEmPadSlot {
    handle_raw: usize,
    serial_no: u32,
    stop: Arc<AtomicBool>,
    notif_thread: Option<JoinHandle<()>>,
}

impl ViGEmPadSlot {
    fn handle(&self) -> HANDLE {
        HANDLE(self.handle_raw as *mut c_void)
    }

    fn shutdown(mut self) {
        self.stop.store(true, Ordering::Release);
        let h = self.handle();
        unsafe {
            let _ = CancelIoEx(h, None);
        }
        if let Some(t) = self.notif_thread.take() {
            let _ = t.join();
        }
        let unplug = VigemUnplugTarget {
            size: size_of::<VigemUnplugTarget>() as u32,
            serial_no: self.serial_no,
        };
        let _ = ioctl_overlapped::<VigemUnplugTarget, VigemUnplugTarget>(
            h,
            IOCTL_VIGEM_UNPLUG_TARGET,
            &unplug,
            None,
        );
        unsafe {
            let _ = CloseHandle(h);
        }
    }
}

/// Live `ViGEmBus` backend spawning Xbox 360 wired controllers (`0..4`) with rumble notifications.
pub struct ViGEmBackend {
    slots: Mutex<[Option<ViGEmPadSlot>; MAX_GAMEPADS]>,
}

impl ViGEmBackend {
    pub fn new() -> Self {
        Self {
            slots: Mutex::new(std::array::from_fn(|_| None)),
        }
    }
}

impl Default for ViGEmBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for ViGEmBackend {
    fn drop(&mut self) {
        self.disconnect_all();
    }
}

impl VirtualGamepadBackend for ViGEmBackend {
    fn backend_name(&self) -> &str {
        "ViGEmBus (Xbox 360)"
    }

    fn is_available(&self) -> bool {
        true
    }

    fn connect_pad(&self, pad_id: u8, name: &str, on_rumble: RumbleCallback) -> Result<(), String> {
        let idx = pad_id as usize;
        if idx >= MAX_GAMEPADS {
            return Err(format!("pad_id {pad_id} exceeds MAX_GAMEPADS"));
        }

        // Unplug any previous device in this slot before opening the new one.
        self.disconnect_pad(pad_id);

        let path = find_vigem_device_path().map_err(|e| format!("{e:#}"))?;
        let handle = open_checked_bus_handle(&path).map_err(|e| format!("{e:#}"))?;
        let serial_no = pad_id as u32 + 1;

        let plugin = VigemPluginTarget {
            size: size_of::<VigemPluginTarget>() as u32,
            serial_no,
            target_type: VIGEM_TARGET_XBOX360_WIRED,
            vendor_id: XBOX360_VID,
            product_id: XBOX360_PID,
        };
        if let Err(e) = ioctl_overlapped::<VigemPluginTarget, VigemPluginTarget>(
            handle,
            IOCTL_VIGEM_PLUGIN_TARGET,
            &plugin,
            None,
        ) {
            unsafe {
                let _ = CloseHandle(handle);
            }
            return Err(format!("IOCTL_VIGEM_PLUGIN_TARGET failed: {e:#}"));
        }

        let wait_ready = VigemWaitDeviceReady {
            size: size_of::<VigemWaitDeviceReady>() as u32,
            serial_no,
        };
        if let Err(e) = ioctl_overlapped::<VigemWaitDeviceReady, VigemWaitDeviceReady>(
            handle,
            IOCTL_VIGEM_WAIT_DEVICE_READY,
            &wait_ready,
            None,
        ) {
            let unplug = VigemUnplugTarget {
                size: size_of::<VigemUnplugTarget>() as u32,
                serial_no,
            };
            let _ = ioctl_overlapped::<VigemUnplugTarget, VigemUnplugTarget>(
                handle,
                IOCTL_VIGEM_UNPLUG_TARGET,
                &unplug,
                None,
            );
            unsafe {
                let _ = CloseHandle(handle);
            }
            return Err(format!("IOCTL_VIGEM_WAIT_DEVICE_READY failed: {e:#}"));
        }

        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let handle_raw = handle.0 as usize;
        let notif_thread = std::thread::Builder::new()
            .name(format!("reach-vigem-rumble-{pad_id}"))
            .spawn(move || {
                let h = HANDLE(handle_raw as *mut c_void);
                let mut last_large = 0u8;
                let mut last_small = 0u8;
                while !stop_bg.load(Ordering::Acquire) {
                    let req = XusbRequestNotification {
                        size: size_of::<XusbRequestNotification>() as u32,
                        serial_no,
                        ..Default::default()
                    };
                    let mut out = req;
                    match ioctl_overlapped(h, IOCTL_XUSB_REQUEST_NOTIFICATION, &req, Some(&mut out)) {
                        Ok(()) => {
                            if stop_bg.load(Ordering::Acquire) {
                                break;
                            }
                            if out.large_motor != last_large || out.small_motor != last_small {
                                last_large = out.large_motor;
                                last_small = out.small_motor;
                                on_rumble(RumbleFeedback {
                                    pad_id,
                                    large_motor: out.large_motor,
                                    small_motor: out.small_motor,
                                });
                            }
                        }
                        Err(_) => {
                            if stop_bg.load(Ordering::Acquire) {
                                break;
                            }
                            std::thread::sleep(std::time::Duration::from_millis(20));
                        }
                    }
                }
            })
            .ok();

        tracing::info!("ViGEmBus plugged virtual Xbox 360 pad #{pad_id} (serial {serial_no}) for '{name}'");
        let mut g = self.slots.lock().unwrap();
        g[idx] = Some(ViGEmPadSlot {
            handle_raw,
            serial_no,
            stop,
            notif_thread,
        });
        Ok(())
    }

    fn disconnect_pad(&self, pad_id: u8) {
        let idx = pad_id as usize;
        if idx >= MAX_GAMEPADS {
            return;
        }
        let old = self.slots.lock().unwrap()[idx].take();
        if let Some(slot) = old {
            slot.shutdown();
            tracing::info!("ViGEmBus unplugged virtual Xbox 360 pad #{pad_id}");
        }
    }

    fn submit_report(&self, pad_id: u8, report: GamepadReport) -> Result<(), String> {
        let idx = pad_id as usize;
        if idx >= MAX_GAMEPADS {
            return Err(format!("pad_id {pad_id} exceeds MAX_GAMEPADS"));
        }
        let g = self.slots.lock().unwrap();
        let Some(slot) = g[idx].as_ref() else {
            return Err(format!("ViGEmBus pad #{pad_id} not plugged"));
        };
        let pkt = XusbSubmitReport {
            size: size_of::<XusbSubmitReport>() as u32,
            serial_no: slot.serial_no,
            report: XusbReport {
                w_buttons: report.buttons,
                b_left_trigger: report.left_trigger,
                b_right_trigger: report.right_trigger,
                s_thumb_lx: report.thumb_lx,
                s_thumb_ly: report.thumb_ly,
                s_thumb_rx: report.thumb_rx,
                s_thumb_ry: report.thumb_ry,
            },
        };
        ioctl_overlapped::<XusbSubmitReport, XusbSubmitReport>(
            slot.handle(),
            IOCTL_XUSB_SUBMIT_REPORT,
            &pkt,
            None,
        )
        .map_err(|e| format!("IOCTL_XUSB_SUBMIT_REPORT failed: {e:#}"))
    }

    fn disconnect_all(&self) {
        let slots: Vec<ViGEmPadSlot> = {
            let mut g = self.slots.lock().unwrap();
            g.iter_mut().filter_map(|s| s.take()).collect()
        };
        for slot in slots {
            slot.shutdown();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vigem_abi_sizes_and_ioctls_match_bus_shared_h() {
        assert_eq!(size_of::<VigemCheckVersion>(), 8);
        assert_eq!(size_of::<VigemPluginTarget>(), 16);
        assert_eq!(size_of::<VigemUnplugTarget>(), 8);
        assert_eq!(size_of::<VigemWaitDeviceReady>(), 8);
        assert_eq!(size_of::<XusbReport>(), 12);
        assert_eq!(size_of::<XusbSubmitReport>(), 20);
        assert_eq!(size_of::<XusbRequestNotification>(), 12);

        // Matches CTL_CODE(FILE_DEVICE_BUS_EXTENDER = 0x2A, func, METHOD_BUFFERED = 0, access)
        assert_eq!(IOCTL_VIGEM_PLUGIN_TARGET, 0x002A_A004);
        assert_eq!(IOCTL_VIGEM_UNPLUG_TARGET, 0x002A_A008);
        assert_eq!(IOCTL_VIGEM_CHECK_VERSION, 0x002A_A00C);
        assert_eq!(IOCTL_VIGEM_WAIT_DEVICE_READY, 0x002A_A010);
        assert_eq!(IOCTL_XUSB_REQUEST_NOTIFICATION, 0x002A_E804);
        assert_eq!(IOCTL_XUSB_SUBMIT_REPORT, 0x002A_A808);
    }
}
