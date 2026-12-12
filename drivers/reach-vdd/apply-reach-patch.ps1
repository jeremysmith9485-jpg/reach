# Applies Reach's changes on top of the vendored upstream Driver.cpp (idempotent).
# Kept as a script so the delta stays reviewable and re-appliable when syncing upstream.
$ErrorActionPreference = 'Stop'
$f = Join-Path (Split-Path -Parent $MyInvocation.MyCommand.Path) 'src\Driver.cpp'
$c = [IO.File]::ReadAllText($f)
if ($c.Contains('REACH-PATCH v2')) { Write-Host 'already patched'; return }
$nl = if ($c.Contains("`r`n")) { "`r`n" } else { "`n" }

function Insert-After([string]$anchor, [string]$text) {
    $i = $script:c.IndexOf($anchor)
    if ($i -lt 0) { throw "anchor not found: $anchor" }
    $i += $anchor.Length
    $script:c = $script:c.Insert($i, $text)
}
function Insert-Before([string]$anchor, [string]$text) {
    $i = $script:c.IndexOf($anchor)
    if ($i -lt 0) { throw "anchor not found: $anchor" }
    $script:c = $script:c.Insert($i, $text)
}
function Replace-Exact([string]$old, [string]$new) {
    $i = $script:c.IndexOf($old)
    if ($i -lt 0) { throw "anchor not found for replace: $old" }
    $script:c = $script:c.Remove($i, $old.Length).Insert($i, $new)
}

# 0. Fix upstream dispinfo() bug: used (v+4)*(v+4) instead of (h+4)*(v+4) in 32-bit, which
# capped 4K@60's monitor-mode pixel clock at 281 MHz and caused Windows to prune 3440x1440@60 (297 MHz).
$oldDispinfo = @'
constexpr DISPLAYCONFIG_VIDEO_SIGNAL_INFO dispinfo(UINT32 h, UINT32 v, UINT32 rn, UINT32 rd) {
	const UINT32 clock_rate = rn * (v + 4) * (v + 4) / rd + 1000;
	return {
	  clock_rate,                                      // pixel clock rate [Hz]
	{ clock_rate, v + 4 },                         // fractional horizontal refresh rate [Hz]
	{ clock_rate, (v + 4) * (v + 4) },          // fractional vertical refresh rate [Hz]
	{ h, v },                                    // (horizontal, vertical) active pixel resolution
	{ h + 4, v + 4 },                         // (horizontal, vertical) total pixel resolution
	{ { 255, 0 }},                                   // video standard and vsync divider
	DISPLAYCONFIG_SCANLINE_ORDERING_PROGRESSIVE
	};
}
'@ -replace "`r?`n", $nl
$newDispinfo = @'
constexpr DISPLAYCONFIG_VIDEO_SIGNAL_INFO dispinfo(UINT32 h, UINT32 v, UINT32 rn, UINT32 rd) {
	const UINT64 clock_rate = (static_cast<UINT64>(rn) * (h + 4) * (v + 4)) / rd + 1000;
	return {
	  clock_rate,                                      // pixel clock rate [Hz]
	  { rn * (v + 4), rd },                            // fractional horizontal refresh rate [Hz]
	  { rn, rd },                                      // fractional vertical refresh rate [Hz]
	  { h, v },                                        // (horizontal, vertical) active pixel resolution
	  { h + 4, v + 4 },                                // (horizontal, vertical) total pixel resolution
	  { { 255, 0 }},                                   // video standard and vsync divider
	  DISPLAYCONFIG_SCANLINE_ORDERING_PROGRESSIVE
	};
}
'@ -replace "`r?`n", $nl
Replace-Exact $oldDispinfo $newDispinfo

# 1. Registry of live monitors + forward declarations.
Insert-After 'vector< DISPLAYCONFIG_VIDEO_SIGNAL_INFO> s_KnownMonitorModes2;' (@"

// REACH-PATCH v2: registry of live monitors so pipe commands can change their modes at runtime.
std::mutex g_ReachMonitorsMutex;
std::vector<IDDCX_MONITOR> g_ReachMonitors;
void CreateTargetMode(IDDCX_TARGET_MODE& Mode, UINT Width, UINT Height, UINT VSyncNum, UINT VSyncDen);
void CreateTargetMode2(IDDCX_TARGET_MODE2& Mode, UINT Width, UINT Height, UINT VSyncNum, UINT VSyncDen);
"@ -replace "`r?`n", $nl)

# 2. Register monitors on arrival, unregister on cleanup.
Insert-After 'm_Monitor = created.MonitorObject;' (@"

			{
				std::lock_guard<std::mutex> reachLock(g_ReachMonitorsMutex); // REACH
				g_ReachMonitors.push_back(created.MonitorObject);
			}
"@ -replace "`r?`n", $nl)
Insert-After 'auto* context = WdfObjectGet_IndirectDeviceContextWrapper(object);' (@"

		{
			std::lock_guard<std::mutex> reachLock(g_ReachMonitorsMutex); // REACH
			auto monitor = reinterpret_cast<IDDCX_MONITOR>(object);
			g_ReachMonitors.erase(std::remove(g_ReachMonitors.begin(), g_ReachMonitors.end(), monitor), g_ReachMonitors.end());
		}
"@ -replace "`r?`n", $nl)

# 3. Runtime mode switch.
Insert-Before 'void HandleClient(HANDLE hPipe) {' (@"
// REACH: make WxH@Hz the preferred mode of every live monitor without reloading the driver.
// The caller (Reach host) then applies it with SetDisplayConfig/ChangeDisplaySettingsEx.
std::string ReachSetMode(UINT width, UINT height, UINT hz)
{
	if (width < 640 || height < 480 || width > 7680 || height > 4320 || (width & 1) || (height & 1) || hz < 24 || hz > 500) {
		return "ERROR SETMODE_INVALID";
	}
	vector<tuple<int, int, int, int>> candidates;
	candidates.emplace_back(static_cast<int>(width), static_cast<int>(height), static_cast<int>(hz), 1);
	for (const auto& m : monitorModes) {
		candidates.push_back(m);
	}
	SetMonitorModes(candidates); // new mode first (preferred); dedupes and caps the list

	std::lock_guard<std::mutex> lock(g_ReachMonitorsMutex);
	if (g_ReachMonitors.empty()) {
		return "ERROR SETMODE_NO_MONITOR";
	}
	const bool v2 = IDD_IS_FIELD_AVAILABLE(IDD_CX_CLIENT_CONFIG, EvtIddCxAdapterQueryTargetInfo);
	for (auto monitor : g_ReachMonitors) {
		NTSTATUS status;
		if (v2) {
			std::vector<IDDCX_TARGET_MODE2> modes(monitorModes.size());
			for (size_t i = 0; i < monitorModes.size(); ++i) {
				CreateTargetMode2(modes[i], std::get<0>(monitorModes[i]), std::get<1>(monitorModes[i]), std::get<2>(monitorModes[i]), std::get<3>(monitorModes[i]));
			}
			IDARG_IN_UPDATEMODES2 in{};
			in.Reason = IDDCX_UPDATE_REASON_OTHER;
			in.TargetModeCount = static_cast<UINT>(modes.size());
			in.pTargetModes = modes.data();
			status = IddCxMonitorUpdateModes2(monitor, &in);
		}
		else {
			std::vector<IDDCX_TARGET_MODE> modes(monitorModes.size());
			for (size_t i = 0; i < monitorModes.size(); ++i) {
				CreateTargetMode(modes[i], std::get<0>(monitorModes[i]), std::get<1>(monitorModes[i]), std::get<2>(monitorModes[i]), std::get<3>(monitorModes[i]));
			}
			IDARG_IN_UPDATEMODES in{};
			in.Reason = IDDCX_UPDATE_REASON_OTHER;
			in.TargetModeCount = static_cast<UINT>(modes.size());
			in.pTargetModes = modes.data();
			status = IddCxMonitorUpdateModes(monitor, &in);
		}
		if (!NT_SUCCESS(status)) {
			return "ERROR SETMODE_UPDATE " + std::to_string(status);
		}
	}
	return "OK SETMODE " + std::to_string(width) + " " + std::to_string(height) + " " + std::to_string(hz) +
		" modes=" + std::to_string(monitorModes.size()) + (v2 ? " v2" : " v1");
}

"@ -replace "`r?`n", $nl)

# 4. Pipe command: SETMODE <width> <height> [hz] (allowed for normal non-elevated Reach.exe sessions).
Insert-Before 'else if (wcsncmp(buffer, L"PING", 4) == 0) {' (@"
else if (wcsncmp(buffer, L"SETMODE ", 8) == 0) { // REACH
			UINT w = 0, h = 0, hz = 60;
			if (swscanf_s(buffer + 8, L"%u %u %u", &w, &h, &hz) < 2) {
				SendToPipe("ERROR SETMODE_PARSE");
			}
			else {
				SendToPipe(ReachSetMode(w, h, hz));
			}
		}
		
"@ -replace "`r?`n", $nl)

[IO.File]::WriteAllText($f, $c)
Write-Host 'patched'
