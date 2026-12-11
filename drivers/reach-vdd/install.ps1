#Requires -RunAsAdministrator
# Installs the test-signed ReachVDD driver and creates its root-enumerated device.
# Run from an *elevated* PowerShell after `./drivers/reach-vdd/build.ps1 -Sign`.
#
# Adds the self-signed "Reach Test Driver Signing" certificate to the machine's Root and
# TrustedPublisher stores (development only – remove with uninstall.ps1).
$ErrorActionPreference = 'Stop'
$here = Split-Path -Parent $MyInvocation.MyCommand.Path
$out = "$here\out"
foreach ($f in 'ReachVDD.inf', 'ReachVDD.dll', 'reachvdd.cat', 'ReachTestCert.cer') {
    if (-not (Test-Path "$out\$f")) { throw "missing $out\$f – run build.ps1 -Sign first" }
}

$devcon = Get-ChildItem "${env:ProgramFiles(x86)}\Windows Kits\10\Tools\*\x64\devcon.exe" -ErrorAction SilentlyContinue |
    Sort-Object FullName -Descending | Select-Object -First 1 -ExpandProperty FullName
if (-not $devcon) {
    $devcon = Get-ChildItem "$here\..\..\third_party\winkits\microsoft.windows.wdk.x64\c\tools\*\x64\devcon.exe" |
        Select-Object -First 1 -ExpandProperty FullName
}
if (-not $devcon) { throw "devcon.exe not found (install the WDK)" }

Write-Host "1/4 trusting test certificate"
Import-Certificate -FilePath "$out\ReachTestCert.cer" -CertStoreLocation Cert:\LocalMachine\Root | Out-Null
Import-Certificate -FilePath "$out\ReachTestCert.cer" -CertStoreLocation Cert:\LocalMachine\TrustedPublisher | Out-Null

Write-Host "2/4 driver settings -> C:\VirtualDisplayDriver\vdd_settings.xml"
New-Item -ItemType Directory -Force C:\VirtualDisplayDriver | Out-Null
Copy-Item "$here\vdd_settings.xml" C:\VirtualDisplayDriver\vdd_settings.xml -Force

Write-Host "3/4 installing driver package + creating Root\ReachVDD device"
& $devcon install "$out\ReachVDD.inf" "Root\ReachVDD"
if ($LASTEXITCODE -ne 0) { throw "devcon install failed ($LASTEXITCODE)" }

Write-Host "4/4 status"
& $devcon status "Root\ReachVDD"
Get-PnpDevice -FriendlyName "Reach Virtual Display" -ErrorAction SilentlyContinue |
    Format-Table Status, Class, FriendlyName, InstanceId -AutoSize
Write-Host "`nIf Status is OK you should now see an extra (virtual) monitor in Settings > Display."
Write-Host "Problem? Check 'Device Manager > Display adapters > Reach Virtual Display' for the error code."
