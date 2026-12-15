package dev.reach.android

import android.Manifest
import android.app.Activity
import android.content.ClipboardManager
import android.content.Context
import android.content.ContextWrapper
import android.content.pm.PackageManager
import android.media.AudioManager
import android.net.Uri
import android.os.Build
import android.view.WindowManager
import androidx.activity.compose.BackHandler
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.core.content.ContextCompat
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.background
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.ime
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.systemBarsPadding
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.Card
import androidx.compose.material3.CardDefaults
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Surface
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableLongStateOf
import androidx.compose.runtime.mutableStateMapOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.layout.onSizeChanged
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.compose.ui.viewinterop.AndroidView
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import uniffi.reach_android.CaptureSourcesSnapshot
import uniffi.reach_android.ClipboardStatusInfo
import uniffi.reach_android.FileTransferInfo
import uniffi.reach_android.SessionSnapshot
import uniffi.reach_android.buildDiagnosticReport
import uniffi.reach_android.cancelFileTransfer
import uniffi.reach_android.clearFinishedFileTransfers
import uniffi.reach_android.computeAndroidDisplayTarget
import uniffi.reach_android.forceDisplayResize
import uniffi.reach_android.getAllowClipboardSync
import uniffi.reach_android.getAllowIncomingFiles
import uniffi.reach_android.getCaptureSources
import uniffi.reach_android.getClipboardStatus
import uniffi.reach_android.getFileTransfers
import uniffi.reach_android.getSessionSnapshot
import uniffi.reach_android.pullRemoteClipboardFiles
import uniffi.reach_android.refreshCaptureSources
import uniffi.reach_android.requestDisplayResize
import uniffi.reach_android.selectCaptureMonitor
import uniffi.reach_android.selectCaptureWindow
import uniffi.reach_android.sendClipboardImagePng
import uniffi.reach_android.sendClipboardText
import uniffi.reach_android.sendFileFromPath
import uniffi.reach_android.sendSharedFileFromPath
import uniffi.reach_android.sendKeyHid
import uniffi.reach_android.sendReleaseAll
import uniffi.reach_android.setAllowClipboardSync
import uniffi.reach_android.setAllowIncomingFiles
import uniffi.reach_android.setAudioMuted
import uniffi.reach_android.setMicEnabled
import uniffi.reach_android.setMouseModePolicy
import uniffi.reach_android.startSession
import uniffi.reach_android.stopSession
import uniffi.reach_android.takeGamepadRumble
import uniffi.reach_android.takeIncomingClipboard
import java.io.File

private tailrec fun Context.findActivity(): Activity? = when (this) {
    is Activity -> this
    is ContextWrapper -> baseContext.findActivity()
    else -> null
}

private data class QuickKeySpec(val label: String, val hidUsage: UInt)

private val MODIFIER_KEYS = listOf(
    QuickKeySpec("Ctrl", 0xE0u),
    QuickKeySpec("Alt", 0xE2u),
    QuickKeySpec("Shift", 0xE1u),
    QuickKeySpec("Win", 0xE3u),
)

private val QUICK_KEYS = listOf(
    QuickKeySpec("Esc", 0x29u),
    QuickKeySpec("Tab", 0x2Bu),
    QuickKeySpec("Del", 0x4Cu),
    QuickKeySpec("↑", 0x52u),
    QuickKeySpec("↓", 0x51u),
    QuickKeySpec("←", 0x50u),
    QuickKeySpec("→", 0x4Fu),
    QuickKeySpec("Home", 0x4Au),
    QuickKeySpec("End", 0x4Du),
    QuickKeySpec("PgUp", 0x4Bu),
    QuickKeySpec("PgDn", 0x4Eu),
    QuickKeySpec("F1", 0x3Au),
    QuickKeySpec("F2", 0x3Bu),
    QuickKeySpec("F3", 0x3Cu),
    QuickKeySpec("F4", 0x3Du),
    QuickKeySpec("F5", 0x3Eu),
    QuickKeySpec("F6", 0x3Fu),
    QuickKeySpec("F7", 0x40u),
    QuickKeySpec("F8", 0x41u),
    QuickKeySpec("F9", 0x42u),
    QuickKeySpec("F10", 0x43u),
    QuickKeySpec("F11", 0x44u),
    QuickKeySpec("F12", 0x45u),
)

@Suppress("DEPRECATION")
@Composable
fun SessionScreen(
    ticketCode: String,
    hostName: String,
    supportedCodecs: List<String>,
    pendingSharedUris: List<Uri> = emptyList(),
    pendingSharedText: String? = null,
    onSharedConsumed: () -> Unit = {},
    onPairRequested: (String) -> Unit,
    onExportFeedback: (String) -> Unit,
    onDisconnect: () -> Unit,
) {
    val context = LocalContext.current
    val activity = remember(context) { context.findActivity() }
    val scope = rememberCoroutineScope()

    val densityDpi = context.resources.displayMetrics.densityDpi
    val refreshHz = remember(context) {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            context.display?.mode?.refreshRate ?: 60f
        } else {
            60f
        }
    }

    var viewportW by remember { mutableIntStateOf(0) }
    var viewportH by remember { mutableIntStateOf(0) }
    var snapshot by remember { mutableStateOf<SessionSnapshot?>(null) }
    var started by remember { mutableStateOf(false) }
    var startError by remember { mutableStateOf<String?>(null) }

    var showHud by remember { mutableStateOf(true) }
    var audioMuted by remember { mutableStateOf(false) }
    var micEnabled by remember(ticketCode) { mutableStateOf(false) }
    var touchMode by remember { mutableStateOf(TouchInputMode.TRACKPAD) }
    var mousePolicy by remember { mutableStateOf("auto") }
    var showKeysBar by remember { mutableStateOf(false) }
    var pointerCaptured by remember { mutableStateOf(false) }
    var hasRenderedVideo by remember(ticketCode) { mutableStateOf(false) }
    var lastHandledTextSeq by remember(ticketCode) { mutableStateOf(0u) }
    var kbOpenedByAuto by remember(ticketCode) { mutableStateOf(false) }
    var kbOpenedManually by remember(ticketCode) { mutableStateOf(false) }
    var inputViewRef by remember { mutableStateOf<ReachInputOverlayView?>(null) }
    var gamepadCount by remember(ticketCode) { mutableIntStateOf(0) }
    val gamepadManager = remember(ticketCode) {
        AndroidGamepadManager(context) { count -> gamepadCount = count }
    }
    var showFilesPanel by remember { mutableStateOf(false) }
    var showDisplayDialog by remember { mutableStateOf(false) }
    var captureSources by remember(ticketCode) { mutableStateOf<CaptureSourcesSnapshot?>(null) }
    var fileTransfers by remember { mutableStateOf<List<FileTransferInfo>>(emptyList()) }
    var allowIncomingFiles by remember { mutableStateOf(getAllowIncomingFiles()) }
    var allowClipboardSync by remember { mutableStateOf(getAllowClipboardSync()) }
    var clipboardStatus by remember { mutableStateOf(getClipboardStatus()) }
    var suppressLocalClipUntilMs by remember { mutableLongStateOf(0L) }

    fun pushLocalClipboard(feedbackOnEmpty: Boolean) {
        scope.launch(Dispatchers.IO) {
            val clip = ClipboardHelper.readCurrentClip(context)
            when (clip) {
                is LocalClip.Text -> {
                    val sent = runCatching { sendClipboardText(clip.text) }.getOrDefault(false)
                    if (sent && feedbackOnEmpty) {
                        withContext(Dispatchers.Main) { onExportFeedback("Clipboard text pushed to host") }
                    }
                }
                is LocalClip.PngBytes -> {
                    val sent = runCatching { sendClipboardImagePng(clip.bytes) }.getOrDefault(false)
                    if (sent && feedbackOnEmpty) {
                        withContext(Dispatchers.Main) { onExportFeedback("Clipboard image pushed to host") }
                    }
                }
                null -> if (feedbackOnEmpty) {
                    withContext(Dispatchers.Main) { onExportFeedback("Android clipboard is empty") }
                }
            }
        }
    }

    val micPermissionLauncher = rememberLauncherForActivityResult(
        contract = ActivityResultContracts.RequestPermission(),
    ) { granted ->
        if (granted) {
            micEnabled = true
            scope.launch(Dispatchers.IO) { setMicEnabled(true) }
        } else {
            micEnabled = false
            onExportFeedback("Microphone permission denied — host virtual mic remains off")
        }
    }

    val pickFileLauncher = rememberLauncherForActivityResult(
        contract = ActivityResultContracts.OpenMultipleDocuments(),
    ) { uris ->
        if (uris.isNotEmpty()) {
            scope.launch {
                val res = withContext(Dispatchers.IO) {
                    runCatching {
                        var count = 0
                        for (uri in uris) {
                            val tmp = LogExporter.copyUriToTempFile(context, uri).getOrThrow()
                            sendFileFromPath(tmp.absolutePath)
                            count += 1
                        }
                        count
                    }
                }
                res.onSuccess { count -> onExportFeedback("Queued $count file(s) for transfer...") }
                    .onFailure { onExportFeedback("File send error: ${it.message}") }
            }
        }
    }

    LaunchedEffect(pendingSharedUris, pendingSharedText, snapshot?.state) {
        if (snapshot?.state != "streaming") return@LaunchedEffect
        val urisNow = pendingSharedUris
        val textNow = pendingSharedText
        if (urisNow.isEmpty() && textNow.isNullOrEmpty()) return@LaunchedEffect

        onSharedConsumed()
        if (urisNow.isNotEmpty()) {
            showFilesPanel = true
            val sentCount = withContext(Dispatchers.IO) {
                var n = 0
                for (uri in urisNow) {
                    runCatching {
                        val tmp = LogExporter.copyUriToTempFile(context, uri).getOrThrow()
                        sendSharedFileFromPath(tmp.absolutePath)
                        n += 1
                    }
                }
                n
            }
            onExportFeedback("Shared $sentCount file(s) to $hostName (Inbox + CF_HDROP)")
        } else if (!textNow.isNullOrEmpty()) {
            val ok = withContext(Dispatchers.IO) {
                runCatching { sendClipboardText(textNow) }.getOrDefault(false)
            }
            if (ok) {
                onExportFeedback("Synced shared text to $hostName clipboard")
            }
        }
    }

    val latchedMods = remember { mutableStateMapOf<UInt, Boolean>() }

    fun releaseLatchedModifiers() {
        val active = latchedMods.filterValues { it }.keys.toList()
        for (usage in active) {
            latchedMods[usage] = false
            sendKeyHid(usage, false)
        }
    }

    val imeOpen = WindowInsets.ime.getBottom(LocalDensity.current) > 0

    LaunchedEffect(imeOpen) {
        if (!imeOpen) {
            kbOpenedByAuto = false
            kbOpenedManually = false
        }
    }

    LaunchedEffect(snapshot?.textInputFocusSeq) {
        val snapNow = snapshot ?: return@LaunchedEffect
        val seq = snapNow.textInputFocusSeq
        if (seq > 0u && seq != lastHandledTextSeq) {
            lastHandledTextSeq = seq
            if (snapNow.textInputActive) {
                if (!imeOpen) {
                    kbOpenedByAuto = true
                }
                inputViewRef?.showSoftKeyboard()
            } else if (kbOpenedByAuto && !kbOpenedManually) {
                kbOpenedByAuto = false
                inputViewRef?.hideSoftKeyboard()
            }
        }
    }

    BackHandler {
        releaseLatchedModifiers()
        stopSession()
        onDisconnect()
    }

    DisposableEffect(ticketCode, activity) {
        val prevVolumeStream = activity?.volumeControlStream ?: AudioManager.USE_DEFAULT_STREAM_TYPE
        activity?.window?.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        activity?.volumeControlStream = AudioManager.STREAM_MUSIC
        val cm = context.getSystemService(Context.CLIPBOARD_SERVICE) as? ClipboardManager
        val clipListener = ClipboardManager.OnPrimaryClipChangedListener {
            if (allowClipboardSync && System.currentTimeMillis() >= suppressLocalClipUntilMs) {
                pushLocalClipboard(false)
            }
        }
        cm?.addPrimaryClipChangedListener(clipListener)
        gamepadManager.start()
        onDispose {
            setMicEnabled(false)
            gamepadManager.stop()
            cm?.removePrimaryClipChangedListener(clipListener)
            releaseLatchedModifiers()
            sendReleaseAll()
            activity?.window?.clearFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
            activity?.volumeControlStream = prevVolumeStream
            stopSession()
        }
    }

    // Start session once the viewport is measured; suppress host display resize while soft IME is open.
    LaunchedEffect(ticketCode, viewportW, viewportH, imeOpen) {
        if (viewportW <= 0 || viewportH <= 0) return@LaunchedEffect
        if (!started) {
            started = true
            val res = withContext(Dispatchers.IO) {
                runCatching {
                    startSession(
                        ticketCode = ticketCode,
                        widthPx = viewportW.toUInt(),
                        heightPx = viewportH.toUInt(),
                        densityDpi = densityDpi.toUInt(),
                        refreshHz = refreshHz,
                        supportedCodecs = supportedCodecs,
                    )
                }
            }
            res.onSuccess { snapshot = it }
                .onFailure { startError = it.message ?: it.toString() }
        } else if (!imeOpen) {
            // Debounce rotation / split-screen / freeform window resize (300 ms).
            delay(300)
            withContext(Dispatchers.IO) {
                requestDisplayResize(
                    widthPx = viewportW.toUInt(),
                    heightPx = viewportH.toUInt(),
                    densityDpi = densityDpi.toUInt(),
                    refreshHz = refreshHz,
                )
            }
        }
    }

    LaunchedEffect(Unit) {
        while (isActive) {
            val s = withContext(Dispatchers.IO) { getSessionSnapshot() }
            if (s.state != "idle") {
                snapshot = s
                audioMuted = s.audioMuted
                if (s.decodeFps > 0u || s.rxFps > 0u) {
                    hasRenderedVideo = true
                }
            }
            fileTransfers = withContext(Dispatchers.IO) { getFileTransfers() }
            val clipEv = withContext(Dispatchers.IO) { takeIncomingClipboard() }
            if (clipEv != null && allowClipboardSync) {
                suppressLocalClipUntilMs = System.currentTimeMillis() + 900L
                val applied = withContext(Dispatchers.IO) {
                    ClipboardHelper.applyIncomingClip(context, clipEv)
                }
                applied.onFailure {
                    onExportFeedback("Clipboard apply failed: ${it.message}")
                }
            }
            clipboardStatus = withContext(Dispatchers.IO) { getClipboardStatus() }
            delay(250)
        }
    }

    LaunchedEffect(ticketCode, snapshot?.state) {
        while (isActive && snapshot?.state == "streaming") {
            while (true) {
                val ev = takeGamepadRumble() ?: break
                gamepadManager.applyRumble(ev.padId.toInt(), ev.largeMotor.toInt(), ev.smallMotor.toInt())
            }
            delay(16)
        }
        gamepadManager.cancelAllRumble()
    }

    val liveTarget = remember(viewportW, viewportH, densityDpi, refreshHz) {
        if (viewportW > 0 && viewportH > 0) {
            computeAndroidDisplayTarget(viewportW.toUInt(), viewportH.toUInt(), densityDpi.toUInt(), refreshHz)
        } else {
            null
        }
    }

    if (showDisplayDialog) {
        LaunchedEffect(showDisplayDialog) {
            while (showDisplayDialog) {
                captureSources = withContext(Dispatchers.IO) { getCaptureSources() }
                delay(400)
            }
        }
        val sources = captureSources
        AlertDialog(
            onDismissRequest = { showDisplayDialog = false },
            title = { Text("Monitor & Seamless App Window", fontWeight = FontWeight.Bold) },
            text = {
                Column(
                    modifier = Modifier
                        .fillMaxWidth()
                        .heightIn(max = 420.dp)
                        .verticalScroll(rememberScrollState()),
                    verticalArrangement = Arrangement.spacedBy(8.dp),
                ) {
                    if (sources == null || (sources.monitors.isEmpty() && sources.windows.isEmpty())) {
                        Text("Waiting for host capture sources...")
                    } else {
                        if (sources.monitors.isNotEmpty()) {
                            Text("Host Monitors", style = MaterialTheme.typography.labelLarge)
                            sources.monitors.forEach { m ->
                                val isActive = sources.activeKind == "monitor" && sources.activeMonitorId == m.id
                                val tag = if (m.isVirtual) " [VDD]" else if (m.isPrimary) " [Primary]" else ""
                                val label = "${m.id} (${m.width}x${m.height}@${m.refreshHz}Hz)$tag"
                                if (isActive) {
                                    Button(
                                        onClick = {
                                            scope.launch(Dispatchers.IO) { selectCaptureMonitor(m.id) }
                                            showDisplayDialog = false
                                        },
                                        modifier = Modifier.fillMaxWidth(),
                                    ) {
                                        Text(label, fontSize = 12.sp)
                                    }
                                } else {
                                    OutlinedButton(
                                        onClick = {
                                            scope.launch(Dispatchers.IO) { selectCaptureMonitor(m.id) }
                                            showDisplayDialog = false
                                        },
                                        modifier = Modifier.fillMaxWidth(),
                                    ) {
                                        Text(label, fontSize = 12.sp)
                                    }
                                }
                            }
                        }
                        Spacer(Modifier.height(4.dp))
                        Text("Seamless App Windows", style = MaterialTheme.typography.labelLarge)
                        if (sources.windows.isEmpty()) {
                            Text(
                                "No individual app windows available (Windows host WGC only).",
                                style = MaterialTheme.typography.bodySmall,
                            )
                        } else {
                            sources.windows.forEach { w ->
                                val isActive = sources.activeKind == "window" && sources.activeWindowHwnd == w.hwnd
                                val appTag = if (w.appName.isNotEmpty()) " [${w.appName}]" else ""
                                val label = "${w.title.take(40)}$appTag (${w.width}x${w.height})"
                                if (isActive) {
                                    Button(
                                        onClick = {
                                            scope.launch(Dispatchers.IO) { selectCaptureWindow(w.hwnd) }
                                            showDisplayDialog = false
                                        },
                                        modifier = Modifier.fillMaxWidth(),
                                    ) {
                                        Text(label, fontSize = 12.sp)
                                    }
                                } else {
                                    OutlinedButton(
                                        onClick = {
                                            scope.launch(Dispatchers.IO) { selectCaptureWindow(w.hwnd) }
                                            showDisplayDialog = false
                                        },
                                        modifier = Modifier.fillMaxWidth(),
                                    ) {
                                        Text(label, fontSize = 12.sp)
                                    }
                                }
                            }
                        }
                    }
                }
            },
            confirmButton = {
                TextButton(
                    onClick = {
                        scope.launch(Dispatchers.IO) {
                            refreshCaptureSources()
                            captureSources = getCaptureSources()
                        }
                    },
                ) {
                    Text("Refresh")
                }
            },
            dismissButton = {
                TextButton(onClick = { showDisplayDialog = false }) {
                    Text("Close")
                }
            },
        )
    }

    Column(
        modifier = Modifier
            .fillMaxSize()
            .background(Color.Black)
            .systemBarsPadding()
            .imePadding(),
    ) {
        // Slim top bar with session & input controls
        Row(
            modifier = Modifier
                .fillMaxWidth()
                .background(Color(0xFF141923))
                .padding(horizontal = 10.dp, vertical = 6.dp),
            horizontalArrangement = Arrangement.SpaceBetween,
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Column(modifier = Modifier.weight(1f).padding(end = 8.dp)) {
                Text(
                    text = snapshot?.hostName?.takeIf { it.isNotEmpty() } ?: hostName,
                    fontWeight = FontWeight.Bold,
                    fontSize = 14.sp,
                    color = Color.White,
                    maxLines = 1,
                )
                val badge = snapshot?.pathBadge ?: "CONNECTING"
                val rtt = snapshot?.rttMs ?: 0.0
                val status = startError ?: snapshot?.statusMessage ?: "Negotiating..."
                Text(
                    text = "[$badge %.1f ms] $status".format(rtt),
                    style = MaterialTheme.typography.bodySmall,
                    fontSize = 11.sp,
                    maxLines = 1,
                    color = if (badge == "DIRECT") Color(0xFF4CD97B) else Color(0xFFF2B238),
                )
            }

            val btnPad = PaddingValues(horizontal = 9.dp, vertical = 4.dp)
            Row(
                modifier = Modifier.horizontalScroll(rememberScrollState()),
                horizontalArrangement = Arrangement.spacedBy(5.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                OutlinedButton(
                    contentPadding = btnPad,
                    onClick = {
                        touchMode = if (touchMode == TouchInputMode.TRACKPAD) {
                            TouchInputMode.DIRECT
                        } else {
                            TouchInputMode.TRACKPAD
                        }
                    },
                ) {
                    Text(if (touchMode == TouchInputMode.TRACKPAD) "Trackpad" else "Touch", fontSize = 12.sp)
                }
                OutlinedButton(
                    contentPadding = btnPad,
                    onClick = {
                        val next = when (mousePolicy) {
                            "auto" -> "force_absolute"
                            "force_absolute" -> "force_relative"
                            else -> "auto"
                        }
                        mousePolicy = next
                        scope.launch(Dispatchers.IO) { setMouseModePolicy(next) }
                    },
                ) {
                    val polLabel = when (mousePolicy) {
                        "force_absolute" -> "Mouse:Abs"
                        "force_relative" -> "Mouse:Rel"
                        else -> "Mouse:Auto"
                    }
                    Text(polLabel, fontSize = 12.sp)
                }
                OutlinedButton(
                    contentPadding = btnPad,
                    onClick = {
                        if (imeOpen) {
                            kbOpenedManually = false
                            kbOpenedByAuto = false
                            inputViewRef?.hideSoftKeyboard()
                        } else {
                            kbOpenedManually = true
                            kbOpenedByAuto = false
                            inputViewRef?.showSoftKeyboard()
                        }
                    },
                ) {
                    Text(if (imeOpen) "Hide KB" else "KB", fontSize = 12.sp)
                }
                OutlinedButton(
                    contentPadding = btnPad,
                    onClick = { showKeysBar = !showKeysBar },
                ) {
                    Text(if (showKeysBar) "Hide Keys" else "Keys", fontSize = 12.sp)
                }
                OutlinedButton(
                    contentPadding = btnPad,
                    onClick = { showHud = !showHud },
                ) {
                    Text(
                        if (gamepadCount > 0) "Pad×$gamepadCount" else if (showHud) "Hide HUD" else "HUD",
                        fontSize = 12.sp,
                    )
                }
                val activeTransferCount = fileTransfers.count {
                    it.status == "hashing" || it.status == "in_progress" || it.status == "verifying"
                }
                OutlinedButton(
                    contentPadding = btnPad,
                    onClick = { showFilesPanel = !showFilesPanel },
                ) {
                    Text(
                        if (activeTransferCount > 0) "Files ($activeTransferCount)" else "Files",
                        fontSize = 12.sp,
                    )
                }
                OutlinedButton(
                    contentPadding = btnPad,
                    onClick = {
                        val next = !audioMuted
                        audioMuted = next
                        scope.launch(Dispatchers.IO) { setAudioMuted(next) }
                    },
                ) {
                    Text(if (audioMuted) "Unmute" else "Mute", fontSize = 12.sp)
                }
                OutlinedButton(
                    contentPadding = btnPad,
                    onClick = {
                        if (micEnabled) {
                            micEnabled = false
                            scope.launch(Dispatchers.IO) { setMicEnabled(false) }
                        } else {
                            val hasPerm = ContextCompat.checkSelfPermission(
                                context,
                                Manifest.permission.RECORD_AUDIO,
                            ) == PackageManager.PERMISSION_GRANTED
                            if (hasPerm) {
                                micEnabled = true
                                scope.launch(Dispatchers.IO) { setMicEnabled(true) }
                            } else {
                                micPermissionLauncher.launch(Manifest.permission.RECORD_AUDIO)
                            }
                        }
                    },
                ) {
                    Text(
                        if (micEnabled) "Mic ON" else "Mic",
                        fontSize = 12.sp,
                        color = if (micEnabled) Color(0xFF4CD97B) else Color.Unspecified,
                    )
                }
                OutlinedButton(
                    contentPadding = btnPad,
                    onClick = { scope.launch(Dispatchers.IO) { forceDisplayResize() } },
                ) {
                    Text(if (snapshot?.resizeFrozen == true) "Unfreeze" else "Resize", fontSize = 12.sp)
                }
                OutlinedButton(
                    contentPadding = btnPad,
                    onClick = {
                        showDisplayDialog = true
                        scope.launch(Dispatchers.IO) {
                            refreshCaptureSources()
                            captureSources = getCaptureSources()
                        }
                    },
                ) {
                    Text("Display", fontSize = 12.sp)
                }
                OutlinedButton(
                    contentPadding = btnPad,
                    onClick = {
                        scope.launch {
                            val res = withContext(Dispatchers.IO) {
                                LogExporter.exportReport(context, buildDiagnosticReport())
                            }
                            res.onSuccess { onExportFeedback("Exported to ${it.displayPath}") }
                                .onFailure { onExportFeedback("Export failed: ${it.message}") }
                        }
                    },
                ) {
                    Text("Logs", fontSize = 12.sp)
                }
                Button(
                    contentPadding = btnPad,
                    onClick = {
                        releaseLatchedModifiers()
                        stopSession()
                        onDisconnect()
                    },
                ) {
                    Text("Disconnect", fontSize = 12.sp)
                }
            }
        }

        // Full-bleed hardware SurfaceView viewport + transparent input overlay + HUD + connecting state card
        val snap = snapshot
        Box(
            modifier = Modifier
                .fillMaxWidth()
                .weight(1f)
                .onSizeChanged { sz ->
                    viewportW = sz.width
                    viewportH = sz.height
                },
        ) {
            VideoDecoderSurface(
                modifier = Modifier.fillMaxSize(),
                streamWidth = snap?.streamWidth?.toInt() ?: 0,
                streamHeight = snap?.streamHeight?.toInt() ?: 0,
                resizeFrozen = snap?.resizeFrozen ?: false,
            )

            AndroidView(
                modifier = Modifier.fillMaxSize(),
                factory = { ctx ->
                    ReachInputOverlayView(ctx).also { v ->
                        inputViewRef = v
                        v.gamepadManager = gamepadManager
                        v.onPointerCaptureChangedCallback = { cap -> pointerCaptured = cap }
                        v.hasLatchedModifiers = { latchedMods.values.any { it } }
                        v.onConsumeLatchedModifiers = { releaseLatchedModifiers() }
                    }
                },
                update = { v ->
                    inputViewRef = v
                    v.gamepadManager = gamepadManager
                    v.touchMode = touchMode
                    v.hostMouseMode = snap?.hostMouseMode ?: "absolute"
                    v.mousePolicy = mousePolicy
                    v.streamWidth = snap?.streamWidth?.toInt() ?: 0
                    v.streamHeight = snap?.streamHeight?.toInt() ?: 0
                    v.resizeFrozen = snap?.resizeFrozen ?: false
                    v.onPointerCaptureChangedCallback = { cap -> pointerCaptured = cap }
                    v.hasLatchedModifiers = { latchedMods.values.any { it } }
                    v.onConsumeLatchedModifiers = { releaseLatchedModifiers() }
                },
            )

            val showConnectingCard = snap == null ||
                snap.state != "streaming" ||
                !hasRenderedVideo

            if (showConnectingCard) {
                Card(
                    colors = CardDefaults.cardColors(containerColor = Color(0xE6141A24)),
                    shape = RoundedCornerShape(16.dp),
                    modifier = Modifier
                        .align(Alignment.Center)
                        .padding(20.dp)
                        .fillMaxWidth(),
                ) {
                    Column(
                        modifier = Modifier.padding(18.dp),
                        verticalArrangement = Arrangement.spacedBy(8.dp),
                    ) {
                        Text(
                            text = if (snap?.state == "streaming") {
                                "Waiting for first decoded keyframe..."
                            } else {
                                startError ?: snap?.statusMessage ?: "Connecting..."
                            },
                            style = MaterialTheme.typography.titleMedium,
                            fontWeight = FontWeight.Bold,
                            color = MaterialTheme.colorScheme.primary,
                        )
                        Text(
                            text = buildString {
                                appendLine("State: ${snap?.state ?: "initializing"}")
                                appendLine("Viewport: ${viewportW}x${viewportH} (${densityDpi} dpi, %.0f Hz)".format(refreshHz))
                                liveTarget?.let {
                                    appendLine("Virtual Display Target: ${it.width}x${it.height} @ ${it.scalePermille / 10u}%")
                                }
                                if (snap != null) {
                                    val hdrTag = if (snap.streamHdr) " HDR10" else if (snap.streamBitDepth >= 10u) " 10-bit" else ""
                                    appendLine("Stream: ${snap.streamCodec} ${snap.streamWidth}x${snap.streamHeight} @ ${snap.streamRefreshHz} Hz$hdrTag")
                                    appendLine("Path: ${snap.pathBadge} — ${snap.pathLabel}")
                                    appendLine("Audio: ${snap.audioMode}")
                                }
                            },
                            fontFamily = FontFamily.Monospace,
                            fontSize = 12.sp,
                            lineHeight = 17.sp,
                            color = Color(0xFFDDE5F2),
                        )

                        if (snap?.state == "auth_required") {
                            Spacer(Modifier.height(4.dp))
                            Button(
                                onClick = {
                                    stopSession()
                                    onPairRequested(ticketCode)
                                },
                                modifier = Modifier.fillMaxWidth(),
                            ) {
                                Text("Host Requires Pairing — Pair This Tablet")
                            }
                        }
                    }
                }
            }

            if (showHud && snap != null) {
                Surface(
                    color = Color(0xB8090C11),
                    shape = RoundedCornerShape(10.dp),
                    modifier = Modifier
                        .align(Alignment.TopStart)
                        .padding(10.dp),
                ) {
                    Column(
                        modifier = Modifier.padding(horizontal = 10.dp, vertical = 8.dp),
                        verticalArrangement = Arrangement.spacedBy(2.dp),
                    ) {
                        val decShort = snap.decoderName.ifEmpty { "pending" }
                        val muteTag = if (snap.audioMuted) " [MUTED]" else ""
                        val touchLabel = if (touchMode == TouchInputMode.TRACKPAD) "Trackpad" else "Touch"
                        val capLabel = if (pointerCaptured) "captured" else "free"
                        Text(
                            text = buildString {
                                val hdrBadge = if (snap.streamHdr) " HDR10" else if (snap.streamBitDepth >= 10u) " 10b" else ""
                                appendLine("${snap.pathBadge} %.1f ms | ${snap.streamCodec} ${snap.streamWidth}x${snap.streamHeight}@${snap.streamRefreshHz}Hz$hdrBadge".format(snap.rttMs))
                                if (snap.activeTargetLabel.isNotEmpty()) {
                                    appendLine("Target: ${snap.activeTargetLabel}")
                                }
                                appendLine("Dec: ${snap.decodeFps} fps (rx ${snap.rxFps}) | p50 %.2fms p99 %.2fms".format(snap.decodeP50Ms, snap.decodeP99Ms))
                                appendLine("HW: $decShort")
                                appendLine("Audio: ${snap.audioMode}$muteTag | buf %.1fms xrun=${snap.audioUnderruns}".format(snap.audioBufferMs))
                                if (micEnabled || snap.micActive) {
                                    val mStatus = snap.micStatus.ifEmpty { if (micEnabled) "Starting..." else "Off" }
                                    appendLine("Mic: $mStatus")
                                }
                                appendLine("Input: $touchLabel | Mouse: ${snap.hostMouseMode} (pol=$mousePolicy, ptr=$capLabel)")
                                if (gamepadCount > 0 || snap.gamepadBackend.isNotEmpty()) {
                                    val gpBack = snap.gamepadBackend.ifEmpty { "Ready" }
                                    appendLine("Gamepads: $gamepadCount active ($gpBack)")
                                }
                                append("FEC rec=${snap.fecRecovered} lost=${snap.fecLost}${if (snap.resizeFrozen) " | FROZEN" else ""}")
                            },
                            fontFamily = FontFamily.Monospace,
                            fontSize = 11.sp,
                            lineHeight = 15.sp,
                            color = Color(0xFFE7EFFA),
                        )
                    }
                }
            }

            if (showFilesPanel) {
                Card(
                    colors = CardDefaults.cardColors(containerColor = Color(0xEC141A24)),
                    shape = RoundedCornerShape(14.dp),
                    modifier = Modifier
                        .align(Alignment.TopEnd)
                        .padding(10.dp)
                        .widthIn(max = 420.dp)
                        .fillMaxWidth(0.88f),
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
                            Text(
                                "File Transfers",
                                fontWeight = FontWeight.Bold,
                                color = Color.White,
                                fontSize = 15.sp,
                            )
                            Row(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                                Button(
                                    contentPadding = PaddingValues(horizontal = 10.dp, vertical = 4.dp),
                                    onClick = { pickFileLauncher.launch(arrayOf("*/*")) },
                                ) {
                                    Text("Send Files", fontSize = 12.sp)
                                }
                                OutlinedButton(
                                    contentPadding = PaddingValues(horizontal = 8.dp, vertical = 4.dp),
                                    onClick = { scope.launch(Dispatchers.IO) { clearFinishedFileTransfers() } },
                                ) {
                                    Text("Clear", fontSize = 12.sp)
                                }
                                OutlinedButton(
                                    contentPadding = PaddingValues(horizontal = 8.dp, vertical = 4.dp),
                                    onClick = { showFilesPanel = false },
                                ) {
                                    Text("Close", fontSize = 12.sp)
                                }
                            }
                        }

                        Row(
                            modifier = Modifier.fillMaxWidth(),
                            horizontalArrangement = Arrangement.SpaceBetween,
                            verticalAlignment = Alignment.CenterVertically,
                        ) {
                            Text("Allow incoming files", color = Color(0xFFDDE5F2), fontSize = 12.sp)
                            Switch(
                                checked = allowIncomingFiles,
                                onCheckedChange = { allow ->
                                    allowIncomingFiles = allow
                                    scope.launch(Dispatchers.IO) { setAllowIncomingFiles(allow) }
                                },
                            )
                        }

                        Row(
                            modifier = Modifier.fillMaxWidth(),
                            horizontalArrangement = Arrangement.SpaceBetween,
                            verticalAlignment = Alignment.CenterVertically,
                        ) {
                            Column(modifier = Modifier.weight(1f).padding(end = 6.dp)) {
                                Text("Clipboard sync (Text & Image)", color = Color(0xFFDDE5F2), fontSize = 12.sp)
                                val clipSummary = clipboardStatus.lastSummary.ifEmpty { "Ready" }
                                val dirPrefix = when (clipboardStatus.lastDirection) {
                                    "send" -> "↑ "
                                    "receive" -> "↓ "
                                    else -> ""
                                }
                                Text(
                                    text = "$dirPrefix$clipSummary",
                                    color = Color(0xFFA0AEC0),
                                    fontSize = 10.sp,
                                    maxLines = 1,
                                )
                            }
                            Row(
                                horizontalArrangement = Arrangement.spacedBy(6.dp),
                                verticalAlignment = Alignment.CenterVertically,
                            ) {
                                OutlinedButton(
                                    contentPadding = PaddingValues(horizontal = 8.dp, vertical = 2.dp),
                                    enabled = allowClipboardSync,
                                    onClick = { pushLocalClipboard(true) },
                                ) {
                                    Text("Push Clip", fontSize = 11.sp)
                                }
                                Switch(
                                    checked = allowClipboardSync,
                                    onCheckedChange = { allow ->
                                        allowClipboardSync = allow
                                        scope.launch(Dispatchers.IO) { setAllowClipboardSync(allow) }
                                    },
                                )
                            }
                        }

                        if (clipboardStatus.remoteFileCount > 0u) {
                            val filePreview = clipboardStatus.remoteFileNames.take(3).joinToString(", ")
                            Row(
                                modifier = Modifier.fillMaxWidth(),
                                horizontalArrangement = Arrangement.SpaceBetween,
                                verticalAlignment = Alignment.CenterVertically,
                            ) {
                                Text(
                                    text = "Remote clipboard: $filePreview",
                                    color = Color(0xFF7CC8FF),
                                    fontSize = 11.sp,
                                    maxLines = 1,
                                    modifier = Modifier.weight(1f).padding(end = 6.dp),
                                )
                                Button(
                                    contentPadding = PaddingValues(horizontal = 10.dp, vertical = 4.dp),
                                    onClick = {
                                        scope.launch {
                                            val res = withContext(Dispatchers.IO) {
                                                runCatching { pullRemoteClipboardFiles() }
                                            }
                                            res.onSuccess { names ->
                                                onExportFeedback(
                                                    "Pulled ${names.size} file(s) to Inbox: ${names.joinToString(", ")}",
                                                )
                                            }.onFailure { err ->
                                                onExportFeedback("Pull failed: ${err.message}")
                                            }
                                        }
                                    },
                                ) {
                                    Text("Pull Files (${clipboardStatus.remoteFileCount})", fontSize = 11.sp)
                                }
                            }
                        }

                        Column(
                            modifier = Modifier
                                .fillMaxWidth()
                                .heightIn(max = 260.dp)
                                .verticalScroll(rememberScrollState()),
                            verticalArrangement = Arrangement.spacedBy(8.dp),
                        ) {
                            if (fileTransfers.isEmpty()) {
                                Text(
                                    "No transfers yet. Tap 'Send File' or send from the host.",
                                    color = Color(0xFFA0AEC0),
                                    fontSize = 12.sp,
                                )
                            } else {
                                for (t in fileTransfers) {
                                    Surface(
                                        color = Color(0xFF1E2634),
                                        shape = RoundedCornerShape(8.dp),
                                        modifier = Modifier.fillMaxWidth(),
                                    ) {
                                        Column(
                                            modifier = Modifier.padding(10.dp),
                                            verticalArrangement = Arrangement.spacedBy(4.dp),
                                        ) {
                                            val dirTag = if (t.direction == "send") "↑ Send" else "↓ Recv"
                                            Row(
                                                modifier = Modifier.fillMaxWidth(),
                                                horizontalArrangement = Arrangement.SpaceBetween,
                                                verticalAlignment = Alignment.CenterVertically,
                                            ) {
                                                Text(
                                                    text = "$dirTag ${t.fileName}",
                                                    color = Color.White,
                                                    fontWeight = FontWeight.SemiBold,
                                                    fontSize = 12.sp,
                                                    maxLines = 1,
                                                    modifier = Modifier.weight(1f),
                                                )
                                                Text(
                                                    text = t.status.uppercase(),
                                                    fontSize = 10.sp,
                                                    color = when (t.status) {
                                                        "completed" -> Color(0xFF4CD97B)
                                                        "failed", "cancelled" -> Color(0xFFFF7A7A)
                                                        else -> Color(0xFF7CC8FF)
                                                    },
                                                )
                                            }
                                            val frac = when {
                                                t.status == "completed" -> 1f
                                                t.totalBytes == 0uL -> 0f
                                                else -> (t.transferredBytes.toFloat() / t.totalBytes.toFloat()).coerceIn(0f, 1f)
                                            }
                                            LinearProgressIndicator(
                                                progress = { frac },
                                                modifier = Modifier.fillMaxWidth(),
                                            )
                                            val resumeTag = if (t.resumedBytes > 0uL) {
                                                " (Resumed ${formatByteCount(t.resumedBytes)})"
                                            } else {
                                                ""
                                            }
                                            Text(
                                                text = "${formatByteCount(t.transferredBytes)} / ${formatByteCount(t.totalBytes)} · ${formatSpeedCount(t.speedBps)}$resumeTag",
                                                fontFamily = FontFamily.Monospace,
                                                fontSize = 10.sp,
                                                color = Color(0xFFC8D4E6),
                                            )
                                            if (t.error.isNotEmpty()) {
                                                Text(t.error, color = Color(0xFFFF7A7A), fontSize = 11.sp)
                                            }
                                            val active = t.status == "hashing" || t.status == "in_progress" || t.status == "verifying"
                                            if (active) {
                                                OutlinedButton(
                                                    contentPadding = PaddingValues(horizontal = 8.dp, vertical = 2.dp),
                                                    onClick = { scope.launch(Dispatchers.IO) { cancelFileTransfer(t.transferId) } },
                                                ) {
                                                    Text("Cancel", fontSize = 11.sp)
                                                }
                                            } else if (t.status == "completed" && t.savedPath.isNotEmpty()) {
                                                OutlinedButton(
                                                    contentPadding = PaddingValues(horizontal = 8.dp, vertical = 2.dp),
                                                    onClick = {
                                                        scope.launch {
                                                            val res = withContext(Dispatchers.IO) {
                                                                LogExporter.saveFileToDownloads(
                                                                    context,
                                                                    File(t.savedPath),
                                                                    t.fileName,
                                                                )
                                                            }
                                                            res.onSuccess { onExportFeedback("Saved to $it") }
                                                                .onFailure { onExportFeedback("Save failed: ${it.message}") }
                                                        }
                                                    },
                                                ) {
                                                    Text("Save to Downloads", fontSize = 11.sp)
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
        }

        // Docked Modifier & Quick-Keys Bar (shown automatically with soft keyboard or toggled by "Keys")
        if (showKeysBar || imeOpen) {
            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .background(Color(0xFF141923))
                    .horizontalScroll(rememberScrollState())
                    .padding(horizontal = 8.dp, vertical = 6.dp),
                horizontalArrangement = Arrangement.spacedBy(6.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                KeyChip(
                    label = if (imeOpen) "Hide KB" else "Soft KB",
                    active = imeOpen,
                    onClick = {
                        if (imeOpen) {
                            kbOpenedManually = false
                            kbOpenedByAuto = false
                            inputViewRef?.hideSoftKeyboard()
                        } else {
                            kbOpenedManually = true
                            kbOpenedByAuto = false
                            inputViewRef?.showSoftKeyboard()
                        }
                    },
                )

                for (modKey in MODIFIER_KEYS) {
                    val active = latchedMods[modKey.hidUsage] == true
                    KeyChip(
                        label = modKey.label,
                        active = active,
                        onClick = {
                            val next = !active
                            latchedMods[modKey.hidUsage] = next
                            sendKeyHid(modKey.hidUsage, next)
                        },
                    )
                }

                KeyChip(
                    label = "Alt+Tab",
                    active = false,
                    onClick = {
                        sendKeyHid(0xE2u, true)
                        sendKeyHid(0x2Bu, true)
                        sendKeyHid(0x2Bu, false)
                        sendKeyHid(0xE2u, false)
                        releaseLatchedModifiers()
                    },
                )

                KeyChip(
                    label = "Win+D",
                    active = false,
                    onClick = {
                        sendKeyHid(0xE3u, true)
                        sendKeyHid(0x07u, true)
                        sendKeyHid(0x07u, false)
                        sendKeyHid(0xE3u, false)
                        releaseLatchedModifiers()
                    },
                )

                for (qk in QUICK_KEYS) {
                    KeyChip(
                        label = qk.label,
                        active = false,
                        onClick = {
                            sendKeyHid(qk.hidUsage, true)
                            sendKeyHid(qk.hidUsage, false)
                            releaseLatchedModifiers()
                        },
                    )
                }
            }
        }
    }
}

@Composable
private fun KeyChip(
    label: String,
    active: Boolean,
    onClick: () -> Unit,
) {
    Surface(
        onClick = onClick,
        shape = RoundedCornerShape(6.dp),
        color = if (active) MaterialTheme.colorScheme.primary else Color(0xFF212A39),
        border = BorderStroke(
            width = 1.dp,
            color = if (active) MaterialTheme.colorScheme.primary else Color(0xFF39465D),
        ),
    ) {
        Text(
            text = label,
            color = Color.White,
            fontSize = 12.sp,
            fontWeight = if (active) FontWeight.Bold else FontWeight.Medium,
            modifier = Modifier.padding(horizontal = 10.dp, vertical = 6.dp),
        )
    }
}

private fun formatByteCount(bytes: ULong): String {
    val b = bytes.toDouble()
    return when {
        b >= 1024.0 * 1024.0 * 1024.0 -> "%.2f GB".format(b / (1024.0 * 1024.0 * 1024.0))
        b >= 1024.0 * 1024.0 -> "%.2f MB".format(b / (1024.0 * 1024.0))
        b >= 1024.0 -> "%.1f KB".format(b / 1024.0)
        else -> "$bytes B"
    }
}

private fun formatSpeedCount(bps: ULong): String =
    if (bps == 0uL) "--" else "${formatByteCount(bps)}/s"
