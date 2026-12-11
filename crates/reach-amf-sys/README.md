# reach-amf-sys

Raw FFI bindings to the [AMD AMF](https://github.com/GPUOpen-LibrariesAndSDKs/AMF) C interface
(headers vendored in `third_party/amf`, MIT). Windows only; the runtime (`amfrt64.dll`) ships with
the AMD driver and is loaded dynamically at runtime.

`src/bindings.rs` is generated and committed so normal builds do not need libclang. Regenerate with:

```powershell
./crates/reach-amf-sys/regen.ps1
```

AMF property names are wide-string macros (`L"HevcUsage"`), which bindgen cannot emit; the ones
Reach uses are defined by hand in `src/props.rs`.
