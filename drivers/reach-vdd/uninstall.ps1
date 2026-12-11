#Requires -RunAsAdministrator
# Removes the ReachVDD device, its driver package and (optionally) the test certificate.
param([switch]$KeepCert)
$here = Split-Path -Parent $MyInvocation.MyCommand.Path
$devcon = Get-ChildItem "${env:ProgramFiles(x86)}\Windows Kits\10\Tools\*\x64\devcon.exe" -ErrorAction SilentlyContinue |
    Sort-Object FullName -Descending | Select-Object -First 1 -ExpandProperty FullName
if ($devcon) { & $devcon remove "Root\ReachVDD" }

# Delete every published copy of ReachVDD.inf (oemNN.inf).
$drivers = pnputil /enum-drivers | Out-String
foreach ($block in ($drivers -split "(\r?\n){2,}")) {
    if ($block -match 'Original Name:\s+reachvdd\.inf' -and $block -match 'Published Name:\s+(oem\d+\.inf)') {
        Write-Host "removing driver package $($matches[1])"
        pnputil /delete-driver $matches[1] /uninstall /force | Out-Null
    }
}

if (-not $KeepCert) {
    Get-ChildItem Cert:\LocalMachine\Root, Cert:\LocalMachine\TrustedPublisher |
        Where-Object Subject -eq 'CN=Reach Test Driver Signing' | Remove-Item
    Write-Host "removed test certificate"
}
Write-Host "done"
