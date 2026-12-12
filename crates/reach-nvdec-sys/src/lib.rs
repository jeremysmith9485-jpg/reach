//! Runtime-loaded FFI types for NVIDIA CUDA Driver + NVDEC/CUVID.
//!
//! No library is linked at build time; symbols are resolved dynamically via `libloading`
//! from the host's NVIDIA driver (`libcuda.so.1` + `libnvcuvid.so.1` on Linux,
//! `nvcuda.dll` + `nvcuvid.dll` on Windows).

#![allow(clippy::all, unsafe_op_in_unsafe_fn)]

#[cfg(target_os = "linux")]
mod bindings_linux;
#[cfg(target_os = "linux")]
pub use bindings_linux::*;

#[cfg(windows)]
mod bindings_windows;
#[cfg(windows)]
pub use bindings_windows::*;

#[cfg(not(any(target_os = "linux", windows)))]
compile_error!("reach-nvdec-sys currently provides bindings for Linux and Windows x86_64");
