//! Raw FFI bindings to the AMD AMF C interface. See README.md.
#![cfg(windows)]

#[allow(clippy::all, unsafe_op_in_unsafe_fn)]
mod bindings;
pub use bindings::*;

pub mod props;

/// `AMF_MAKE_FULL_VERSION` from Version.h.
pub const fn make_full_version(major: u64, minor: u64, release: u64, build: u64) -> u64 {
    (major << 48) | (minor << 32) | (release << 16) | build
}

/// Version of the vendored headers (`AMF_FULL_VERSION`).
pub const AMF_FULL_VERSION: u64 = make_full_version(1, 5, 3, 0);

/// Runtime DLL shipped with the AMD driver.
pub const AMF_DLL_NAME: &str = "amfrt64.dll";
pub const AMF_INIT_FUNCTION_NAME: &[u8] = b"AMFInit\0";

const fn guid(
    data1: u32,
    data2: u16,
    data3: u16,
    d: [u8; 8],
) -> AMFGuid {
    AMFGuid {
        data1,
        data2,
        data3,
        data41: d[0],
        data42: d[1],
        data43: d[2],
        data44: d[3],
        data45: d[4],
        data46: d[5],
        data47: d[6],
        data48: d[7],
    }
}

/// Interface IDs (`AMF_DECLARE_IID` in the headers; bindgen cannot see them).
pub mod iid {
    use super::{guid, AMFGuid};
    pub const AMF_BUFFER: AMFGuid =
        guid(0xb04b7248, 0xb6f0, 0x4321, [0xb6, 0x91, 0xba, 0xa4, 0x74, 0x0f, 0x9f, 0xcb]);
    pub const AMF_CONTEXT: AMFGuid =
        guid(0xa76a13f0, 0xd80e, 0x4fcc, [0xb5, 0x08, 0x65, 0xd0, 0xb5, 0x2e, 0xd9, 0xee]);
    pub const AMF_DATA: AMFGuid =
        guid(0xa1159bf6, 0x9104, 0x4107, [0x8e, 0xaa, 0xc5, 0x3d, 0x5d, 0xba, 0xc5, 0x11]);
    pub const AMF_SURFACE: AMFGuid =
        guid(0x3075dbe3, 0x8718, 0x4cfa, [0x86, 0xfb, 0x21, 0x14, 0xc0, 0xa5, 0xa4, 0x51]);
    pub const AMF_COMPONENT: AMFGuid =
        guid(0x8b51e5e4, 0x455d, 0x4034, [0xa7, 0x46, 0xde, 0x1b, 0xed, 0xc3, 0xc4, 0x06]);
}
