# Regenerates src/bindings.rs from the vendored AMF headers. Requires bindgen-cli and libclang
# (VS Build Tools "C++ Clang tools" component).
$ErrorActionPreference = 'Stop'
$here = Split-Path -Parent $MyInvocation.MyCommand.Path
$inc = Resolve-Path "$here\..\..\third_party\amf\include"
if (-not $env:LIBCLANG_PATH) {
    $env:LIBCLANG_PATH = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\2022\BuildTools\VC\Tools\Llvm\x64\bin"
}
bindgen "$here\wrapper.h" `
    --output "$here\src\bindings.rs" `
    --allowlist-type 'AMF.*' `
    --allowlist-function 'AMF.*' `
    --allowlist-var 'AMF_.*' `
    --blocklist-var 'AMF_VIDEO_ENCODER_HEVC_NOMINAL_RANGE' `
    --default-enum-style newtype `
    --no-layout-tests `
    --no-doc-comments `
    --raw-line '#![allow(non_upper_case_globals, non_camel_case_types, non_snake_case, dead_code, clippy::all)]' `
    -- -x c "-I$inc" -DWIN32 -D_WIN64
if ($LASTEXITCODE -ne 0) { throw "bindgen failed" }
Write-Host "wrote $here\src\bindings.rs"
