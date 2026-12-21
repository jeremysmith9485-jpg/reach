param(
    [Parameter(Mandatory = $true)]
    [string]$Version,
    [Parameter(Mandatory = $true)]
    [string]$ReachExePath,
    [string]$OutMsiPath = "Reach-Windows-x64.msi"
)

$ErrorActionPreference = "Stop"
$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..\..")).Path
$StageDir = Join-Path ([System.IO.Path]::GetTempPath()) ("reach-wix-stage-" + [Guid]::NewGuid().ToString("N"))

try {
    New-Item -ItemType Directory -Force -Path (Join-Path $StageDir "driver") | Out-Null
    Copy-Item -Force $ReachExePath (Join-Path $StageDir "Reach.exe")
    Copy-Item -Force (Join-Path $RepoRoot "README.md") (Join-Path $StageDir "README.md")
    foreach ($f in @("install.ps1", "uninstall.ps1", "build.ps1", "vdd_settings.xml", "LICENSE")) {
        Copy-Item -Force (Join-Path $RepoRoot "drivers\reach-vdd\$f") (Join-Path $StageDir "driver\$f")
    }
    $VddBinDir = Join-Path $RepoRoot "drivers\reach-vdd\prebuilt"
    if (-not (Test-Path (Join-Path $VddBinDir "ReachVDD.inf"))) {
        $VddBinDir = Join-Path $RepoRoot "drivers\reach-vdd\out"
    }
    foreach ($f in @("ReachVDD.inf", "ReachVDD.dll", "reachvdd.cat", "ReachTestCert.cer")) {
        Copy-Item -Force (Join-Path $VddBinDir $f) (Join-Path $StageDir "driver\$f")
    }

    $WxsPath = Join-Path $PSScriptRoot "Reach.wxs"
    $MsiVersion = ($Version.TrimStart('v', 'V').Split('-')[0].Split('+')[0])

    $CertPfxPath = $null
    $SignTool = $null
    if ($env:WINDOWS_CERT_PFX_BASE64 -and $env:WINDOWS_CERT_PASSWORD) {
        $CertPfxPath = Join-Path $StageDir "codesign.pfx"
        [System.IO.File]::WriteAllBytes($CertPfxPath, [Convert]::FromBase64String($env:WINDOWS_CERT_PFX_BASE64))
        $SignTool = Get-ChildItem "C:\Program Files (x86)\Windows Kits\10\bin\*\x64\signtool.exe" -ErrorAction SilentlyContinue |
            Sort-Object FullName -Descending |
            Select-Object -First 1 -ExpandProperty FullName
        if ($SignTool) {
            Write-Host "Signing Reach.exe with Authenticode certificate..."
            & $SignTool sign /f $CertPfxPath /p $env:WINDOWS_CERT_PASSWORD /fd SHA256 /tr "http://timestamp.digicert.com" /td SHA256 (Join-Path $StageDir "Reach.exe")
            if ($LASTEXITCODE -ne 0) { throw "signtool Reach.exe failed" }
        } else {
            Write-Warning "signtool.exe not found; skipping Authenticode signature"
        }
    }

    Write-Host "Building $OutMsiPath (version $MsiVersion) via WiX..."
    wix build $WxsPath `
        -arch x64 `
        -d "ProductVersion=$MsiVersion" `
        -d "StageDir=$StageDir" `
        -o $OutMsiPath
    if ($LASTEXITCODE -ne 0) { throw "wix build failed" }

    if ($CertPfxPath -and $SignTool) {
        Write-Host "Signing $OutMsiPath..."
        & $SignTool sign /f $CertPfxPath /p $env:WINDOWS_CERT_PASSWORD /fd SHA256 /tr "http://timestamp.digicert.com" /td SHA256 $OutMsiPath
        if ($LASTEXITCODE -ne 0) { throw "signtool MSI failed" }
    }
} finally {
    if (Test-Path $StageDir) {
        Remove-Item -Recurse -Force $StageDir -ErrorAction SilentlyContinue
    }
}
