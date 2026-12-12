# Regenerates src/bindings_linux.rs (LP64) and src/bindings_windows.rs (LLP64) from the
# vendored MIT nv-codec-headers. Requires bindgen-cli and libclang.
$ErrorActionPreference = 'Stop'
$here = Split-Path -Parent $MyInvocation.MyCommand.Path
$inc = Resolve-Path "$here\..\..\third_party\nv-codec-headers\include"
if (-not $env:LIBCLANG_PATH) {
    $env:LIBCLANG_PATH = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\2022\BuildTools\VC\Tools\Llvm\x64\bin"
}
$clangBuiltinInc = Get-ChildItem (Join-Path (Split-Path $env:LIBCLANG_PATH -Parent) 'lib\clang\*\include') -Directory |
    Select-Object -First 1 -ExpandProperty FullName

$commonArgs = @(
    "$here\wrapper.h",
    '--allowlist-type', '(CU|cu|cuda|tcu|PFNVID).*',
    '--allowlist-var', '(CU|CUDA|cuvid).*',
    '--default-enum-style', 'newtype',
    '--no-layout-tests',
    '--no-doc-comments',
    '--raw-line', '#![allow(non_upper_case_globals, non_camel_case_types, non_snake_case, dead_code, clippy::all)]'
)

Write-Host "generating Linux x86_64 bindings..."
bindgen @commonArgs --output "$here\src\bindings_linux.rs" -- --target=x86_64-unknown-linux-gnu "-isystem$clangBuiltinInc" "-I$inc"
if ($LASTEXITCODE -ne 0) { throw "bindgen linux failed" }

Write-Host "generating Windows x86_64 bindings..."
bindgen @commonArgs --output "$here\src\bindings_windows.rs" -- --target=x86_64-pc-windows-msvc -D_WIN32 -D_WIN64 "-I$inc"
if ($LASTEXITCODE -ne 0) { throw "bindgen windows failed" }

Write-Host "done"
