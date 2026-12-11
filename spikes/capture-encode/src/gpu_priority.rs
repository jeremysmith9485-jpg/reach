//! Raise the process's GPU scheduling priority so capture copies and colour conversion are not
//! starved by a game saturating the (shared) GPU. Same technique as Sunshine.
//!
//! `REALTIME` class needs `SeIncreaseBasePriorityPrivilege` (admin / SYSTEM service).

use windows::core::{Interface, PCWSTR};
use windows::Win32::Foundation::{HANDLE, LUID};
use windows::Win32::Graphics::Direct3D11::ID3D11Device;
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Security::{
    AdjustTokenPrivileges, LookupPrivilegeValueW, SE_PRIVILEGE_ENABLED, TOKEN_ADJUST_PRIVILEGES,
    TOKEN_PRIVILEGES, TOKEN_QUERY,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

#[link(name = "gdi32")]
unsafe extern "system" {
    fn D3DKMTSetProcessSchedulingPriorityClass(process: HANDLE, class: i32) -> i32;
}

const D3DKMT_SCHEDULINGPRIORITYCLASS_HIGH: i32 = 4;
const D3DKMT_SCHEDULINGPRIORITYCLASS_REALTIME: i32 = 5;

fn enable_privilege(name: &str) -> bool {
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let wide: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
        let mut luid = LUID::default();
        if LookupPrivilegeValueW(PCWSTR::null(), PCWSTR(wide.as_ptr()), &mut luid).is_err() {
            return false;
        }
        let mut tp = TOKEN_PRIVILEGES { PrivilegeCount: 1, ..Default::default() };
        tp.Privileges[0].Luid = luid;
        tp.Privileges[0].Attributes = SE_PRIVILEGE_ENABLED;
        AdjustTokenPrivileges(token, false, Some(&tp), 0, None, None).is_ok()
            && windows::Win32::Foundation::GetLastError().is_ok()
    }
}

pub fn raise(device: &ID3D11Device) {
    let privileged = enable_privilege("SeIncreaseBasePriorityPrivilege");
    println!("[gpu-priority] SeIncreaseBasePriorityPrivilege enabled: {privileged}");
    unsafe {
        for (name, class) in [
            ("REALTIME", D3DKMT_SCHEDULINGPRIORITYCLASS_REALTIME),
            ("HIGH", D3DKMT_SCHEDULINGPRIORITYCLASS_HIGH),
        ] {
            let status = D3DKMTSetProcessSchedulingPriorityClass(GetCurrentProcess(), class);
            println!("[gpu-priority] scheduling class {name}: NTSTATUS {status:#x}");
            if status == 0 {
                break;
            }
        }
        match device.cast::<IDXGIDevice>().and_then(|d| d.SetGPUThreadPriority(7)) {
            Ok(()) => println!("[gpu-priority] GPU thread priority 7: ok"),
            Err(e) => println!("[gpu-priority] GPU thread priority 7: {e}"),
        }
    }
}
