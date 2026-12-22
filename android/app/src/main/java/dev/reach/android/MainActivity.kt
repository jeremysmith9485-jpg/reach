package dev.reach.android

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.content.res.Configuration
import android.net.Uri
import android.net.wifi.WifiManager
import android.os.Build
import android.os.Bundle
import androidx.core.content.ContextCompat
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.rounded.AddLink
import androidx.compose.material.icons.rounded.AspectRatio
import androidx.compose.material.icons.rounded.CastConnected
import androidx.compose.material.icons.rounded.CheckCircle
import androidx.compose.material.icons.rounded.Contrast
import androidx.compose.material.icons.rounded.DarkMode
import androidx.compose.material.icons.rounded.DesktopWindows
import androidx.compose.material.icons.rounded.Download
import androidx.compose.material.icons.rounded.FileUpload
import androidx.compose.material.icons.rounded.FolderOpen
import androidx.compose.material.icons.rounded.Hub
import androidx.compose.material.icons.rounded.LightMode
import androidx.compose.material.icons.rounded.MonitorHeart
import androidx.compose.material.icons.rounded.NetworkCheck
import androidx.compose.material.icons.rounded.PlayArrow
import androidx.compose.material.icons.rounded.PowerSettingsNew
import androidx.compose.material.icons.rounded.QrCodeScanner
import androidx.compose.material.icons.rounded.Radar
import androidx.compose.material.icons.rounded.Refresh
import androidx.compose.material.icons.rounded.SaveAlt
import androidx.compose.material.icons.rounded.Share
import androidx.compose.material.icons.rounded.SportsEsports
import androidx.compose.material.icons.rounded.SystemUpdate
import androidx.compose.material.icons.rounded.TouchApp
import androidx.compose.material.icons.rounded.Tune
import androidx.compose.material.icons.rounded.VpnKey
import androidx.compose.material3.AssistChip
import androidx.compose.material3.Button
import androidx.compose.material3.AssistChip
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.FilterChip
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.NavigationBar
import androidx.compose.material3.NavigationBarItem
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Slider
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TopAppBar
import androidx.compose.material3.TopAppBarDefaults
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.layout.onSizeChanged
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import java.io.File
import kotlin.math.roundToInt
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
import uniffi.reach_android.setHostWolMacs
import uniffi.reach_android.setRelayUrl
import uniffi.reach_android.updateHostSettings
import uniffi.reach_android.wakeSavedHost

class MainActivity : ComponentActivity() {
    private val sharedUrisState = mutableStateOf<List<Uri>>(emptyList())
    private val sharedTextState = mutableStateOf<String?>(null)
    private val isInPipModeState = mutableStateOf(false)
    private val pipMuteToggleSeqState = mutableIntStateOf(0)
    private val pipDisconnectSeqState = mutableIntStateOf(0)
    private var pipAutoEnterAllowed = false
    private var pipChildActivitySuppressed = false
    private var pipParamsSpec = PipParamsSpec()

    private data class PipParamsSpec(
        val streaming: Boolean = false,
        val streamW: Int = 16,
        val streamH: Int = 9,
        val fallbackW: Int = 16,
        val fallbackH: Int = 9,
        val pipEnabled: Boolean = true,
        val audioMuted: Boolean = false,
    )

    private val pipActionReceiver = object : BroadcastReceiver() {
        override fun onReceive(context: Context?, intent: Intent?) {
            when (intent?.action) {
                ACTION_PIP_TOGGLE_MUTE -> pipMuteToggleSeqState.intValue += 1
                ACTION_PIP_DISCONNECT -> pipDisconnectSeqState.intValue += 1
            }
        }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        enableEdgeToEdge()
        handleIncomingShareIntent(intent)
        val filter = IntentFilter().apply {
            addAction(ACTION_PIP_TOGGLE_MUTE)
            addAction(ACTION_PIP_DISCONNECT)
        }
        ContextCompat.registerReceiver(this, pipActionReceiver, filter, ContextCompat.RECEIVER_NOT_EXPORTED)
        setContent {
            var themeMode by remember { mutableStateOf(ReachThemePrefs.loadThemeMode(this)) }
            ReachTheme(mode = themeMode) {
                Surface(
                    modifier = Modifier.fillMaxSize(),
                    color = MaterialTheme.colorScheme.background,
                ) {
                    ReachAndroidApp(
                        themeMode = themeMode,
                        onThemeModeChange = { next ->
                            themeMode = next
                            ReachThemePrefs.saveThemeMode(this, next)
                        },
                        pendingSharedUris = sharedUrisState.value,
                        pendingSharedText = sharedTextState.value,
                        onClearShared = {
                            sharedUrisState.value = emptyList()
                            sharedTextState.value = null
                        },
                        isInPipMode = isInPipModeState.value,
                        pipMuteToggleSeq = pipMuteToggleSeqState.intValue,
                        pipDisconnectSeq = pipDisconnectSeqState.intValue,
                        onUpdatePipState = { streaming, streamW, streamH, fallbackW, fallbackH, pipEnabled, audioMuted ->
                            pipParamsSpec = PipParamsSpec(
                                streaming = streaming,
                                streamW = streamW,
                                streamH = streamH,
                                fallbackW = fallbackW,
                                fallbackH = fallbackH,
                                pipEnabled = pipEnabled,
                                audioMuted = audioMuted,
                            )
                            refreshPipParams()
                        },
                        onRequestEnterPip = { enterPipNow() },
                        onSuppressAutoPip = { suppressed ->
                            pipChildActivitySuppressed = suppressed
                            refreshPipParams()
                        },
                    )
                }
            }
        }
    }

    override fun onDestroy() {
        runCatching { unregisterReceiver(pipActionReceiver) }
        super.onDestroy()
    }

    private fun refreshPipParams() {
        val spec = pipParamsSpec
        pipAutoEnterAllowed = shouldAutoEnterPip(
            hasActiveStreamingSession = spec.streaming,
            pipPrefEnabled = spec.pipEnabled,
            isLaunchingChildActivity = pipChildActivitySuppressed,
        )
        runCatching {
            val params = buildSessionPipParams(
                context = this,
                streamW = spec.streamW,
                streamH = spec.streamH,
                fallbackW = spec.fallbackW,
                fallbackH = spec.fallbackH,
                autoEnter = pipAutoEnterAllowed,
                audioMuted = spec.audioMuted,
            )
            setPictureInPictureParams(params)
        }
    }

    private fun enterPipNow(): Boolean {
        val spec = pipParamsSpec
        if (!spec.streaming) return false
        return runCatching {
            val params = buildSessionPipParams(
                context = this,
                streamW = spec.streamW,
                streamH = spec.streamH,
                fallbackW = spec.fallbackW,
                fallbackH = spec.fallbackH,
                autoEnter = false,
                audioMuted = spec.audioMuted,
            )
            enterPictureInPictureMode(params)
        }.getOrDefault(false)
    }

    override fun onUserLeaveHint() {
        super.onUserLeaveHint()
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.S && pipAutoEnterAllowed && !isInPictureInPictureMode) {
            enterPipNow()
        }
    }

    override fun onPictureInPictureModeChanged(
        isInPictureInPictureMode: Boolean,
        newConfig: Configuration,
    ) {
        super.onPictureInPictureModeChanged(isInPictureInPictureMode, newConfig)
        isInPipModeState.value = isInPictureInPictureMode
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

private data class ActiveSessionTarget(
    val ticketCode: String,
    val hostName: String,
    val launchAppId: String = "",
)

private enum class LauncherTab(val label: String) {
    Hosts("Hosts"),
    Host("Share Screen"),
    Settings("Settings"),
    Diagnostics("Diagnostics"),
}

@Suppress("DEPRECATION")
@OptIn(ExperimentalMaterial3Api::class, ExperimentalLayoutApi::class)
@Composable
fun ReachAndroidApp(
    themeMode: ReachThemeMode = ReachThemeMode.DARK,
    onThemeModeChange: (ReachThemeMode) -> Unit = {},
    pendingSharedUris: List<Uri> = emptyList(),
    pendingSharedText: String? = null,
    onClearShared: () -> Unit = {},
    isInPipMode: Boolean = false,
    pipMuteToggleSeq: Int = 0,
    pipDisconnectSeq: Int = 0,
    onUpdatePipState: (
        streaming: Boolean,
        streamW: Int,
        streamH: Int,
        fallbackW: Int,
        fallbackH: Int,
        pipEnabled: Boolean,
        audioMuted: Boolean,
    ) -> Unit = { _, _, _, _, _, _, _ -> },
    onRequestEnterPip: () -> Boolean = { false },
    onSuppressAutoPip: (Boolean) -> Unit = {},
) {
    val context = LocalContext.current
    val scope = rememberCoroutineScope()
    val ext = ReachColors

    var selectedTab by remember { mutableStateOf(LauncherTab.Hosts) }
    var coreInfo by remember { mutableStateOf<CoreInfo?>(null) }
    var deviceProbe by remember { mutableStateOf<AndroidDeviceProbe?>(null) }
    var statusBanner by remember { mutableStateOf("Initializing core...") }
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
    var activeSession by remember { mutableStateOf<ActiveSessionTarget?>(null) }
    var updateInfo by remember { mutableStateOf<UpdateCheckInfo?>(null) }
    var updateBannerDismissed by remember { mutableStateOf(false) }
    var updateCheckStatus by remember { mutableStateOf("") }
    var updateInstallState by remember { mutableStateOf<UpdateInstallState>(UpdateInstallState.Idle) }
    var wakingHostId by remember { mutableStateOf<String?>(null) }
    var wakingSecondsLeft by remember { mutableIntStateOf(0) }
    var wakingJob by remember { mutableStateOf<Job?>(null) }

    fun cancelWakeHost(message: String? = null) {
        wakingJob?.cancel()
        wakingJob = null
        wakingHostId = null
        wakingSecondsLeft = 0
        if (message != null) {
            statusBanner = message
        }
    }

    fun startWakeHost(host: SavedHostInfo, liveTicket: String) {
        wakingJob?.cancel()
        wakingHostId = host.endpointId
        wakingSecondsLeft = 45
        statusBanner = "Sending Wake-on-LAN to ${host.name}..."
        wakingJob = scope.launch {
            val sendRes = withContext(Dispatchers.IO) {
                runCatching { wakeSavedHost(host.endpointId) }
            }
            if (sendRes.isFailure) {
                val msg = sendRes.exceptionOrNull()?.message ?: "unknown error"
                wakingHostId = null
                wakingSecondsLeft = 0
                wakingJob = null
                statusBanner = "Wake-on-LAN failed for ${host.name}: $msg"
                return@launch
            }
            val startMs = System.currentTimeMillis()
            val deadlineMs = startMs + 45_000L
            var sentSecondBurst = false
            while (isActive) {
                val now = System.currentTimeMillis()
                val remSecs = ((deadlineMs - now) / 1000L).toInt().coerceAtLeast(0)
                wakingSecondsLeft = remSecs
                if (!sentSecondBurst && now - startMs >= 5_000L) {
                    sentSecondBurst = true
                    withContext(Dispatchers.IO) {
                        runCatching { wakeSavedHost(host.endpointId) }
                    }
                }
                val probe = withContext(Dispatchers.IO) {
                    runCatching { probeHostStatus(liveTicket, 3000u) }.getOrNull()
                }
                if (probe != null && probe.online) {
                    hostProbeResults = hostProbeResults + (host.endpointId to probe)
                    wakingHostId = null
                    wakingSecondsLeft = 0
                    wakingJob = null
                    statusBanner = "${host.name} is awake — connecting..."
                    activeSession = ActiveSessionTarget(liveTicket, host.name)
                    return@launch
                }
                if (System.currentTimeMillis() >= deadlineMs) {
                    break
                }
                delay(2_500L)
            }
            if (wakingHostId == host.endpointId) {
                wakingHostId = null
                wakingSecondsLeft = 0
                wakingJob = null
                statusBanner = "${host.name} did not respond within 45s (check BIOS/NIC Wake-on-LAN)"
            }
        }
    }

    fun installOrLaunchUpdate(upd: UpdateCheckInfo) {
        val ready = updateInstallState as? UpdateInstallState.ReadyToInstall
        if (ready != null && ready.apkFile.exists()) {
            UpdateChecker.launchApkInstaller(context, ready.apkFile)
                .onSuccess { launched ->
                    updateInstallState = if (launched) {
                        ready.copy(note = "Installer opened — tap Update to finish.")
                    } else {
                        ready.copy(note = "Enable 'Allow from this source' for Reach, then tap Install Now.")
                    }
                }
                .onFailure { err ->
                    updateInstallState = UpdateInstallState.Error(err.message ?: "Could not open installer")
                }
            return
        }
        if (updateInstallState is UpdateInstallState.Downloading ||
            updateInstallState is UpdateInstallState.Verifying
        ) {
            return
        }
        scope.launch {
            updateInstallState = UpdateInstallState.Downloading(0L, upd.apkSizeBytes.toLong())
            val res = UpdateChecker.downloadAndVerifyApk(context, upd) { dl, total ->
                updateInstallState = UpdateInstallState.Downloading(dl, total)
            }
            res.onSuccess { apkFile ->
                updateInstallState = UpdateInstallState.Verifying
                UpdateChecker.launchApkInstaller(context, apkFile)
                    .onSuccess { launched ->
                        updateInstallState = UpdateInstallState.ReadyToInstall(
                            apkFile = apkFile,
                            note = if (launched) {
                                "SHA-256 verified — installer opened."
                            } else {
                                "SHA-256 verified. Enable 'Allow from this source', then tap Install Now."
                            },
                        )
                    }
                    .onFailure { err ->
                        updateInstallState = UpdateInstallState.Error(err.message ?: "Could not launch installer")
                    }
            }.onFailure { err ->
                updateInstallState = UpdateInstallState.Error(err.message ?: "Update download failed")
            }
        }
    }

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
            statusBanner = "Online • ${info.shortId} • ${hosts.size} host(s)"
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

    activeSession?.let { target ->
        SessionScreen(
            ticketCode = target.ticketCode,
            hostName = target.hostName,
            initialLaunchAppId = target.launchAppId,
            supportedCodecs = supportedCodecs,
            pendingSharedUris = pendingSharedUris,
            pendingSharedText = pendingSharedText,
            onSharedConsumed = onClearShared,
            isInPipMode = isInPipMode,
            pipMuteToggleSeq = pipMuteToggleSeq,
            pipDisconnectSeq = pipDisconnectSeq,
            onUpdatePipState = onUpdatePipState,
            onRequestEnterPip = onRequestEnterPip,
            onSuppressAutoPip = onSuppressAutoPip,
            onPairRequested = { code ->
                activeSession = null
                onUpdatePipState(false, 16, 9, 16, 9, false, false)
                pairDialogCode = code
            },
            onExportFeedback = { msg ->
                statusBanner = msg
                refreshStateFromRust()
            },
            onDisconnect = {
                activeSession = null
                onUpdatePipState(false, 16, 9, 16, 9, false, false)
                refreshStateFromRust()
                statusBanner = "Disconnected from ${target.hostName}"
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
            onSave = { codec, bitrate, pres, audio, liveResize, targetFps, displayScalePct, hdrEnabled, wolMacsCsv ->
                scope.launch {
                    val macRes = withContext(Dispatchers.IO) {
                        updateHostSettings(
                            host.endpointId,
                            codec,
                            bitrate.toUInt(),
                            pres,
                            audio,
                            liveResize,
                            targetFps.toUInt(),
                            displayScalePct.toUInt(),
                            hdrEnabled,
                        )
                        runCatching { setHostWolMacs(host.endpointId, wolMacsCsv) }
                    }
                    editingHost = null
                    refreshStateFromRust()
                    statusBanner = macRes.fold(
                        onSuccess = { "Updated settings for ${host.name}" },
                        onFailure = { "Saved stream settings, but MAC error: ${it.message}" },
                    )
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
        containerColor = MaterialTheme.colorScheme.background,
        topBar = {
            Column {
                TopAppBar(
                    colors = TopAppBarDefaults.topAppBarColors(
                        containerColor = MaterialTheme.colorScheme.surface,
                        titleContentColor = MaterialTheme.colorScheme.onSurface,
                    ),
                    title = {
                        Row(
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.spacedBy(10.dp),
                        ) {
                            Box(
                                modifier = Modifier
                                    .size(34.dp)
                                    .clip(RoundedCornerShape(10.dp))
                                    .background(
                                        Brush.linearGradient(
                                            listOf(
                                                MaterialTheme.colorScheme.primary,
                                                MaterialTheme.colorScheme.secondary,
                                            ),
                                        ),
                                    ),
                                contentAlignment = Alignment.Center,
                            ) {
                                Text(
                                    "R",
                                    color = MaterialTheme.colorScheme.onPrimary,
                                    fontWeight = FontWeight.ExtraBold,
                                    fontSize = 18.sp,
                                )
                            }
                            Column(modifier = Modifier.weight(1f)) {
                                Row(
                                    verticalAlignment = Alignment.CenterVertically,
                                    horizontalArrangement = Arrangement.spacedBy(6.dp),
                                ) {
                                    Text(
                                        "Reach",
                                        style = MaterialTheme.typography.titleLarge,
                                    )
                                    val ver = coreInfo?.version ?: "0.12.0"
                                    Surface(
                                        shape = RoundedCornerShape(999.dp),
                                        color = MaterialTheme.colorScheme.surfaceVariant,
                                    ) {
                                        Text(
                                            text = "v$ver",
                                            style = MaterialTheme.typography.labelSmall,
                                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                                            modifier = Modifier.padding(horizontal = 7.dp, vertical = 2.dp),
                                        )
                                    }
                                }
                                Text(
                                    text = statusBanner,
                                    style = MaterialTheme.typography.bodySmall,
                                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                                    maxLines = 1,
                                    overflow = TextOverflow.Ellipsis,
                                    modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite },
                                )
                            }
                        }
                    },
                    actions = {
                        IconButton(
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
                            modifier = Modifier.size(48.dp),
                        ) {
                            Icon(
                                Icons.Rounded.SaveAlt,
                                contentDescription = "Export diagnostic logs",
                                tint = MaterialTheme.colorScheme.primary,
                            )
                        }
                        if (lastShareFile != null) {
                            IconButton(
                                onClick = { lastShareFile?.let { LogExporter.shareLogFile(context, it) } },
                                modifier = Modifier.size(48.dp),
                            ) {
                                Icon(
                                    Icons.Rounded.Share,
                                    contentDescription = "Share exported logs",
                                    tint = MaterialTheme.colorScheme.onSurface,
                                )
                            }
                        }
                    },
                )
                HorizontalDivider(color = ext.cardBorder, thickness = 1.dp)
            }
        },
        bottomBar = {
            Column {
                HorizontalDivider(color = ext.cardBorder, thickness = 1.dp)
                NavigationBar(
                    containerColor = MaterialTheme.colorScheme.surface,
                    tonalElevation = 0.dp,
                ) {
                    val items = listOf(
                        Triple(LauncherTab.Hosts, Icons.Rounded.DesktopWindows, "Hosts"),
                        Triple(LauncherTab.Host, Icons.Rounded.CastConnected, "Host"),
                        Triple(LauncherTab.Settings, Icons.Rounded.Tune, "Settings"),
                        Triple(LauncherTab.Diagnostics, Icons.Rounded.MonitorHeart, "Diagnostics"),
                    )
                    items.forEach { (tab, icon, label) ->
                        NavigationBarItem(
                            selected = selectedTab == tab,
                            onClick = { selectedTab = tab },
                            icon = { Icon(icon, contentDescription = null) },
                            label = { Text(label, maxLines = 1, overflow = TextOverflow.Ellipsis) },
                        )
                    }
                }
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
                Surface(
                    shape = MaterialTheme.shapes.medium,
                    color = ext.onlineContainer,
                    border = BorderStroke(1.dp, ext.online.copy(alpha = 0.5f)),
                    modifier = Modifier
                        .fillMaxWidth()
                        .padding(horizontal = 16.dp, vertical = 8.dp),
                ) {
                    Column(
                        modifier = Modifier
                            .fillMaxWidth()
                            .padding(horizontal = 14.dp, vertical = 10.dp),
                        verticalArrangement = Arrangement.spacedBy(8.dp),
                    ) {
                        Row(
                            modifier = Modifier.fillMaxWidth(),
                            horizontalArrangement = Arrangement.SpaceBetween,
                            verticalAlignment = Alignment.CenterVertically,
                        ) {
                            Column(modifier = Modifier.weight(1f).padding(end = 8.dp)) {
                                Text(
                                    "Reach v${availUpd.latestVersion} available",
                                    style = MaterialTheme.typography.titleSmall,
                                    color = ext.onOnlineContainer,
                                )
                                val sub = when (val st = updateInstallState) {
                                    is UpdateInstallState.Downloading -> {
                                        val dlMb = st.downloadedBytes / (1024.0 * 1024.0)
                                        val totMb = st.totalBytes / (1024.0 * 1024.0)
                                        if (st.totalBytes > 0L) {
                                            "Downloading APK: %.1f / %.1f MB".format(dlMb, totMb)
                                        } else {
                                            "Downloading APK: %.1f MB".format(dlMb)
                                        }
                                    }
                                    is UpdateInstallState.Verifying -> "Verifying SHA-256 signature..."
                                    is UpdateInstallState.ReadyToInstall -> st.note ?: "Ready to install"
                                    is UpdateInstallState.Error -> st.message
                                    UpdateInstallState.Idle -> "Installed: v${availUpd.currentVersion}"
                                }
                                Text(
                                    sub,
                                    style = MaterialTheme.typography.bodySmall,
                                    color = if (updateInstallState is UpdateInstallState.Error) {
                                        MaterialTheme.colorScheme.error
                                    } else {
                                        ext.onOnlineContainer.copy(alpha = 0.88f)
                                    },
                                )
                            }
                            val busyInstall = updateInstallState is UpdateInstallState.Downloading ||
                                updateInstallState is UpdateInstallState.Verifying
                            Row(horizontalArrangement = Arrangement.spacedBy(4.dp)) {
                                Button(
                                    enabled = !busyInstall,
                                    onClick = { installOrLaunchUpdate(availUpd) },
                                    modifier = Modifier.heightIn(min = 44.dp),
                                    contentPadding = PaddingValues(horizontal = 12.dp, vertical = 8.dp),
                                ) {
                                    Icon(Icons.Rounded.Download, contentDescription = null, modifier = Modifier.size(16.dp))
                                    Spacer(Modifier.width(4.dp))
                                    Text(
                                        when (updateInstallState) {
                                            is UpdateInstallState.ReadyToInstall -> "Install Now"
                                            is UpdateInstallState.Error -> "Retry"
                                            is UpdateInstallState.Downloading -> "Downloading..."
                                            is UpdateInstallState.Verifying -> "Verifying..."
                                            UpdateInstallState.Idle -> "Install Update"
                                        },
                                    )
                                }
                                TextButton(
                                    onClick = {
                                        val url = availUpd.apkDownloadUrl.ifEmpty { availUpd.releaseUrl }
                                        runCatching {
                                            context.startActivity(Intent(Intent.ACTION_VIEW, Uri.parse(url)))
                                        }
                                    },
                                    modifier = Modifier.heightIn(min = 44.dp),
                                ) {
                                    Text("Browser")
                                }
                                TextButton(
                                    onClick = { updateBannerDismissed = true },
                                    modifier = Modifier.heightIn(min = 44.dp),
                                ) {
                                    Text("Dismiss")
                                }
                            }
                        }
                        val dlState = updateInstallState
                        if (dlState is UpdateInstallState.Downloading) {
                            if (dlState.totalBytes > 0L) {
                                LinearProgressIndicator(
                                    progress = { (dlState.downloadedBytes.toFloat() / dlState.totalBytes.toFloat()).coerceIn(0f, 1f) },
                                    modifier = Modifier.fillMaxWidth(),
                                )
                            } else {
                                LinearProgressIndicator(modifier = Modifier.fillMaxWidth())
                            }
                        } else if (dlState is UpdateInstallState.Verifying) {
                            LinearProgressIndicator(modifier = Modifier.fillMaxWidth())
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
                        wakingHostId = wakingHostId,
                        wakingSecondsLeft = wakingSecondsLeft,
                        onWakeHost = { host, liveTicket -> startWakeHost(host, liveTicket) },
                        onCancelWake = { cancelWakeHost("Cancelled Wake-on-LAN") },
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
                        onConnect = { code, name, launchAppId ->
                            activeSession = ActiveSessionTarget(code, name, launchAppId)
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
                                    statusBanner = "${pr.hostName}: ${pr.pathBadge} (${"%.1f".format(pr.rttMs)} ms)"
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
                        themeMode = themeMode,
                        onThemeModeChange = onThemeModeChange,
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
                        updateInfo = updateInfo,
                        updateInstallState = updateInstallState,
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
                        onInstallUpdate = { upd ->
                            updateBannerDismissed = false
                            installOrLaunchUpdate(upd)
                        },
                        onRefreshLogs = { refreshStateFromRust() },
                    )
                }
            }
        }
    }
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun HostsTab(
    savedHosts: List<SavedHostInfo>,
    lanScanning: Boolean,
    lanHosts: List<DiscoveredHostInfo>,
    hostProbeResults: Map<String, HostProbeInfo>,
    wakingHostId: String?,
    wakingSecondsLeft: Int,
    onWakeHost: (SavedHostInfo, String) -> Unit,
    onCancelWake: () -> Unit,
    pendingSharedUris: List<Uri>,
    pendingSharedText: String?,
    onDismissShared: () -> Unit,
    onScanQr: () -> Unit,
    onAddOrPair: () -> Unit,
    onScanLan: () -> Unit,
    onConnect: (String, String, String) -> Unit,
    onPairCode: (String) -> Unit,
    onSaveTicket: (String) -> Unit,
    onEditHost: (SavedHostInfo) -> Unit,
    onProbeHost: (String, String) -> Unit,
) {
    val ext = ReachColors
    Column(
        modifier = Modifier
            .fillMaxSize()
            .verticalScroll(rememberScrollState())
            .padding(16.dp),
        verticalArrangement = Arrangement.spacedBy(14.dp),
    ) {
        if (pendingSharedUris.isNotEmpty() || !pendingSharedText.isNullOrEmpty()) {
            ReachSectionCard(
                title = "Ready to Send",
                subtitle = "Choose a host below to deliver this shared item",
                icon = Icons.Rounded.FileUpload,
            ) {
                val shareDesc = if (pendingSharedUris.isNotEmpty()) {
                    "${pendingSharedUris.size} file(s) queued — connects and transfers directly to Inbox + Windows clipboard."
                } else {
                    "Shared text (${pendingSharedText!!.length} chars) queued — connects and pushes directly to host clipboard."
                }
                Text(
                    shareDesc,
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
                Spacer(Modifier.height(10.dp))
                savedHosts.forEach { host ->
                    val lanMatch = lanHosts.find { it.endpointId == host.endpointId }
                    val liveTicket = lanMatch?.ticketCode ?: host.ticketCode
                    Button(
                        onClick = { onConnect(liveTicket, host.name, "") },
                        modifier = Modifier
                            .fillMaxWidth()
                            .heightIn(min = 48.dp)
                            .padding(vertical = 3.dp),
                    ) {
                        Text("Connect & Send to ${host.name}")
                    }
                }
                if (savedHosts.isEmpty() && lanHosts.isEmpty()) {
                    Text(
                        "Scan QR or Scan LAN first to pick a destination host.",
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }
                Spacer(Modifier.height(6.dp))
                OutlinedButton(
                    onClick = onDismissShared,
                    modifier = Modifier.fillMaxWidth().heightIn(min = 48.dp),
                ) {
                    Text("Dismiss Shared Item")
                }
            }
        }

        // Quick Add / Discover Action Bar (wraps cleanly at large system font sizes)
        FlowRow(
            modifier = Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.spacedBy(8.dp),
            verticalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            Button(
                onClick = onScanQr,
                modifier = Modifier.heightIn(min = 48.dp),
            ) {
                Icon(Icons.Rounded.QrCodeScanner, contentDescription = null, modifier = Modifier.size(18.dp))
                Spacer(Modifier.width(6.dp))
                Text("Scan QR")
            }
            OutlinedButton(
                onClick = onAddOrPair,
                modifier = Modifier.heightIn(min = 48.dp),
            ) {
                Icon(Icons.Rounded.AddLink, contentDescription = null, modifier = Modifier.size(18.dp))
                Spacer(Modifier.width(6.dp))
                Text("Pair / Code")
            }
            OutlinedButton(
                enabled = !lanScanning,
                onClick = onScanLan,
                modifier = Modifier.heightIn(min = 48.dp),
            ) {
                Icon(Icons.Rounded.Radar, contentDescription = null, modifier = Modifier.size(18.dp))
                Spacer(Modifier.width(6.dp))
                Text(if (lanScanning) "Scanning..." else "Scan LAN")
            }
        }

        ReachSectionCard(
            title = "Saved Hosts",
            subtitle = "${savedHosts.size} configured device(s)",
            icon = Icons.Rounded.DesktopWindows,
        ) {
            if (savedHosts.isEmpty()) {
                ReachEmptyState(
                    icon = Icons.Rounded.DesktopWindows,
                    title = "No saved computers yet",
                    message = "Scan the QR code in Reach on your Windows or Linux PC, or scan your local network.",
                    actionLabel = "Scan Host QR Code",
                    onAction = onScanQr,
                )
            } else {
                Column(verticalArrangement = Arrangement.spacedBy(10.dp)) {
                    savedHosts.forEach { host ->
                        val lanMatch = lanHosts.find { it.endpointId == host.endpointId }
                        val probe = hostProbeResults[host.endpointId]
                        val liveTicket = lanMatch?.ticketCode ?: host.ticketCode
                        Surface(
                            shape = MaterialTheme.shapes.medium,
                            color = ext.subtleSurface,
                            border = BorderStroke(ext.cardBorderWidth, ext.cardBorder),
                            modifier = Modifier.fillMaxWidth(),
                        ) {
                            Column(
                                modifier = Modifier.padding(14.dp),
                                verticalArrangement = Arrangement.spacedBy(8.dp),
                            ) {
                                Row(
                                    modifier = Modifier.fillMaxWidth(),
                                    horizontalArrangement = Arrangement.SpaceBetween,
                                    verticalAlignment = Alignment.CenterVertically,
                                ) {
                                    Column(modifier = Modifier.weight(1f).padding(end = 8.dp)) {
                                        Text(
                                            text = host.name,
                                            style = MaterialTheme.typography.titleMedium,
                                            color = MaterialTheme.colorScheme.onSurface,
                                        )
                                        Text(
                                            text = host.shortId + if (lanMatch != null) " • LAN ${lanMatch.sourceIp}" else "",
                                            style = MaterialTheme.typography.bodySmall,
                                            fontFamily = FontFamily.Monospace,
                                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                                        )
                                    }
                                    ReachStatusPill(
                                        label = if (host.paired) "Paired" else "Unpaired",
                                        color = if (host.paired) ext.online else ext.warning,
                                        containerColor = if (host.paired) ext.onlineContainer else ext.warningContainer,
                                        icon = if (host.paired) Icons.Rounded.CheckCircle else Icons.Rounded.VpnKey,
                                    )
                                }

                                val hzLabel = if (host.targetFps > 0u) "${host.targetFps}Hz" else "Auto Hz"
                                val dpiLabel = if (host.displayScalePct > 0u) " • ${host.displayScalePct}% DPI" else ""
                                val hdrLabel = if (host.hdrEnabled) " • HDR10" else ""
                                val wolLabel = if (host.wolMacs.isNotEmpty()) " • WoL ready" else ""
                                Text(
                                    text = "${host.codecPref.uppercase()} • ${host.maxBitrateMbps} Mbps • $hzLabel$dpiLabel$hdrLabel$wolLabel • ${if (host.presentationMode == "smooth") "Smooth" else "Low-Latency"}",
                                    style = MaterialTheme.typography.bodySmall,
                                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                                )

                                probe?.let { p ->
                                    val isDirect = p.pathBadge == "DIRECT"
                                    ReachStatusPill(
                                        label = "${p.pathBadge} • %.1f ms".format(p.rttMs) + if (p.busyWithPeer) " • In Session" else "",
                                        color = if (isDirect) ext.online else ext.warning,
                                        containerColor = if (isDirect) ext.onlineContainer else ext.warningContainer,
                                        icon = Icons.Rounded.NetworkCheck,
                                    )
                                }

                                val isWakingThis = wakingHostId == host.endpointId
                                if (isWakingThis) {
                                    Surface(
                                        shape = MaterialTheme.shapes.medium,
                                        color = ext.warningContainer,
                                        border = BorderStroke(1.dp, ext.warning.copy(alpha = 0.5f)),
                                        modifier = Modifier.fillMaxWidth(),
                                    ) {
                                        Row(
                                            modifier = Modifier
                                                .fillMaxWidth()
                                                .padding(horizontal = 12.dp, vertical = 10.dp),
                                            verticalAlignment = Alignment.CenterVertically,
                                            horizontalArrangement = Arrangement.spacedBy(10.dp),
                                        ) {
                                            CircularProgressIndicator(
                                                modifier = Modifier.size(16.dp),
                                                strokeWidth = 2.dp,
                                                color = ext.warning,
                                            )
                                            Text(
                                                text = "Waking ${host.name}... (${wakingSecondsLeft}s)",
                                                style = MaterialTheme.typography.bodyMedium,
                                                color = ext.onWarningContainer,
                                                modifier = Modifier.weight(1f),
                                            )
                                            TextButton(
                                                onClick = onCancelWake,
                                                modifier = Modifier.heightIn(min = 40.dp),
                                            ) {
                                                Text("Cancel")
                                            }
                                        }
                                    }
                                }

                                Button(
                                    onClick = { onConnect(liveTicket, host.name, "") },
                                    modifier = Modifier
                                        .fillMaxWidth()
                                        .heightIn(min = 48.dp),
                                ) {
                                    Icon(Icons.Rounded.PlayArrow, contentDescription = null, modifier = Modifier.size(18.dp))
                                    Spacer(Modifier.width(6.dp))
                                    Text("Connect (Desktop)")
                                }

                                if (host.pinnedApps.isNotEmpty()) {
                                    FlowRow(
                                        horizontalArrangement = Arrangement.spacedBy(8.dp),
                                        verticalArrangement = Arrangement.spacedBy(4.dp),
                                    ) {
                                        host.pinnedApps.forEach { app ->
                                            AssistChip(
                                                onClick = { onConnect(liveTicket, host.name, app.id) },
                                                label = { Text(app.name, maxLines = 1, overflow = TextOverflow.Ellipsis) },
                                                leadingIcon = {
                                                    Icon(
                                                        if (app.category == "game") Icons.Rounded.SportsEsports else Icons.Rounded.PlayArrow,
                                                        contentDescription = null,
                                                        modifier = Modifier.size(16.dp),
                                                    )
                                                },
                                            )
                                        }
                                    }
                                }

                                if (!isWakingThis && host.wolMacs.isNotEmpty() && lanMatch == null && probe?.online != true) {
                                    OutlinedButton(
                                        onClick = { onWakeHost(host, liveTicket) },
                                        modifier = Modifier
                                            .fillMaxWidth()
                                            .heightIn(min = 48.dp),
                                    ) {
                                        Icon(Icons.Rounded.PowerSettingsNew, contentDescription = null, modifier = Modifier.size(18.dp))
                                        Spacer(Modifier.width(6.dp))
                                        Text("Wake PC")
                                    }
                                }

                                FlowRow(
                                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                                    verticalArrangement = Arrangement.spacedBy(6.dp),
                                ) {
                                    OutlinedButton(
                                        onClick = { onEditHost(host) },
                                        modifier = Modifier.heightIn(min = 44.dp),
                                    ) {
                                        Text("Settings")
                                    }
                                    OutlinedButton(
                                        onClick = { onProbeHost(host.endpointId, liveTicket) },
                                        modifier = Modifier.heightIn(min = 44.dp),
                                    ) {
                                        Text("Probe")
                                    }
                                    if (!host.paired) {
                                        OutlinedButton(
                                            onClick = { onPairCode(liveTicket) },
                                            modifier = Modifier.heightIn(min = 44.dp),
                                        ) {
                                            Text("Pair")
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        if (lanHosts.isNotEmpty()) {
            ReachSectionCard(
                title = "Nearby on LAN",
                subtitle = "${lanHosts.size} discovered host(s)",
                icon = Icons.Rounded.Radar,
            ) {
                Column(verticalArrangement = Arrangement.spacedBy(10.dp)) {
                    lanHosts.forEach { host ->
                        Surface(
                            shape = MaterialTheme.shapes.medium,
                            color = ext.subtleSurface,
                            border = BorderStroke(ext.cardBorderWidth, ext.cardBorder),
                            modifier = Modifier.fillMaxWidth(),
                        ) {
                            Column(
                                modifier = Modifier.padding(14.dp),
                                verticalArrangement = Arrangement.spacedBy(8.dp),
                            ) {
                                Text(
                                    "${host.hostName} (${host.shortId})",
                                    style = MaterialTheme.typography.titleSmall,
                                )
                                Text(
                                    "LAN ${host.sourceIp} • ${host.addrCount} endpoint(s)",
                                    style = MaterialTheme.typography.bodySmall,
                                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                                )
                                FlowRow(
                                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                                    verticalArrangement = Arrangement.spacedBy(6.dp),
                                ) {
                                    Button(
                                        onClick = { onConnect(host.ticketCode, host.hostName, "") },
                                        modifier = Modifier.heightIn(min = 48.dp),
                                    ) {
                                        Text("Connect")
                                    }
                                    OutlinedButton(
                                        onClick = { onPairCode(host.ticketCode) },
                                        modifier = Modifier.heightIn(min = 48.dp),
                                    ) {
                                        Text("Pair")
                                    }
                                    OutlinedButton(
                                        onClick = { onSaveTicket(host.ticketCode) },
                                        modifier = Modifier.heightIn(min = 48.dp),
                                    ) {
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
}

internal fun formatDisplayTargetSummary(
    previewW: Int,
    previewH: Int,
    densityDpi: Int,
    refreshHz: Float,
    targetW: UInt,
    targetH: UInt,
    scalePermille: UInt,
    refreshMhz: UInt,
): String {
    val hzStr = "%.1f".format(java.util.Locale.US, refreshHz)
    return "Viewport: ${previewW}x${previewH} px @ $densityDpi dpi ($hzStr Hz)\n" +
        "Windows Target: ${targetW}x${targetH} @ ${scalePermille / 10u}% (${refreshMhz / 1000u} Hz)"
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun SettingsTab(
    themeMode: ReachThemeMode,
    onThemeModeChange: (ReachThemeMode) -> Unit,
    coreInfo: CoreInfo?,
    relayInput: String,
    onRelayInputChange: (String) -> Unit,
    onSaveRelay: () -> Unit,
    previewW: Int,
    previewH: Int,
    densityDpi: Int,
    refreshHz: Float,
) {
    val context = LocalContext.current
    var trackpadSensitivity by remember {
        mutableFloatStateOf(ReachThemePrefs.loadTrackpadSensitivity(context))
    }
    var naturalScroll by remember {
        mutableStateOf(ReachThemePrefs.loadNaturalScroll(context))
    }
    var autoHideToolbar by remember {
        mutableStateOf(ReachThemePrefs.loadAutoHideToolbar(context))
    }
    var cursorMode by remember {
        mutableStateOf(ReachThemePrefs.loadCursorMode(context))
    }
    var orientationLock by remember {
        mutableStateOf(ReachThemePrefs.loadOrientationLock(context))
    }
    var resolutionPreset by remember {
        mutableStateOf(ReachThemePrefs.loadResolutionPreset(context))
    }
    var macroHaptics by remember {
        mutableStateOf(ReachThemePrefs.loadMacroHaptics(context))
    }
    var virtualGamepadOpacity by remember {
        mutableFloatStateOf(ReachThemePrefs.loadVirtualGamepadOpacity(context))
    }
    var virtualGamepadScale by remember {
        mutableFloatStateOf(ReachThemePrefs.loadVirtualGamepadScale(context))
    }
    var virtualGamepadAutoHide by remember {
        mutableStateOf(ReachThemePrefs.loadVirtualGamepadAutoHide(context))
    }
    var virtualGamepadHaptics by remember {
        mutableStateOf(ReachThemePrefs.loadVirtualGamepadHaptics(context))
    }
    var pipEnabled by remember {
        mutableStateOf(ReachThemePrefs.loadPipEnabled(context))
    }
    var stylusPalmRejection by remember {
        mutableStateOf(ReachThemePrefs.loadStylusPalmRejection(context))
    }
    var micPushToTalk by remember {
        mutableStateOf(ReachThemePrefs.loadMicPushToTalk(context))
    }
    Column(
        modifier = Modifier
            .fillMaxSize()
            .verticalScroll(rememberScrollState())
            .padding(16.dp),
        verticalArrangement = Arrangement.spacedBy(14.dp),
    ) {
        ReachSectionCard(
            title = "Appearance & Accessibility",
            subtitle = "Choose high-contrast or light/dark surfaces for best readability",
            icon = Icons.Rounded.Contrast,
        ) {
            FlowRow(
                horizontalArrangement = Arrangement.spacedBy(8.dp),
                verticalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                listOf(
                    Triple(ReachThemeMode.DARK, Icons.Rounded.DarkMode, "Dark"),
                    Triple(ReachThemeMode.LIGHT, Icons.Rounded.LightMode, "Light"),
                    Triple(ReachThemeMode.HIGH_CONTRAST, Icons.Rounded.Contrast, "High Contrast"),
                ).forEach { (mode, icon, label) ->
                    FilterChip(
                        selected = themeMode == mode,
                        onClick = { onThemeModeChange(mode) },
                        leadingIcon = { Icon(icon, contentDescription = null, modifier = Modifier.size(18.dp)) },
                        label = { Text(label) },
                        modifier = Modifier.heightIn(min = 48.dp),
                    )
                }
            }
            Spacer(Modifier.height(6.dp))
            Text(
                "All session controls automatically scale with Android system font size & TalkBack.",
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }

        ReachSectionCard(
            title = "Trackpad & Session Controls",
            subtitle = "Defaults applied automatically when you launch a remote stream",
            icon = Icons.Rounded.TouchApp,
        ) {
            Text("Trackpad Cursor Mode", style = MaterialTheme.typography.titleSmall)
            Spacer(Modifier.height(6.dp))
            FlowRow(
                horizontalArrangement = Arrangement.spacedBy(8.dp),
                verticalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                TrackpadCursorMode.entries.forEach { mode ->
                    FilterChip(
                        selected = cursorMode == mode,
                        onClick = {
                            cursorMode = mode
                            ReachThemePrefs.saveCursorMode(context, mode)
                        },
                        label = { Text(mode.label) },
                        modifier = Modifier.heightIn(min = 48.dp),
                    )
                }
            }
            Spacer(Modifier.height(4.dp))
            Text(
                cursorMode.subtitle,
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
            Spacer(Modifier.height(10.dp))
            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.SpaceBetween,
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Text("Trackpad Sensitivity", style = MaterialTheme.typography.titleSmall)
                Text(
                    "%.1f×".format(trackpadSensitivity),
                    style = MaterialTheme.typography.labelLarge,
                    fontFamily = FontFamily.Monospace,
                    color = MaterialTheme.colorScheme.primary,
                )
            }
            Slider(
                value = trackpadSensitivity,
                onValueChange = { next ->
                    trackpadSensitivity = next
                    ReachThemePrefs.saveTrackpadSensitivity(context, next)
                },
                valueRange = 0.5f..2.5f,
                steps = 19,
            )
            ReachToggleRow(
                title = "Natural Two-Finger Scroll",
                subtitle = "Scroll content in the direction your fingers move",
                checked = naturalScroll,
                onCheckedChange = { next ->
                    naturalScroll = next
                    ReachThemePrefs.saveNaturalScroll(context, next)
                },
            )
            ReachToggleRow(
                title = "Auto-Hide Top Toolbar (4s)",
                subtitle = "Keep the top session pill compact while streaming",
                checked = autoHideToolbar,
                onCheckedChange = { next ->
                    autoHideToolbar = next
                    ReachThemePrefs.saveAutoHideToolbar(context, next)
                },
            )
            Spacer(Modifier.height(10.dp))
            Text("Stream Orientation Lock", style = MaterialTheme.typography.titleSmall)
            Spacer(Modifier.height(6.dp))
            FlowRow(
                horizontalArrangement = Arrangement.spacedBy(8.dp),
                verticalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                OrientationLockMode.entries.forEach { mode ->
                    FilterChip(
                        selected = orientationLock == mode,
                        onClick = {
                            orientationLock = mode
                            ReachThemePrefs.saveOrientationLock(context, mode)
                        },
                        label = { Text(mode.label) },
                        modifier = Modifier.heightIn(min = 48.dp),
                    )
                }
            }
            Spacer(Modifier.height(4.dp))
            Text(
                orientationLock.subtitle,
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
            Spacer(Modifier.height(10.dp))
            Text("Resolution Preset", style = MaterialTheme.typography.titleSmall)
            Spacer(Modifier.height(6.dp))
            FlowRow(
                horizontalArrangement = Arrangement.spacedBy(8.dp),
                verticalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                ResolutionPreset.entries.forEach { preset ->
                    FilterChip(
                        selected = resolutionPreset == preset,
                        onClick = {
                            resolutionPreset = preset
                            ReachThemePrefs.saveResolutionPreset(context, preset)
                        },
                        label = { Text(preset.label) },
                        modifier = Modifier.heightIn(min = 48.dp),
                    )
                }
            }
            Spacer(Modifier.height(4.dp))
            Text(
                resolutionPreset.subtitle,
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
            ReachToggleRow(
                title = "Macro Tap Haptics",
                subtitle = "Vibrate subtly when tapping one-tap shortcut macros",
                checked = macroHaptics,
                onCheckedChange = { next ->
                    macroHaptics = next
                    ReachThemePrefs.saveMacroHaptics(context, next)
                },
            )
            ReachToggleRow(
                title = "Push-to-Talk Microphone Mode",
                subtitle = "Hold button to transmit voice instead of Always-On mic toggle",
                checked = micPushToTalk,
                onCheckedChange = { next ->
                    micPushToTalk = next
                    ReachThemePrefs.saveMicPushToTalk(context, next)
                },
            )
        }

        ReachSectionCard(
            title = "Virtual Xbox Gamepad",
            subtitle = "Defaults for the toggleable on-screen touch controller during streaming",
            icon = Icons.Rounded.SportsEsports,
        ) {
            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.SpaceBetween,
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Text("Overlay Opacity", style = MaterialTheme.typography.titleSmall)
                Text(
                    "${(virtualGamepadOpacity * 100f).roundToInt()}%",
                    style = MaterialTheme.typography.labelLarge,
                    fontFamily = FontFamily.Monospace,
                    color = MaterialTheme.colorScheme.primary,
                )
            }
            Slider(
                value = virtualGamepadOpacity,
                onValueChange = { next ->
                    virtualGamepadOpacity = next
                    ReachThemePrefs.saveVirtualGamepadOpacity(context, next)
                },
                valueRange = 0.20f..1.00f,
            )
            Spacer(Modifier.height(4.dp))
            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.SpaceBetween,
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Text("Overlay Size", style = MaterialTheme.typography.titleSmall)
                Text(
                    "${(virtualGamepadScale * 100f).roundToInt()}%",
                    style = MaterialTheme.typography.labelLarge,
                    fontFamily = FontFamily.Monospace,
                    color = MaterialTheme.colorScheme.primary,
                )
            }
            Slider(
                value = virtualGamepadScale,
                onValueChange = { next ->
                    virtualGamepadScale = next
                    ReachThemePrefs.saveVirtualGamepadScale(context, next)
                },
                valueRange = 0.70f..1.40f,
            )
            ReachToggleRow(
                title = "Auto-Hide With Physical Controller",
                subtitle = "Hide touch overlay when a Bluetooth or USB controller connects",
                checked = virtualGamepadAutoHide,
                onCheckedChange = { next ->
                    virtualGamepadAutoHide = next
                    ReachThemePrefs.saveVirtualGamepadAutoHide(context, next)
                },
            )
            ReachToggleRow(
                title = "Gamepad Haptics & Rumble",
                subtitle = "Vibrate lightly on button press and mirror game rumble",
                checked = virtualGamepadHaptics,
                onCheckedChange = { next ->
                    virtualGamepadHaptics = next
                    ReachThemePrefs.saveVirtualGamepadHaptics(context, next)
                },
            )
            ReachToggleRow(
                title = "Picture-in-Picture on Home",
                subtitle = "Keep streaming & audio running in a floating window when switching apps",
                checked = pipEnabled,
                onCheckedChange = { next ->
                    pipEnabled = next
                    ReachThemePrefs.savePipEnabled(context, next)
                },
            )
            ReachToggleRow(
                title = "Stylus / S-Pen Palm Rejection",
                subtitle = "Ignore accidental finger touches while a stylus hovers or writes",
                checked = stylusPalmRejection,
                onCheckedChange = { next ->
                    stylusPalmRejection = next
                    ReachThemePrefs.saveStylusPalmRejection(context, next)
                },
            )
        }

        ReachSectionCard(
            title = "How File Sharing Works",
            subtitle = "Send & receive files seamlessly during a session",
            icon = Icons.Rounded.FolderOpen,
        ) {
            Text(
                "• In-Session Files: Tap the Folder icon on the session bar to send files to your PC's Inbox or save incoming files to Downloads.\n" +
                    "• Share Sheet: Use Android Share -> Reach from any app while connected.\n" +
                    "• Shared Clipboard: Copy text or images and sync across devices.",
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }

        ReachSectionCard(
            title = "Device Identity & Relay",
            subtitle = "End-to-end encrypted Iroh QUIC transport",
            icon = Icons.Rounded.Hub,
        ) {
            if (coreInfo == null) {
                Text("Loading Rust core...")
            } else {
                Text("Device: ${coreInfo.deviceName}", style = MaterialTheme.typography.titleSmall)
                Spacer(Modifier.height(2.dp))
                Text(
                    "ID: ${coreInfo.shortId} • v${coreInfo.version} (${coreInfo.gitSha})",
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
                Spacer(Modifier.height(6.dp))
                SelectionContainer {
                    Surface(
                        shape = MaterialTheme.shapes.small,
                        color = MaterialTheme.colorScheme.surfaceVariant,
                        modifier = Modifier.fillMaxWidth(),
                    ) {
                        Text(
                            coreInfo.endpointId,
                            fontSize = 11.sp,
                            fontFamily = FontFamily.Monospace,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                            modifier = Modifier.padding(10.dp),
                        )
                    }
                }
                Spacer(Modifier.height(8.dp))
                Text(
                    "Trusted Hosts: ${coreInfo.trustedHostCount} • Saved: ${coreInfo.savedHostCount} • Relay: ${coreInfo.relayModeLabel}",
                    style = MaterialTheme.typography.bodySmall,
                )
                Spacer(Modifier.height(10.dp))
                OutlinedTextField(
                    value = relayInput,
                    onValueChange = onRelayInputChange,
                    label = { Text("Custom Relay URL (blank = n0 public default)") },
                    singleLine = true,
                    modifier = Modifier.fillMaxWidth(),
                )
                Spacer(Modifier.height(8.dp))
                Button(
                    onClick = onSaveRelay,
                    modifier = Modifier.fillMaxWidth().heightIn(min = 48.dp),
                ) {
                    Text("Save Relay Setting")
                }
            }
        }

        ReachSectionCard(
            title = "Dynamic Display & DPI Target",
            subtitle = "Automatic virtual display sizing on rotate, split-screen, or DeX",
            icon = Icons.Rounded.AspectRatio,
        ) {
            val target = remember(previewW, previewH, densityDpi, refreshHz, resolutionPreset) {
                if (previewW > 0 && previewH > 0) {
                    val pv = computePresetViewport(previewW, previewH, densityDpi, resolutionPreset)
                    computeAndroidDisplayTarget(
                        pv.widthPx.toUInt(),
                        pv.heightPx.toUInt(),
                        pv.effectiveDensityDpi.toUInt(),
                        refreshHz,
                    )
                } else {
                    null
                }
            }
            if (target != null) {
                Surface(
                    shape = MaterialTheme.shapes.small,
                    color = MaterialTheme.colorScheme.surfaceVariant,
                    modifier = Modifier.fillMaxWidth(),
                ) {
                    Text(
                        text = formatDisplayTargetSummary(
                            previewW = previewW,
                            previewH = previewH,
                            densityDpi = densityDpi,
                            refreshHz = refreshHz,
                            targetW = target.width,
                            targetH = target.height,
                            scalePermille = target.scalePermille,
                            refreshMhz = target.refreshMhz,
                        ),
                        fontFamily = FontFamily.Monospace,
                        fontSize = 12.sp,
                        lineHeight = 18.sp,
                        color = MaterialTheme.colorScheme.onSurface,
                        modifier = Modifier.padding(12.dp),
                    )
                }
            }
        }
    }
}

@Composable
private fun DiagnosticsTab(
    deviceProbe: AndroidDeviceProbe?,
    logLines: List<String>,
    updateStatus: String,
    updateInfo: UpdateCheckInfo?,
    updateInstallState: UpdateInstallState,
    onCheckUpdates: () -> Unit,
    onInstallUpdate: (UpdateCheckInfo) -> Unit,
    onRefreshLogs: () -> Unit,
) {
    Column(
        modifier = Modifier
            .fillMaxSize()
            .verticalScroll(rememberScrollState())
            .padding(16.dp),
        verticalArrangement = Arrangement.spacedBy(14.dp),
    ) {
        ReachSectionCard(
            title = "App Updates",
            icon = Icons.Rounded.SystemUpdate,
        ) {
            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.SpaceBetween,
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Text(
                    text = updateStatus.ifEmpty { "Ready" },
                    style = MaterialTheme.typography.bodySmall,
                    modifier = Modifier.weight(1f).padding(end = 8.dp),
                )
                Row(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                    val upd = updateInfo
                    if (upd != null && upd.updateAvailable) {
                        val busyInstall = updateInstallState is UpdateInstallState.Downloading ||
                            updateInstallState is UpdateInstallState.Verifying
                        Button(
                            enabled = !busyInstall,
                            onClick = { onInstallUpdate(upd) },
                            modifier = Modifier.heightIn(min = 48.dp),
                        ) {
                            Text(
                                when (updateInstallState) {
                                    is UpdateInstallState.ReadyToInstall -> "Install Now"
                                    is UpdateInstallState.Downloading -> "Downloading..."
                                    is UpdateInstallState.Verifying -> "Verifying..."
                                    else -> "Install v${upd.latestVersion}"
                                },
                            )
                        }
                    }
                    OutlinedButton(
                        onClick = onCheckUpdates,
                        modifier = Modifier.heightIn(min = 48.dp),
                    ) {
                        Text("Check Updates")
                    }
                }
            }
        }

        ReachSectionCard(
            title = "MediaCodec Hardware Capabilities",
            icon = Icons.Rounded.MonitorHeart,
        ) {
            if (deviceProbe == null) {
                Text("Probing MediaCodec...")
            } else {
                Text("${deviceProbe.deviceTitle} • ${deviceProbe.osSummary}", fontWeight = FontWeight.SemiBold)
                Text("Display: ${deviceProbe.displaySummary}", style = MaterialTheme.typography.bodySmall)
                Text("Host Input: ${deviceProbe.inputSummary}", style = MaterialTheme.typography.bodySmall)
                Spacer(Modifier.height(8.dp))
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
                    Spacer(Modifier.height(6.dp))
                    Text("Hardware Encoders:", style = MaterialTheme.typography.labelLarge)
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

        ReachSectionCard(
            title = "Core Log Tail (${logLines.size} lines)",
            icon = Icons.Rounded.Refresh,
            badge = {
                OutlinedButton(
                    onClick = onRefreshLogs,
                    modifier = Modifier.heightIn(min = 44.dp),
                ) {
                    Text("Refresh")
                }
            },
        ) {
            SelectionContainer {
                Surface(
                    shape = MaterialTheme.shapes.small,
                    color = MaterialTheme.colorScheme.surfaceVariant,
                    modifier = Modifier.fillMaxWidth(),
                ) {
                    Text(
                        text = if (logLines.isEmpty()) "(no log lines yet)" else logLines.joinToString("\n"),
                        fontSize = 11.sp,
                        fontFamily = FontFamily.Monospace,
                        lineHeight = 15.sp,
                        modifier = Modifier.padding(10.dp),
                    )
                }
            }
        }
    }
}
