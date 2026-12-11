# Builds ReachVDD (fork of the MIT Virtual-Display-Driver) with plain cl/link – no WDK Visual
# Studio integration, ATL or Spectre libraries required. Optionally test-signs the package.
#
#   ./drivers/reach-vdd/build.ps1            # build dll + inf + cat into drivers/reach-vdd/out
#   ./drivers/reach-vdd/build.ps1 -Sign      # also create/use a self-signed test certificate
param([switch]$Sign, [string]$Config = "Release")
$ErrorActionPreference = 'Stop'
$here = Split-Path -Parent $MyInvocation.MyCommand.Path
$src = "$here\src"
$out = "$here\out"
New-Item -ItemType Directory -Force $out, "$out\obj" | Out-Null

# ---- toolchain environment (vcvars64) ----------------------------------------------------------
$vs = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\2022\BuildTools"
$vcvars = "$vs\VC\Auxiliary\Build\vcvars64.bat"
cmd /c "`"$vcvars`" >nul && set" | ForEach-Object {
    if ($_ -match '^([^=]+)=(.*)$') { Set-Item "env:$($matches[1])" $matches[2] }
}

$kit = "${env:ProgramFiles(x86)}\Windows Kits\10"   # installed WDK: tools (stampinf, inf2cat, signtool)
$sdk = "10.0.28000.0"
$umdf = "2.25"
$iddcx = "1.11"

# Headers/libs come from the SDK/WDK 28000 NuGet packages (IddCx 1.11), fetched on demand.
$kits = (Resolve-Path "$here\..\..\third_party").Path + "\winkits"
$kitVer = "10.0.28000.3231"
foreach ($p in 'microsoft.windows.wdk.x64', 'microsoft.windows.sdk.cpp', 'microsoft.windows.sdk.cpp.x64') {
    if (-not (Test-Path "$kits\$p")) {
        New-Item -ItemType Directory -Force $kits | Out-Null
        $pkg = "$kits\$p.$kitVer.nupkg"
        Write-Host "downloading $p $kitVer ..."
        $ProgressPreference = 'SilentlyContinue'
        Invoke-WebRequest "https://api.nuget.org/v3-flatcontainer/$p/$kitVer/$p.$kitVer.nupkg" -OutFile $pkg
        Add-Type -AssemblyName System.IO.Compression.FileSystem
        [IO.Compression.ZipFile]::ExtractToDirectory($pkg, "$kits\$p")
    }
}
$wdk = "$kits\microsoft.windows.wdk.x64\c"
$sdkInc = "$kits\microsoft.windows.sdk.cpp\c\Include\$sdk"
$sdkLib = "$kits\microsoft.windows.sdk.cpp.x64\c"

$inc = @(
    "$wdk\Include\wdf\umdf\$umdf",
    "$wdk\Include\$sdk\um\iddcx\$iddcx",
    "$wdk\Include\$sdk\um",
    "$wdk\Include\$sdk\shared",
    "$sdkInc\um",
    "$sdkInc\shared",
    "$sdkInc\ucrt",
    "$sdkInc\winrt",
    $src
) | ForEach-Object { "/I`"$_`"" }

$defs = @(
    "UNICODE", "_UNICODE", "_WINDOWS", "_USRDLL", "WIN32_LEAN_AND_MEAN",
    "_WIN32_WINNT=0x0A00", "WINVER=0x0A00", "NTDDI_VERSION=0x0A000010",
    "UMDF_VERSION_MAJOR=2", "UMDF_VERSION_MINOR=25", "UMDF_USING_NTSTATUS",
    "IDDCX_VERSION_MAJOR=1", "IDDCX_VERSION_MINOR=11",
    "IDDCX_MINIMUM_VERSION_REQUIRED=4"
) | ForEach-Object { "/D$_" }

$cflags = @("/nologo", "/c", "/std:c++17", "/EHsc", "/W3", "/MT", "/GS", "/Zi", "/permissive-",
            "/Zc:wchar_t", "/utf-8", "/Fo$out\obj\", "/Fd$out\obj\vc.pdb")
if ($Config -eq "Release") { $cflags += "/O2", "/DNDEBUG" } else { $cflags += "/Od", "/D_DEBUG" }

Write-Host "compiling Driver.cpp ..."
& cl.exe @cflags @defs @inc "$src\Driver.cpp"
if ($LASTEXITCODE -ne 0) { throw "compile failed" }

$libs = @(
    "$wdk\Lib\wdf\umdf\x64\$umdf\WdfDriverStubUm.lib",
    "$wdk\Lib\$sdk\um\x64\iddcx\$iddcx\IddCxStub.lib",
    "d3d11.lib", "d3d12.lib", "dxgi.lib", "avrt.lib", "xmllite.lib", "shlwapi.lib", "ole32.lib",
    "advapi32.lib", "user32.lib", "kernel32.lib", "setupapi.lib", "cfgmgr32.lib", "rpcrt4.lib", "ntdll.lib"
)
Write-Host "linking ReachVDD.dll ..."
& link.exe /nologo /DLL /OUT:"$out\ReachVDD.dll" /PDB:"$out\ReachVDD.pdb" /DEBUG /OPT:REF /OPT:ICF `
    /LIBPATH:"$sdkLib\um\x64" /LIBPATH:"$sdkLib\ucrt\x64" `
    "$out\obj\Driver.obj" @libs
if ($LASTEXITCODE -ne 0) { throw "link failed" }

# ---- INF + catalog ----------------------------------------------------------------------------
$bin = "$kit\bin\10.0.26100.0"
Copy-Item "$src\ReachVDD.inf" "$out\ReachVDD.inf" -Force
& "$bin\x86\stampinf.exe" -f "$out\ReachVDD.inf" -d * -a amd64 -v 0.0.1.0 -u "$umdf.0" -k 1.15
if ($LASTEXITCODE -ne 0) { throw "stampinf failed" }
& "$bin\x86\Inf2Cat.exe" /driver:"$out" /os:10_x64 /uselocaltime
if ($LASTEXITCODE -ne 0) { throw "inf2cat failed" }

if ($Sign) {
    $subject = "CN=Reach Test Driver Signing"
    $cert = Get-ChildItem Cert:\CurrentUser\My | Where-Object Subject -eq $subject | Select-Object -First 1
    if (-not $cert) {
        Write-Host "creating self-signed test certificate '$subject'"
        $cert = New-SelfSignedCertificate -Subject $subject -Type CodeSigningCert `
            -CertStoreLocation Cert:\CurrentUser\My -NotAfter (Get-Date).AddYears(5)
    }
    Export-Certificate -Cert $cert -FilePath "$out\ReachTestCert.cer" | Out-Null
    foreach ($f in "$out\ReachVDD.dll", "$out\reachvdd.cat") {
        & "$bin\x64\signtool.exe" sign /fd SHA256 /sha1 $cert.Thumbprint $f
        if ($LASTEXITCODE -ne 0) { throw "signtool failed on $f" }
    }
    Write-Host "signed. Install the cert (admin) with drivers/reach-vdd/install.ps1"
}
Write-Host "done -> $out"
