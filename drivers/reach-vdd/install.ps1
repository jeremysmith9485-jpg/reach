#Requires -RunAsAdministrator
# Installs or updates the test-signed ReachVDD v2 driver and ensures Root\ReachVDD exists.
# Works from:
#   - drivers/reach-vdd/ (using ./out/ or ./prebuilt/)
#   - C:\Program Files\Reach\driver\ (MSI install, flat layout)
#   - dist/driver/ (portable zip layout, flat layout)
# Uses devcon.exe when available, or falls back to built-in Windows pnputil.exe + SetupAPI/NewDev.
$ErrorActionPreference = 'Stop'
$here = Split-Path -Parent $MyInvocation.MyCommand.Path
if (Test-Path "$here\out\ReachVDD.inf") {
    $out = "$here\out"
} elseif (Test-Path "$here\prebuilt\ReachVDD.inf") {
    $out = "$here\prebuilt"
} else {
    $out = $here
}
foreach ($f in 'ReachVDD.inf', 'ReachVDD.dll', 'reachvdd.cat', 'ReachTestCert.cer') {
    if (-not (Test-Path "$out\$f")) { throw "missing $out\$f - reinstall Reach or run build.ps1 -Sign first" }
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

function Register-ReachVddRootDevice {
    param([Parameter(Mandatory = $true)][string]$InfPath)
    if (-not ([System.Management.Automation.PSTypeName]'ReachVddNativeInstaller').Type) {
        Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;

public static class ReachVddNativeInstaller {
    private static readonly Guid DISPLAY_CLASS_GUID = new Guid("4d36e968-e325-11ce-bfc1-08002be10318");
    private const uint SPDRP_HARDWAREID = 0x00000001;
    private const uint DIF_REGISTERDEVICE = 0x00000019;
    private const uint INSTALLFLAG_FORCE = 0x00000001;

    [StructLayout(LayoutKind.Sequential)]
    private struct SP_DEVINFO_DATA {
        public uint cbSize;
        public Guid ClassGuid;
        public uint DevInst;
        public IntPtr Reserved;
    }

    [DllImport("setupapi.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern IntPtr SetupDiCreateDeviceInfoList(ref Guid classGuid, IntPtr hwndParent);

    [DllImport("setupapi.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern bool SetupDiCreateDeviceInfoW(
        IntPtr deviceInfoSet,
        string deviceName,
        ref Guid classGuid,
        string deviceDescription,
        IntPtr hwndParent,
        uint creationFlags,
        ref SP_DEVINFO_DATA deviceInfoData);

    [DllImport("setupapi.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern bool SetupDiSetDeviceRegistryPropertyW(
        IntPtr deviceInfoSet,
        ref SP_DEVINFO_DATA deviceInfoData,
        uint property,
        byte[] propertyBuffer,
        uint propertyBufferSize);

    [DllImport("setupapi.dll", SetLastError = true)]
    private static extern bool SetupDiCallClassInstaller(
        uint installFunction,
        IntPtr deviceInfoSet,
        ref SP_DEVINFO_DATA deviceInfoData);

    [DllImport("setupapi.dll", SetLastError = true)]
    private static extern bool SetupDiDestroyDeviceInfoList(IntPtr deviceInfoSet);

    [DllImport("newdev.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern bool UpdateDriverForPlugAndPlayDevicesW(
        IntPtr hwndParent,
        string hardwareId,
        string fullInfPath,
        uint installFlags,
        out bool rebootRequired);

    public static bool InstallRootDevice(string infPath) {
        Guid cls = DISPLAY_CLASS_GUID;
        IntPtr set = SetupDiCreateDeviceInfoList(ref cls, IntPtr.Zero);
        if (set == new IntPtr(-1)) {
            throw new System.ComponentModel.Win32Exception(Marshal.GetLastWin32Error(), "SetupDiCreateDeviceInfoList failed");
        }
        try {
            SP_DEVINFO_DATA data = new SP_DEVINFO_DATA();
            data.cbSize = (uint)Marshal.SizeOf(typeof(SP_DEVINFO_DATA));
            if (!SetupDiCreateDeviceInfoW(set, "DISPLAY", ref cls, "Reach Virtual Display", IntPtr.Zero, 1, ref data)) {
                throw new System.ComponentModel.Win32Exception(Marshal.GetLastWin32Error(), "SetupDiCreateDeviceInfoW failed");
            }
            string multiSz = "Root\\ReachVDD\0\0";
            byte[] hwId = System.Text.Encoding.Unicode.GetBytes(multiSz);
            if (!SetupDiSetDeviceRegistryPropertyW(set, ref data, SPDRP_HARDWAREID, hwId, (uint)hwId.Length)) {
                throw new System.ComponentModel.Win32Exception(Marshal.GetLastWin32Error(), "SetupDiSetDeviceRegistryPropertyW failed");
            }
            if (!SetupDiCallClassInstaller(DIF_REGISTERDEVICE, set, ref data)) {
                throw new System.ComponentModel.Win32Exception(Marshal.GetLastWin32Error(), "SetupDiCallClassInstaller failed");
            }
            bool reboot = false;
            if (!UpdateDriverForPlugAndPlayDevicesW(IntPtr.Zero, "Root\\ReachVDD", infPath, INSTALLFLAG_FORCE, out reboot)) {
                throw new System.ComponentModel.Win32Exception(Marshal.GetLastWin32Error(), "UpdateDriverForPlugAndPlayDevicesW failed");
            }
            return reboot;
        } finally {
            SetupDiDestroyDeviceInfoList(set);
        }
    }
}
"@
    }
    return [ReachVddNativeInstaller]::InstallRootDevice((Resolve-Path $InfPath).Path)
}

Write-Host "1/4 trusting test certificate"
Import-Certificate -FilePath "$out\ReachTestCert.cer" -CertStoreLocation Cert:\LocalMachine\Root | Out-Null
Import-Certificate -FilePath "$out\ReachTestCert.cer" -CertStoreLocation Cert:\LocalMachine\TrustedPublisher | Out-Null

Write-Host "2/4 driver settings -> C:\VirtualDisplayDriver\vdd_settings.xml"
New-Item -ItemType Directory -Force C:\VirtualDisplayDriver | Out-Null
Copy-Item "$here\vdd_settings.xml" C:\VirtualDisplayDriver\vdd_settings.xml -Force

$infFull = (Resolve-Path "$out\ReachVDD.inf").Path
$existing = Get-PnpDevice -FriendlyName "Reach Virtual Display" -ErrorAction SilentlyContinue
if ($existing) {
    Write-Host "3/4 updating existing Root\ReachVDD driver package (no duplicate display)"
    if ($devcon) {
        & $devcon update $infFull "Root\ReachVDD"
        if ($LASTEXITCODE -ne 0) { throw "devcon update failed ($LASTEXITCODE)" }
    } else {
        Write-Host "    (using built-in Windows pnputil.exe)"
        & pnputil.exe /add-driver $infFull /install
        if ($LASTEXITCODE -ne 0 -and $LASTEXITCODE -ne 259 -and $LASTEXITCODE -ne 3010) {
            throw "pnputil /add-driver /install failed ($LASTEXITCODE)"
        }
        foreach ($dev in $existing) {
            try {
                Disable-PnpDevice -InstanceId $dev.InstanceId -Confirm:$false -ErrorAction SilentlyContinue
                Start-Sleep -Milliseconds 300
                Enable-PnpDevice -InstanceId $dev.InstanceId -Confirm:$false -ErrorAction SilentlyContinue
            } catch {
                Write-Warning "Could not cycle device $($dev.InstanceId): $_"
            }
        }
    }
} else {
    Write-Host "3/4 installing driver package + creating Root\ReachVDD device"
    if ($devcon) {
        & $devcon install $infFull "Root\ReachVDD"
        if ($LASTEXITCODE -ne 0) { throw "devcon install failed ($LASTEXITCODE)" }
    } else {
        Write-Host "    (using built-in Windows pnputil.exe + SetupAPI)"
        & pnputil.exe /add-driver $infFull
        if ($LASTEXITCODE -ne 0 -and $LASTEXITCODE -ne 259 -and $LASTEXITCODE -ne 3010) {
            throw "pnputil /add-driver failed ($LASTEXITCODE)"
        }
        $reboot = Register-ReachVddRootDevice -InfPath $infFull
        if ($reboot) {
            Write-Host "    NOTE: Windows requested a reboot to finish activating ReachVDD."
        }
    }
}

Write-Host "4/4 status"
if ($devcon) {
    & $devcon status "Root\ReachVDD"
}
Get-PnpDevice -FriendlyName "Reach Virtual Display" -ErrorAction SilentlyContinue |
    Format-Table Status, Class, FriendlyName, InstanceId -AutoSize
Write-Host "`nIf Status is OK you should now see Reach Virtual Display in Settings > Display."
Write-Host "You can close this window when done."
