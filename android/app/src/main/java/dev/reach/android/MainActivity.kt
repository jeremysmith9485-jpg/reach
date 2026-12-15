package dev.reach.android

import android.content.Context
import android.content.Intent
import android.net.Uri
import android.net.wifi.WifiManager
import android.os.Build
import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Build
import androidx.compose.material.icons.filled.Cast
import androidx.compose.material.icons.filled.Computer
import androidx.compose.material.icons.filled.Settings
import androidx.compose.material3.Button
import androidx.compose.material3.Card
import androidx.compose.material3.CardDefaults
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.NavigationBar
import androidx.compose.material3.NavigationBarItem
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TopAppBar
import androidx.compose.material3.darkColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.layout.onSizeChanged
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import java.io.File
import uniffi.reach_android.CoreInfo
import uniffi.reach_android.DiscoveredHostInfo
import uniffi.reach_android.HostProbeInfo
import uniffi.reach_android.SavedHostInfo
import uniffi.reach_android.UpdateCheckInfo
import uniffi.reach_android.buildDiagnosticReport
import uniffi.reach_android.computeAndroidDisplayTarget
import uniffi.reach_android.discoverLanHosts
import uniffi.reach_android.getAndroidHostSnapshot
import uniffi.reach_android.initAndroidCore
import uniffi.reach_android.listSavedHosts
import uniffi.reach_android.logInfo
import uniffi.reach_android.probeHostStatus
import uniffi.reach_android.recentLogLines
import uniffi.reach_android.removeSavedHost
import uniffi.reach_android.saveHostFromTicket
import uniffi.reach_android.sendClipboardText
import uniffi.reach_android.sendSharedFileFromPath
import uniffi.reach_android.setDiagnosticSection
import uniffi.reach_android.setRelayUrl
import uniffi.reach_android.updateHostSettings

class MainActivity : ComponentActivity() {
    private val sharedUrisState = mutableStateOf<List<Uri>>(emptyList())
    private val sharedTextState = mutableStateOf<String?>(null)

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        enableEdgeToEdge()
        handleIncomingShareIntent(intent)
        setContent {
            MaterialTheme(
                colorScheme = darkColorScheme(
                    primary = Color(0xFF5CAEFF),
                    secondary = Color(0xFF4CD97B),
                    background = Color(0xFF0E1117),
                    surface = Color(0xFF161B24),
                    surfaceVariant = Color(0xFF1F2735),
                ),
            ) {
                Surface(modifier = Modifier.fillMaxSize()) {
                    ReachAndroidApp(
                        pendingSharedUris = sharedUrisState.value,
                        pendingSharedText = sharedTextState.value,
                        onClearShared = {
                            sharedUrisState.value = emptyList()
                            sharedTextState.value = null
                        },
                    )
                }
            }
        }
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        setIntent(intent)
        handleIncomingShareIntent(intent)
    }

    @Suppress("DEPRECATION")
    private fun handleIncomingShareIntent(intent: Intent?) {
        val i = intent ?: return
        when (i.action) {
            Intent.ACTION_SEND -> {
                val uri: Uri? = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                    i.getParcelableExtra(Intent.EXTRA_STREAM, Uri::class.java)
                } else {
                    i.getParcelableExtra(Intent.EXTRA_STREAM)
                }
                if (uri != null) {
                    sharedUrisState.value = listOf(uri)
                    sharedTextState.value = null
                } else {
                    val txt = i.getStringExtra(Intent.EXTRA_TEXT)
                    if (!txt.isNullOrEmpty()) {
                        sharedUrisState.value = emptyList()
                        sharedTextState.value = txt
                    }
                }
            }
            Intent.ACTION_SEND_MULTIPLE -> {
                val uris: List<Uri> = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                    i.getParcelableArrayListExtra(Intent.EXTRA_STREAM, Uri::class.java).orEmpty()
                } else {
                    i.getParcelableArrayListExtra<Uri>(Intent.EXTRA_STREAM).orEmpty()
                }
                if (uris.isNotEmpty()) {
                    sharedUrisState.value = uris
                    sharedTextState.value = null
                }
            }
        }
    }
}

private enum class LauncherTab {
    Hosts,
    Host,
    Settings,
    Diagnostics,
}

@Suppress("DEPRECATION")
@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun ReachAndroidApp(
    pendingSharedUris: List<Uri> = emptyList(),
    pendingSharedText: String? = null,
    onClearShared: () -> Unit = {},
) {
    val context = LocalContext.current
    val scope = rememberCoroutineScope()

    var selectedTab by remember { mutableStateOf(LauncherTab.Hosts) }
    var coreInfo by remember { mutableStateOf<CoreInfo?>(null) }
    var deviceProbe by remember { mutableStateOf<AndroidDeviceProbe?>(null) }
    var statusBanner by remember { mutableStateOf("Initializing Rust core...") }
    var lastShareFile by remember { mutableStateOf<File?>(null) }

    var savedHosts by remember { mutableStateOf<List<SavedHostInfo>>(emptyList()) }
    var lanScanning by remember { mutableStateOf(false) }
    var lanHosts by remember { mutableStateOf<List<DiscoveredHostInfo>>(emptyList()) }
    var hostProbeResults by remember { mutableStateOf<Map<String, HostProbeInfo>>(emptyMap()) }

    var relayInput by remember { mutableStateOf("") }
    var logLines by remember { mutableStateOf<List<String>>(emptyList()) }

    var showQrScanner by remember { mutableStateOf(false) }
    var pairDialogCode by remember { mutableStateOf<String?>(null) }
    var editingHost by remember { mutableStateOf<SavedHostInfo?>(null) }
    var activeSession by remember { mutableStateOf<Pair<String, String>?>(null) }
    var updateInfo by remember { mutableStateOf<UpdateCheckInfo?>(null) }
    var updateBannerDismissed by remember { mutableStateOf(false) }
    var updateCheckStatus by remember { mutableStateOf("") }

    var previewW by remember { mutableIntStateOf(0) }
    var previewH by remember { mutableIntStateOf(0) }
    val densityDpi = context.resources.displayMetrics.densityDpi
    val refreshHz = remember(context) {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            context.display?.mode?.refreshRate ?: 60f
        } else {
            60f
        }
    }

    fun refreshStateFromRust() {
        savedHosts = listSavedHosts()
        logLines = recentLogLines(25u)
    }

    LaunchedEffect(Unit) {
        ShizukuInputBackend.init(context)
        withContext(Dispatchers.IO) {
            val deviceName = "${Build.MANUFACTURER} ${Build.MODEL}".trim()
            val info = initAndroidCore(context.filesDir.absolutePath, deviceName)
            val probe = AndroidDiagnostics.probeDevice(context)
            setDiagnosticSection("Android Device & MediaCodec", probe.formatDiagnosticSection())
            logInfo("Android diagnostics ready (${probe.displaySummary})")
            val hosts = listSavedHosts()
            coreInfo = info
            relayInput = info.customRelayUrl
            deviceProbe = probe
            savedHosts = hosts
            logLines = recentLogLines(25u)
            statusBanner = "Online (${info.shortId}) • ${hosts.size} saved host(s)"
        }
        UpdateChecker.checkLatest()
            .onSuccess { upd ->
                updateInfo = upd
                updateCheckStatus = if (upd.updateAvailable) {
                    "Update available: v${upd.latestVersion} (installed v${upd.currentVersion})"
                } else {
                    "Up to date (v${upd.currentVersion})"
                }
            }
            .onFailure {
                updateCheckStatus = "Offline / skipped update check"
            }
    }

    LaunchedEffect(pendingSharedUris, pendingSharedText, activeSession) {
        if (activeSession == null && AndroidHostService.isRunning && (pendingSharedUris.isNotEmpty() || !pendingSharedText.isNullOrEmpty())) {
            val hostSnap = withContext(Dispatchers.IO) { getAndroidHostSnapshot() }
            if (hostSnap.hosting && hostSnap.activePeerId.isNotEmpty()) {
                val uris = pendingSharedUris
                val txt = pendingSharedText
                withContext(Dispatchers.IO) {
                    var sent = 0
                    for (uri in uris) {
                        val tmp = LogExporter.copyUriToTempFile(context, uri).getOrNull() ?: continue
                        runCatching { sendSharedFileFromPath(tmp.absolutePath) }
                            .onSuccess { sent += 1 }
                    }
                    if (!txt.isNullOrEmpty()) {
                        runCatching { sendClipboardText(txt) }
                    }
                    if (sent > 0) {
                        withContext(Dispatchers.Main) {
                            statusBanner = "Sent $sent shared file(s) to ${hostSnap.activePeerName}"
                        }
                    } else if (!txt.isNullOrEmpty()) {
                        withContext(Dispatchers.Main) {
                            statusBanner = "Pushed shared text to ${hostSnap.activePeerName}"
                        }
                    }
                }
                onClearShared()
            }
        }
    }

    val supportedCodecs = remember(deviceProbe) {
        val list = mutableListOf<String>()
        deviceProbe?.decoders?.forEach { d ->
            if (d.decoders.isNotEmpty()) {
                when {
                    d.mimeLabel.contains("AV1") -> list.add("av1")
                    d.mimeLabel.contains("HEVC") -> list.add("hevc")
                    d.mimeLabel.contains("H.264") -> list.add("h264")
                }
            }
        }
        if (!list.contains("h264")) list.add("h264")
        list
    }

    // Active streaming / dynamic display resize screen
    activeSession?.let { (ticketCode, hostName) ->
        SessionScreen(
            ticketCode = ticketCode,
            hostName = hostName,
            supportedCodecs = supportedCodecs,
            pendingSharedUris = pendingSharedUris,
            pendingSharedText = pendingSharedText,
            onSharedConsumed = onClearShared,
            onPairRequested = { code ->
                activeSession = null
                pairDialogCode = code
            },
            onExportFeedback = { msg ->
                statusBanner = msg
                refreshStateFromRust()
            },
            onDisconnect = {
                activeSession = null
                refreshStateFromRust()
                statusBanner = "Disconnected from $hostName"
            },
        )
        return
    }

    if (showQrScanner) {
        QrScannerDialog(
            onScanned = { scanned ->
                showQrScanner = false
                pairDialogCode = scanned
                statusBanner = "Scanned host QR code"
            },
            onDismiss = { showQrScanner = false },
        )
    }

    pairDialogCode?.let { initial ->
        PairHostDialog(
            initialCode = initial,
            onOpenQr = {
                pairDialogCode = null
                showQrScanner = true
            },
            onPaired = { out ->
                pairDialogCode = null
                refreshStateFromRust()
                statusBanner = "Paired with ${out.hostName}"
            },
            onSavedOnly = {
                refreshStateFromRust()
            },
            onDismiss = { pairDialogCode = null },
        )
    }

    editingHost?.let { host ->
        HostSettingsDialog(
            host = host,
            onSave = { codec, bitrate, pres, audio, liveResize, targetFps, hdrEnabled ->
                scope.launch {
                    withContext(Dispatchers.IO) {
                        updateHostSettings(
                            host.endpointId,
                            codec,
                            bitrate.toUInt(),
                            pres,
                            audio,
                            liveResize,
                            targetFps.toUInt(),
                            hdrEnabled,
                        )
                    }
                    editingHost = null
                    refreshStateFromRust()
                    statusBanner = "Updated settings for ${host.name}"
                }
            },
            onForget = {
                scope.launch {
                    withContext(Dispatchers.IO) {
                        removeSavedHost(host.endpointId)
                    }
                    editingHost = null
                    refreshStateFromRust()
                    statusBanner = "Removed ${host.name}"
                }
            },
            onDismiss = { editingHost = null },
        )
    }

    Scaffold(
        modifier = Modifier.onSizeChanged { sz ->
            previewW = sz.width
            previewH = sz.height
        },
        topBar = {
            TopAppBar(
                title = {
                    Column {
                        Text("Reach", fontWeight = FontWeight.Bold)
                        Text(
                            text = statusBanner,
                            style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                    }
                },
                actions = {
                    Button(
                        onClick = {
                            scope.launch {
                                val out = withContext(Dispatchers.IO) {
                                    LogExporter.exportReport(context, buildDiagnosticReport())
                                }
                                out.onSuccess { exported ->
                                    lastShareFile = exported.shareFile
                                    statusBanner = "Exported logs to ${exported.displayPath}"
                                }.onFailure { err ->
                                    statusBanner = "Log export failed: ${err.message}"
                                }
                                refreshStateFromRust()
                            }
                        },
                        modifier = Modifier.padding(end = 6.dp),
                    ) {
                        Text("Export Logs")
                    }
                    if (lastShareFile != null) {
                        OutlinedButton(
                            onClick = { lastShareFile?.let { LogExporter.shareLogFile(context, it) } },
                            modifier = Modifier.padding(end = 8.dp),
                        ) {
                            Text("Share")
                        }
                    }
                },
            )
        },
        bottomBar = {
            NavigationBar {
                NavigationBarItem(
                    selected = selectedTab == LauncherTab.Hosts,
                    onClick = { selectedTab = LauncherTab.Hosts },
                    icon = { Icon(Icons.Default.Computer, contentDescription = "Hosts") },
                    label = { Text("Hosts") },
                )
                NavigationBarItem(
                    selected = selectedTab == LauncherTab.Host,
                    onClick = { selectedTab = LauncherTab.Host },
                    icon = { Icon(Icons.Default.Cast, contentDescription = "Host") },
                    label = { Text("Host") },
                )
                NavigationBarItem(
                    selected = selectedTab == LauncherTab.Settings,
                    onClick = { selectedTab = LauncherTab.Settings },
                    icon = { Icon(Icons.Default.Settings, contentDescription = "Settings") },
                    label = { Text("Settings") },
                )
                NavigationBarItem(
                    selected = selectedTab == LauncherTab.Diagnostics,
                    onClick = { selectedTab = LauncherTab.Diagnostics },
                    icon = { Icon(Icons.Default.Build, contentDescription = "Diagnostics") },
                    label = { Text("Diagnostics") },
                )
            }
        },
    ) { padding ->
        Column(
            modifier = Modifier
                .fillMaxSize()
                .padding(padding),
        ) {
            val availUpd = updateInfo
            if (!updateBannerDismissed && availUpd != null && availUpd.updateAvailable) {
                Card(
                    colors = CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.surfaceVariant),
                    modifier = Modifier
                        .fillMaxWidth()
                        .padding(horizontal = 12.dp, vertical = 6.dp),
                ) {
                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .padding(horizontal = 12.dp, vertical = 8.dp),
                        horizontalArrangement = Arrangement.SpaceBetween,
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        Column(modifier = Modifier.weight(1f)) {
                            Text(
                                "Reach v${availUpd.latestVersion} available",
                                fontWeight = FontWeight.Bold,
                                color = Color(0xFF4CD97B),
                                fontSize = 13.sp,
                            )
                            Text(
                                "Installed: v${availUpd.currentVersion}",
                                fontSize = 11.sp,
                                color = MaterialTheme.colorScheme.onSurfaceVariant,
                            )
                        }
                        Row(horizontalArrangement = Arrangement.spacedBy(4.dp)) {
                            Button(
                                onClick = {
                                    val url = availUpd.apkDownloadUrl.ifEmpty { availUpd.releaseUrl }
                                    runCatching {
                                        context.startActivity(Intent(Intent.ACTION_VIEW, Uri.parse(url)))
                                    }
                                },
                            ) {
                                Text("Download APK", fontSize = 11.sp)
                            }
                            TextButton(onClick = { updateBannerDismissed = true }) {
                                Text("Dismiss", fontSize = 11.sp)
                            }
                        }
                    }
                }
            }

            Box(
                modifier = Modifier
                    .fillMaxWidth()
                    .weight(1f),
            ) {
                when (selectedTab) {
                LauncherTab.Hosts -> HostsTab(
                    savedHosts = savedHosts,
                    lanScanning = lanScanning,
                    lanHosts = lanHosts,
                    hostProbeResults = hostProbeResults,
                    pendingSharedUris = pendingSharedUris,
                    pendingSharedText = pendingSharedText,
                    onDismissShared = onClearShared,
                    onScanQr = { showQrScanner = true },
                    onAddOrPair = { pairDialogCode = "" },
                    onScanLan = {
                        lanScanning = true
                        scope.launch {
                            val hosts = withContext(Dispatchers.IO) {
                                val wifi = context.applicationContext.getSystemService(Context.WIFI_SERVICE) as? WifiManager
                                val mlock = wifi?.createMulticastLock("reach-lan-scan")?.apply {
                                    setReferenceCounted(false)
                                    acquire()
                                }
                                try {
                                    discoverLanHosts(2500u)
                                } finally {
                                    mlock?.let { if (it.isHeld) it.release() }
                                }
                            }
                            lanHosts = hosts
                            lanScanning = false
                            statusBanner = "LAN scan found ${hosts.size} host(s)"
                            refreshStateFromRust()
                        }
                    },
                    onConnect = { code, name ->
                        activeSession = code to name
                    },
                    onPairCode = { code -> pairDialogCode = code },
                    onSaveTicket = { code ->
                        scope.launch {
                            withContext(Dispatchers.IO) { runCatching { saveHostFromTicket(code) } }
                                .onSuccess {
                                    refreshStateFromRust()
                                    statusBanner = "Saved ${it.name}"
                                }
                        }
                    },
                    onEditHost = { editingHost = it },
                    onProbeHost = { epId, code ->
                        scope.launch {
                            statusBanner = "Probing host over QUIC..."
                            val res = withContext(Dispatchers.IO) {
                                runCatching { probeHostStatus(code, 7000u) }
                            }
                            res.onSuccess { pr ->
                                hostProbeResults = hostProbeResults + (epId to pr)
                                statusBanner = "${pr.hostName}: ${pr.pathBadge} (%.1f ms)".format(pr.rttMs)
                            }.onFailure { err ->
                                statusBanner = "Probe failed: ${err.message}"
                            }
                            refreshStateFromRust()
                        }
                    },
                )

                LauncherTab.Host -> HostTab(
                    onStatusMessage = { msg -> statusBanner = msg },
                )

                LauncherTab.Settings -> SettingsTab(
                    coreInfo = coreInfo,
                    relayInput = relayInput,
                    onRelayInputChange = { relayInput = it },
                    onSaveRelay = {
                        scope.launch {
                            val res = withContext(Dispatchers.IO) {
                                runCatching { setRelayUrl(relayInput) }
                            }
                            res.onSuccess { saved ->
                                relayInput = saved
                                coreInfo = withContext(Dispatchers.IO) {
                                    initAndroidCore(
                                        context.filesDir.absolutePath,
                                        "${Build.MANUFACTURER} ${Build.MODEL}",
                                    )
                                }
                                statusBanner = if (saved.isEmpty()) "Reset to n0 Public Relays" else "Saved custom relay: $saved"
                            }.onFailure { err ->
                                statusBanner = "Invalid relay URL: ${err.message}"
                            }
                            refreshStateFromRust()
                        }
                    },
                    previewW = previewW,
                    previewH = previewH,
                    densityDpi = densityDpi,
                    refreshHz = refreshHz,
                )

                LauncherTab.Diagnostics -> DiagnosticsTab(
                    deviceProbe = deviceProbe,
                    logLines = logLines,
                    updateStatus = updateCheckStatus,
                    onCheckUpdates = {
                        scope.launch {
                            updateCheckStatus = "Checking for updates..."
                            UpdateChecker.checkLatest()
                                .onSuccess { upd ->
                                    updateInfo = upd
                                    updateBannerDismissed = false
                                    updateCheckStatus = if (upd.updateAvailable) {
                                        "Update available: v${upd.latestVersion}"
                                    } else {
                                        "Up to date (v${upd.currentVersion})"
                                    }
                                }
                                .onFailure { err ->
                                    updateCheckStatus = "Update check failed: ${err.message}"
                                }
                        }
                    },
                    onRefreshLogs = { refreshStateFromRust() },
                )
            }
            }
        }
    }
}

@Composable
private fun HostsTab(
    savedHosts: List<SavedHostInfo>,
    lanScanning: Boolean,
    lanHosts: List<DiscoveredHostInfo>,
    hostProbeResults: Map<String, HostProbeInfo>,
    pendingSharedUris: List<Uri>,
    pendingSharedText: String?,
    onDismissShared: () -> Unit,
    onScanQr: () -> Unit,
    onAddOrPair: () -> Unit,
    onScanLan: () -> Unit,
    onConnect: (String, String) -> Unit,
    onPairCode: (String) -> Unit,
    onSaveTicket: (String) -> Unit,
    onEditHost: (SavedHostInfo) -> Unit,
    onProbeHost: (String, String) -> Unit,
) {
    Column(
        modifier = Modifier
            .fillMaxSize()
            .verticalScroll(rememberScrollState())
            .padding(16.dp),
        verticalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        if (pendingSharedUris.isNotEmpty() || !pendingSharedText.isNullOrEmpty()) {
            SectionCard("Shared to Reach") {
                val shareDesc = if (pendingSharedUris.isNotEmpty()) {
                    "${pendingSharedUris.size} file(s) queued — tap a host below to connect & send directly to Inbox + CF_HDROP."
                } else {
                    "Shared text (${pendingSharedText!!.length} chars) queued — tap a host below to sync to clipboard."
                }
                Text(shareDesc, color = Color(0xFFDDE5F2), style = MaterialTheme.typography.bodySmall)
                Spacer(Modifier.height(8.dp))
                savedHosts.forEach { host ->
                    val lanMatch = lanHosts.find { it.endpointId == host.endpointId }
                    val liveTicket = lanMatch?.ticketCode ?: host.ticketCode
                    Button(
                        onClick = { onConnect(liveTicket, host.name) },
                        modifier = Modifier.fillMaxWidth().padding(vertical = 2.dp),
                    ) {
                        Text("Connect & Send to ${host.name}")
                    }
                }
                if (savedHosts.isEmpty() && lanHosts.isEmpty()) {
                    Text(
                        "Scan QR or Scan LAN first to pick a host.",
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                        style = MaterialTheme.typography.bodySmall,
                    )
                }
                Spacer(Modifier.height(4.dp))
                OutlinedButton(onClick = onDismissShared, modifier = Modifier.fillMaxWidth()) {
                    Text("Dismiss Shared Item")
                }
            }
        }
        Row(
            modifier = Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            Button(onClick = onScanQr, modifier = Modifier.weight(1f)) {
                Text("Scan QR")
            }
            OutlinedButton(onClick = onAddOrPair, modifier = Modifier.weight(1f)) {
                Text("Pair / Code")
            }
            OutlinedButton(enabled = !lanScanning, onClick = onScanLan, modifier = Modifier.weight(1f)) {
                Text(if (lanScanning) "Scanning..." else "Scan LAN")
            }
        }

        SectionCard("Saved Hosts (${savedHosts.size})") {
            if (savedHosts.isEmpty()) {
                Text(
                    "No saved hosts yet. Tap 'Scan QR' to scan Windows Reach.exe's pairing QR, or tap 'Scan LAN'.",
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            } else {
                savedHosts.forEach { host ->
                    val lanMatch = lanHosts.find { it.endpointId == host.endpointId }
                    val probe = hostProbeResults[host.endpointId]
                    val liveTicket = lanMatch?.ticketCode ?: host.ticketCode
                    Card(
                        colors = CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.surfaceVariant),
                        modifier = Modifier
                            .fillMaxWidth()
                            .padding(vertical = 4.dp),
                    ) {
                        Column(modifier = Modifier.padding(12.dp)) {
                            Row(
                                modifier = Modifier.fillMaxWidth(),
                                horizontalArrangement = Arrangement.SpaceBetween,
                                verticalAlignment = Alignment.CenterVertically,
                            ) {
                                Column(modifier = Modifier.weight(1f)) {
                                    Text(host.name, fontWeight = FontWeight.Bold)
                                    val pairTag = if (host.paired) "Paired" else "Not paired"
                                    val lanTag = if (lanMatch != null) " • LAN (${lanMatch.sourceIp})" else ""
                                    Text(
                                        "${host.shortId} • $pairTag$lanTag",
                                        style = MaterialTheme.typography.bodySmall,
                                    )
                                    val hzLabel = if (host.targetFps > 0u) "${host.targetFps}Hz" else "Auto Hz"
                                    val hdrLabel = if (host.hdrEnabled) " • HDR10" else ""
                                    Text(
                                        "${host.codecPref.uppercase()} • ${host.maxBitrateMbps} Mbps • $hzLabel$hdrLabel • ${if (host.presentationMode == "smooth") "Smooth" else "Low-Lat"} • Resize=${if (host.liveResize) "On" else "Off"}",
                                        style = MaterialTheme.typography.bodySmall,
                                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                                    )
                                    probe?.let { p ->
                                        Text(
                                            "${p.pathBadge} (%.1f ms) • Busy=${p.busyWithPeer}".format(p.rttMs),
                                            style = MaterialTheme.typography.bodySmall,
                                            color = Color(0xFF4CD97B),
                                        )
                                    }
                                }
                            }
                            Spacer(Modifier.height(8.dp))
                            Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                                Button(onClick = { onConnect(liveTicket, host.name) }) {
                                    Text("Connect")
                                }
                                OutlinedButton(onClick = { onEditHost(host) }) {
                                    Text("Settings")
                                }
                                OutlinedButton(onClick = { onProbeHost(host.endpointId, liveTicket) }) {
                                    Text("Probe")
                                }
                                if (!host.paired) {
                                    OutlinedButton(onClick = { onPairCode(liveTicket) }) {
                                        Text("Pair")
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        if (lanHosts.isNotEmpty()) {
            SectionCard("Nearby LAN Hosts (${lanHosts.size})") {
                lanHosts.forEach { host ->
                    Card(
                        colors = CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.surfaceVariant),
                        modifier = Modifier
                            .fillMaxWidth()
                            .padding(vertical = 4.dp),
                    ) {
                        Column(modifier = Modifier.padding(12.dp)) {
                            Text("${host.hostName} (${host.shortId})", fontWeight = FontWeight.Bold)
                            Text("LAN IP: ${host.sourceIp} (${host.addrCount} addr)", style = MaterialTheme.typography.bodySmall)
                            Spacer(Modifier.height(6.dp))
                            Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                                Button(onClick = { onConnect(host.ticketCode, host.hostName) }) {
                                    Text("Connect")
                                }
                                OutlinedButton(onClick = { onPairCode(host.ticketCode) }) {
                                    Text("Pair")
                                }
                                OutlinedButton(onClick = { onSaveTicket(host.ticketCode) }) {
                                    Text("Save")
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

@Composable
private fun SettingsTab(
    coreInfo: CoreInfo?,
    relayInput: String,
    onRelayInputChange: (String) -> Unit,
    onSaveRelay: () -> Unit,
    previewW: Int,
    previewH: Int,
    densityDpi: Int,
    refreshHz: Float,
) {
    Column(
        modifier = Modifier
            .fillMaxSize()
            .verticalScroll(rememberScrollState())
            .padding(16.dp),
        verticalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        SectionCard("Device Identity & Relay") {
            if (coreInfo == null) {
                Text("Loading Rust core...")
            } else {
                Text("Device: ${coreInfo.deviceName}", fontWeight = FontWeight.SemiBold)
                Text("Endpoint ID: ${coreInfo.shortId} (v${coreInfo.version}, sha ${coreInfo.gitSha})")
                SelectionContainer {
                    Text(
                        coreInfo.endpointId,
                        fontSize = 11.sp,
                        fontFamily = FontFamily.Monospace,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }
                Text("Paired: ${coreInfo.trustedHostCount} | Saved: ${coreInfo.savedHostCount}")
                Text("Relay: ${coreInfo.relayModeLabel}")
                Spacer(Modifier.height(8.dp))
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    OutlinedTextField(
                        value = relayInput,
                        onValueChange = onRelayInputChange,
                        label = { Text("Custom Relay URL (blank = n0 default)") },
                        singleLine = true,
                        modifier = Modifier.weight(1f),
                    )
                    Button(onClick = onSaveRelay) { Text("Save") }
                }
            }
        }

        SectionCard("Dynamic Display & DPI Preview") {
            val target = remember(previewW, previewH, densityDpi, refreshHz) {
                if (previewW > 0 && previewH > 0) {
                    computeAndroidDisplayTarget(previewW.toUInt(), previewH.toUInt(), densityDpi.toUInt(), refreshHz)
                } else {
                    null
                }
            }
            Text("Rotate, split-screen, or resize this window to verify automatic Windows virtual display scaling:")
            Spacer(Modifier.height(6.dp))
            if (target != null) {
                Text(
                    text = "Window: ${previewW}x${previewH} px @ $densityDpi dpi (%.1f Hz)\nTarget Windows Mode: ${target.width}x${target.height} @ ${target.scalePermille / 10u}% (${target.refreshMhz / 1000u} Hz)".format(refreshHz),
                    fontFamily = FontFamily.Monospace,
                    fontSize = 12.sp,
                    color = MaterialTheme.colorScheme.secondary,
                )
            }
        }
    }
}

@Composable
private fun DiagnosticsTab(
    deviceProbe: AndroidDeviceProbe?,
    logLines: List<String>,
    updateStatus: String,
    onCheckUpdates: () -> Unit,
    onRefreshLogs: () -> Unit,
) {
    Column(
        modifier = Modifier
            .fillMaxSize()
            .verticalScroll(rememberScrollState())
            .padding(16.dp),
        verticalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        SectionCard("App Updates") {
            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.SpaceBetween,
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Text(
                    text = updateStatus.ifEmpty { "Ready" },
                    fontSize = 12.sp,
                    modifier = Modifier.weight(1f),
                )
                OutlinedButton(onClick = onCheckUpdates) {
                    Text("Check Updates")
                }
            }
        }

        SectionCard("Hardware Video Decoders (MediaCodec)") {
            if (deviceProbe == null) {
                Text("Probing MediaCodec...")
            } else {
                Text("${deviceProbe.deviceTitle} • ${deviceProbe.osSummary}", fontWeight = FontWeight.SemiBold)
                Text("Display: ${deviceProbe.displaySummary}")
                Text("Host Input: ${deviceProbe.inputSummary}", fontSize = 12.sp)
                Spacer(Modifier.height(6.dp))
                deviceProbe.decoders.forEach { dec ->
                    val decList = if (dec.decoders.isEmpty()) "none (SW)" else dec.decoders.joinToString(", ")
                    Text(
                        "${dec.mimeLabel}: $decList\n  low_latency=${dec.lowLatencySupported} • ${dec.maxSummary}",
                        fontSize = 12.sp,
                        fontFamily = FontFamily.Monospace,
                        modifier = Modifier.padding(vertical = 2.dp),
                    )
                }
                if (deviceProbe.encoders.isNotEmpty()) {
                    Text(
                        "Hardware Encoders:",
                        fontWeight = FontWeight.Medium,
                        fontSize = 13.sp,
                        modifier = Modifier.padding(top = 6.dp, bottom = 2.dp),
                    )
                    deviceProbe.encoders.forEach { enc ->
                        val encList = if (enc.decoders.isEmpty()) "none (SW)" else enc.decoders.joinToString(", ")
                        Text(
                            "${enc.mimeLabel}: $encList\n  low_latency=${enc.lowLatencySupported} • ${enc.maxSummary}",
                            fontSize = 12.sp,
                            fontFamily = FontFamily.Monospace,
                            modifier = Modifier.padding(vertical = 2.dp),
                        )
                    }
                }
            }
        }

        SectionCard("Rust Core Log Tail (${logLines.size} lines)") {
            Row(modifier = Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.End) {
                OutlinedButton(onClick = onRefreshLogs) { Text("Refresh Logs") }
            }
            SelectionContainer {
                Text(
                    text = if (logLines.isEmpty()) "(no log lines yet)" else logLines.joinToString("\n"),
                    fontSize = 11.sp,
                    fontFamily = FontFamily.Monospace,
                    lineHeight = 14.sp,
                )
            }
        }
    }
}

@Composable
private fun SectionCard(
    title: String,
    content: @Composable () -> Unit,
) {
    Card(
        colors = CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.surface),
        modifier = Modifier.fillMaxWidth(),
    ) {
        Column(modifier = Modifier.padding(16.dp)) {
            Text(
                text = title,
                style = MaterialTheme.typography.titleMedium,
                fontWeight = FontWeight.Bold,
                color = MaterialTheme.colorScheme.primary,
            )
            Spacer(Modifier.height(8.dp))
            content()
        }
    }
}
