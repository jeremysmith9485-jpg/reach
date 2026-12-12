#Requires -RunAsAdministrator
# Installs or updates the test-signed ReachVDD driver and ensures Root\ReachVDD exists.
# Works both from drivers/reach-vdd/ (using ./out/) and from dist/driver/ (flat layout).
$ErrorActionPreference = 'Stop'
$here = Split-Path -Parent $MyInvocation.MyCommand.Path
$out = if (Test-Path "$here\out\ReachVDD.inf") { "$here\out" } else { $here }
foreach ($f in 'ReachVDD.inf', 'ReachVDD.dll', 'reachvdd.cat', 'ReachTestCert.cer') {
    if (-not (Test-Path "$out\$f")) { throw "missing $out\$f – run build.ps1 -Sign first" }
}

$devcon = $null
if (Test-Path "$here\devcon.exe") {
    $devcon = "$here\devcon.exe"
}
if (-not $devcon) {
    $devcon = Get-ChildItem "${env:ProgramFiles(x86)}\Windows Kits\10\Tools\*\x64\devcon.exe" -ErrorAction SilentlyContinue |
        Sort-Object FullName -Descending | Select-Object -First 1 -ExpandProperty FullName
}
if (-not $devcon) {
    $devcon = Get-ChildItem "$here\..\..\third_party\winkits\microsoft.windows.wdk.x64\c\tools\*\x64\devcon.exe" -ErrorAction SilentlyContinue |
        Select-Object -First 1 -ExpandProperty FullName
}
if (-not $devcon) { throw "devcon.exe not found (install the WDK or copy devcon.exe beside install.ps1)" }

Write-Host "1/4 trusting test certificate"
Import-Certificate -FilePath "$out\ReachTestCert.cer" -CertStoreLocation Cert:\LocalMachine\Root | Out-Null
Import-Certificate -FilePath "$out\ReachTestCert.cer" -CertStoreLocation Cert:\LocalMachine\TrustedPublisher | Out-Null

Write-Host "2/4 driver settings -> C:\VirtualDisplayDriver\vdd_settings.xml"
New-Item -ItemType Directory -Force C:\VirtualDisplayDriver | Out-Null
Copy-Item "$here\vdd_settings.xml" C:\VirtualDisplayDriver\vdd_settings.xml -Force

$existing = Get-PnpDevice -FriendlyName "Reach Virtual Display" -ErrorAction SilentlyContinue
if ($existing) {
    Write-Host "3/4 updating existing Root\ReachVDD driver package (no duplicate display)"
    & $devcon update "$out\ReachVDD.inf" "Root\ReachVDD"
    if ($LASTEXITCODE -ne 0) { throw "devcon update failed ($LASTEXITCODE)" }
} else {
    Write-Host "3/4 installing driver package + creating Root\ReachVDD device"
    & $devcon install "$out\ReachVDD.inf" "Root\ReachVDD"
    if ($LASTEXITCODE -ne 0) { throw "devcon install failed ($LASTEXITCODE)" }
}

Write-Host "4/4 status"
& $devcon status "Root\ReachVDD"
Get-PnpDevice -FriendlyName "Reach Virtual Display" -ErrorAction SilentlyContinue |
    Format-Table Status, Class, FriendlyName, InstanceId -AutoSize
Write-Host "`nIf Status is OK you should now see Reach Virtual Display in Settings > Display."
Write-Host "You can close this window when done."
