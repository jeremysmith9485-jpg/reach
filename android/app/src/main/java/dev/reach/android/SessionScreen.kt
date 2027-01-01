package dev.reach.android

import android.Manifest
import android.app.Activity
import android.content.ClipboardManager
import android.content.Context
import android.content.ContextWrapper
import android.content.pm.ActivityInfo
import android.content.pm.PackageManager
import android.media.AudioManager
import android.net.Uri
import android.os.Build
import android.view.HapticFeedbackConstants
import android.view.WindowManager
import androidx.activity.compose.BackHandler
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.animation.slideInVertically
import androidx.compose.animation.slideOutVertically
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.background
import androidx.compose.foundation.gestures.awaitEachGesture
import androidx.compose.foundation.gestures.awaitFirstDown
import androidx.compose.foundation.gestures.waitForUpOrCancellation
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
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
import androidx.compose.foundation.layout.offset
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.systemBarsPadding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.rounded.Add
import androidx.compose.material.icons.rounded.AspectRatio
import androidx.compose.material.icons.rounded.CallEnd
import androidx.compose.material.icons.rounded.Cast
import androidx.compose.material.icons.rounded.Close
import androidx.compose.material.icons.rounded.Delete
import androidx.compose.material.icons.rounded.DesktopWindows
import androidx.compose.material.icons.rounded.Edit
import androidx.compose.material.icons.rounded.ExpandLess
import androidx.compose.material.icons.rounded.FitScreen
import androidx.compose.material.icons.rounded.FolderOpen
import androidx.compose.material.icons.rounded.Keyboard
import androidx.compose.material.icons.rounded.KeyboardHide
import androidx.compose.material.icons.rounded.Mic
import androidx.compose.material.icons.rounded.MicOff
import androidx.compose.material.icons.rounded.Mouse
import androidx.compose.material.icons.rounded.PictureInPictureAlt
import androidx.compose.material.icons.rounded.PlayArrow
import androidx.compose.material.icons.rounded.RestartAlt
import androidx.compose.material.icons.rounded.SaveAlt
import androidx.compose.material.icons.rounded.SpaceBar
import androidx.compose.material.icons.rounded.SportsEsports
import androidx.compose.material.icons.rounded.TouchApp
import androidx.compose.material.icons.rounded.Tune
import androidx.compose.material.icons.rounded.VolumeOff
import androidx.compose.material.icons.rounded.VolumeUp
import androidx.compose.material.icons.rounded.ZoomIn
import androidx.compose.material.icons.rounded.ZoomOut
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.AssistChip
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.Card
import androidx.compose.material3.CardDefaults
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.FilterChip
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.ModalBottomSheet
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Slider
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.rememberModalBottomSheetState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableLongStateOf
import androidx.compose.runtime.mutableStateMapOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.layout.onSizeChanged
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalView
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.compose.ui.viewinterop.AndroidView
import androidx.core.content.ContextCompat
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.delay
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import uniffi.reach_android.CaptureSourcesSnapshot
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
import uniffi.reach_android.launchHostApp
import uniffi.reach_android.pollCursorUpdates
import uniffi.reach_android.pullRemoteClipboardFiles
import uniffi.reach_android.refreshCaptureSources
import uniffi.reach_android.requestDisplayResize
import uniffi.reach_android.restartHostPc
import uniffi.reach_android.selectCaptureMonitor
import uniffi.reach_android.selectCaptureWindow
import uniffi.reach_android.sendClipboardImagePng
import uniffi.reach_android.sendClipboardText
import uniffi.reach_android.sendFileFromPath
import uniffi.reach_android.sendKeyHid
import uniffi.reach_android.sendMouseRel
import uniffi.reach_android.sendReleaseAll
import uniffi.reach_android.sendSharedFileFromPath
import uniffi.reach_android.setAllowClipboardSync
import uniffi.reach_android.setAllowIncomingFiles
import uniffi.reach_android.setAudioMuted
import uniffi.reach_android.setCursorForwarding
import uniffi.reach_android.setMicEnabled
import uniffi.reach_android.setMicPttHeld
import uniffi.reach_android.setMicPttMode
import uniffi.reach_android.setMouseModePolicy
import uniffi.reach_android.setSessionDisplayScale
import uniffi.reach_android.setSessionLiveResize
import uniffi.reach_android.setSessionTargetFps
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

private data class QuickKeySpec(
    val label: String,
    val hidUsage: UInt,
    val accessibleName: String = label,
)

private val MODIFIER_KEYS = listOf(
    QuickKeySpec("Ctrl", 0xE0u, "Control modifier"),
    QuickKeySpec("Alt", 0xE2u, "Alt modifier"),
    QuickKeySpec("Shift", 0xE1u, "Shift modifier"),
    QuickKeySpec("Win", 0xE3u, "Windows key modifier"),
)

private val QUICK_KEYS = listOf(
    QuickKeySpec("Esc", 0x29u, "Escape"),
    QuickKeySpec("Tab", 0x2Bu, "Tab"),
    QuickKeySpec("Del", 0x4Cu, "Delete"),
    QuickKeySpec("↑", 0x52u, "Up arrow"),
    QuickKeySpec("↓", 0x51u, "Down arrow"),
    QuickKeySpec("←", 0x50u, "Left arrow"),
    QuickKeySpec("→", 0x4Fu, "Right arrow"),
    QuickKeySpec("Home", 0x4Au, "Home"),
    QuickKeySpec("End", 0x4Du, "End"),
    QuickKeySpec("PgUp", 0x4Bu, "Page Up"),
    QuickKeySpec("PgDn", 0x4Eu, "Page Down"),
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
@OptIn(ExperimentalMaterial3Api::class, ExperimentalLayoutApi::class)
@Composable
fun SessionScreen(
    ticketCode: String,
    hostName: String,
    initialLaunchAppId: String = "",
    supportedCodecs: List<String>,
    pendingSharedUris: List<Uri> = emptyList(),
    pendingSharedText: String? = null,
    onSharedConsumed: () -> Unit = {},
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
    onPairRequested: (String) -> Unit,
    onExportFeedback: (String) -> Unit,
    onDisconnect: () -> Unit,
) {
    val context = LocalContext.current
    val hostView = LocalView.current
    val activity = remember(context) { context.findActivity() }
    val scope = rememberCoroutineScope()
    val ext = ReachColors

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

    val transformController = remember(ticketCode) { ViewportTransformController() }
    var toolbarExpanded by remember { mutableStateOf(true) }
    var toolbarActivityEpoch by remember { mutableIntStateOf(0) }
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
    val sessionCursorForwarding = cursorMode != TrackpadCursorMode.HOST_VIDEO
    var lastSentCursorForwarding by remember(ticketCode) { mutableStateOf<Boolean?>(null) }
    var orientationLock by remember {
        mutableStateOf(ReachThemePrefs.loadOrientationLock(context))
    }
    var resolutionPreset by remember {
        mutableStateOf(ReachThemePrefs.loadResolutionPreset(context))
    }
    var macroHaptics by remember {
        mutableStateOf(ReachThemePrefs.loadMacroHaptics(context))
    }
    var showControlsSheet by remember { mutableStateOf(false) }
    var showHud by remember { mutableStateOf(false) }
    var audioMuted by remember { mutableStateOf(false) }
    var micEnabled by remember(ticketCode) { mutableStateOf(false) }
    var micPushToTalk by remember { mutableStateOf(ReachThemePrefs.loadMicPushToTalk(context)) }
    var pttHeld by remember(ticketCode) { mutableStateOf(false) }
    var showRestartConfirmDialog by remember { mutableStateOf(false) }
    var touchMode by remember { mutableStateOf(TouchInputMode.TRACKPAD) }
    var mousePolicy by remember { mutableStateOf("auto") }
    var targetFps by remember(ticketCode) { mutableIntStateOf(0) }
    var targetFpsSynced by remember(ticketCode) { mutableStateOf(false) }
    var displayScalePct by remember(ticketCode) { mutableIntStateOf(0) }
    var displayScaleSynced by remember(ticketCode) { mutableStateOf(false) }
    var liveResizeEnabled by remember(ticketCode) { mutableStateOf(true) }
    var liveResizeSynced by remember(ticketCode) { mutableStateOf(false) }
    var lastImeActiveMs by remember(ticketCode) { mutableLongStateOf(0L) }
    var showKeysBar by remember { mutableStateOf(false) }
    var pointerCaptured by remember { mutableStateOf(false) }
    var hasRenderedVideo by remember(ticketCode) { mutableStateOf(false) }
    var lastHandledTextSeq by remember(ticketCode) { mutableStateOf(0u) }
    var lastHandledLaunchSeq by remember(ticketCode) { mutableStateOf(0u) }
    var kbOpenedByAuto by remember(ticketCode) { mutableStateOf(false) }
    var kbOpenedManually by remember(ticketCode) { mutableStateOf(false) }
    var inputViewRef by remember { mutableStateOf<ReachInputOverlayView?>(null) }
    var gamepadCount by remember(ticketCode) { mutableIntStateOf(0) }
    val isViewOnly = snapshot?.hostAllowInput == false
    val allowMicGamepads = snapshot?.hostAllowMicGamepads != false
    var virtualGamepadRequested by remember(ticketCode) { mutableStateOf(false) }
    var virtualGamepadVisible by remember(ticketCode) { mutableStateOf(false) }
    val showVirtualGamepad = virtualGamepadVisible && !isViewOnly && allowMicGamepads && snapshot?.state == "streaming"
    val portraitHandheldMode = isPortraitHandheldMode(viewportW, viewportH, showVirtualGamepad)
    val presetViewport = remember(viewportW, viewportH, densityDpi, resolutionPreset, portraitHandheldMode) {
        if (viewportW > 0 && viewportH > 0) {
            computeSessionViewport(viewportW, viewportH, densityDpi, resolutionPreset, portraitHandheldMode)
        } else {
            null
        }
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
    var controllerProfiles by remember {
        mutableStateOf(ReachThemePrefs.loadControllerProfiles(context))
    }
    var activeProfileId by remember(ticketCode, initialLaunchAppId) {
        val loaded = ReachThemePrefs.loadControllerProfiles(context)
        val savedId = ReachThemePrefs.loadActiveControllerProfileId(context)
        mutableStateOf(resolveProfileForApp(loaded, savedId, initialLaunchAppId).id)
    }
    var activeAppContextId by remember(ticketCode) { mutableStateOf(initialLaunchAppId) }
    var editLayoutMode by remember(ticketCode) { mutableStateOf(false) }
    var showNewProfileDialog by remember { mutableStateOf(false) }
    var newProfileNameInput by remember { mutableStateOf("") }
    var lastNotifMuteSeq by remember { mutableLongStateOf(AndroidClientKeepAliveService.muteToggleRequestedSeq) }
    var lastNotifDiscSeq by remember { mutableLongStateOf(AndroidClientKeepAliveService.disconnectRequestedSeq) }
    var savedTransformBeforePip by remember(ticketCode) { mutableStateOf<ViewportTransform?>(null) }
    var lastHandledPipMuteSeq by remember(ticketCode) { mutableIntStateOf(pipMuteToggleSeq) }
    var lastHandledPipDiscSeq by remember(ticketCode) { mutableIntStateOf(pipDisconnectSeq) }

    val activeProfile = remember(controllerProfiles, activeProfileId) {
        controllerProfiles.firstOrNull { it.id == activeProfileId } ?: controllerProfiles.firstOrNull() ?: defaultControllerProfiles().first()
    }

    fun updateActiveProfile(transform: (TouchControllerProfile) -> TouchControllerProfile) {
        val nextList = controllerProfiles.map { if (it.id == activeProfile.id) transform(it) else it }
        controllerProfiles = nextList
        ReachThemePrefs.saveControllerProfiles(context, nextList)
    }

    val gamepadManager = remember(ticketCode) {
        AndroidGamepadManager(
            context = context,
            onCountChanged = { count -> gamepadCount = count },
            onVirtualPadVisibleChanged = { visible -> virtualGamepadVisible = visible },
        )
    }
    val gyroBridge = remember(ticketCode) {
        AndroidGyroSensorBridge(
            context = context,
            getDisplayRotation = {
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                    context.display?.rotation ?: GyroAimMath.ROT_0
                } else {
                    activity?.windowManager?.defaultDisplay?.rotation ?: GyroAimMath.ROT_0
                }
            },
            getLeftTrigger = { gamepadManager.currentPrimaryLeftTrigger() },
            onStickDelta = { rx, ry -> gamepadManager.updateGyroStickDelta(rx, ry) },
            onMouseDelta = { dx, dy -> sendMouseRel(dx, dy) },
        )
    }
    var showFilesPanel by remember { mutableStateOf(false) }
    var showDisplayDialog by remember { mutableStateOf(false) }
    var captureSources by remember(ticketCode) { mutableStateOf<CaptureSourcesSnapshot?>(null) }
    var fileTransfers by remember { mutableStateOf<List<FileTransferInfo>>(emptyList()) }
    var allowIncomingFiles by remember { mutableStateOf(getAllowIncomingFiles()) }
    var allowClipboardSync by remember { mutableStateOf(getAllowClipboardSync()) }
    var clipboardStatus by remember { mutableStateOf(getClipboardStatus()) }
    var suppressLocalClipUntilMs by remember { mutableLongStateOf(0L) }
    var arrivalToastTransfer by remember { mutableStateOf<FileTransferInfo?>(null) }
    val seenCompletedReceiveIds = remember(ticketCode) { mutableSetOf<ULong>() }
    var firstTransferPollDone by remember(ticketCode) { mutableStateOf(false) }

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
        onSuppressAutoPip(false)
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
        onSuppressAutoPip(false)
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

    fun triggerMacro(macro: SessionMacro, closeSheet: Boolean = false) {
        if (closeSheet) {
            showControlsSheet = false
        }
        if (macroHaptics) {
            hostView.performHapticFeedback(HapticFeedbackConstants.KEYBOARD_TAP)
        }
        releaseLatchedModifiers()
        scope.launch(Dispatchers.IO) {
            if (macro.syncClipboardFirst) {
                val clip = ClipboardHelper.readCurrentClip(context)
                when (clip) {
                    is LocalClip.Text -> runCatching { sendClipboardText(clip.text) }
                    is LocalClip.PngBytes -> runCatching { sendClipboardImagePng(clip.bytes) }
                    null -> {}
                }
                delay(75)
            }
            for (usage in macro.hidChord) {
                sendKeyHid(usage, true)
            }
            delay(25)
            withContext(NonCancellable) {
                for (usage in macro.hidChord.asReversed()) {
                    sendKeyHid(usage, false)
                }
            }
        }
    }

    val imeInsetPx = WindowInsets.ime.getBottom(LocalDensity.current)
    val imeOpen = imeInsetPx > 0

    LaunchedEffect(imeInsetPx) {
        if (imeInsetPx > 0) {
            lastImeActiveMs = System.currentTimeMillis()
        }
    }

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

    LaunchedEffect(snapshot?.lastAppLaunchSeq) {
        val snapNow = snapshot ?: return@LaunchedEffect
        val seq = snapNow.lastAppLaunchSeq
        if (seq != 0u && seq != lastHandledLaunchSeq) {
            lastHandledLaunchSeq = seq
            if (snapNow.lastAppLaunchMsg.isNotEmpty()) {
                onExportFeedback(snapNow.lastAppLaunchMsg)
            }
        }
    }

    BackHandler {
        releaseLatchedModifiers()
        stopSession()
        onDisconnect()
    }

    DisposableEffect(activity, orientationLock) {
        val requested = when (orientationLock) {
            OrientationLockMode.AUTO -> ActivityInfo.SCREEN_ORIENTATION_UNSPECIFIED
            OrientationLockMode.LANDSCAPE -> ActivityInfo.SCREEN_ORIENTATION_SENSOR_LANDSCAPE
            OrientationLockMode.PORTRAIT -> ActivityInfo.SCREEN_ORIENTATION_SENSOR_PORTRAIT
        }
        activity?.requestedOrientation = requested
        onDispose { }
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
        AndroidClientKeepAliveService.startOrUpdate(context, hostName, audioMuted)
        onDispose {
            onUpdatePipState(false, 16, 9, 16, 9, false, false)
            onSuppressAutoPip(false)
            gyroBridge.stop()
            AndroidClientKeepAliveService.stop(context)
            pttHeld = false
            setMicPttHeld(false)
            setMicEnabled(false)
            gamepadManager.stop()
            cm?.removePrimaryClipChangedListener(clipListener)
            releaseLatchedModifiers()
            sendReleaseAll()
            activity?.window?.clearFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
            activity?.volumeControlStream = prevVolumeStream
            activity?.requestedOrientation = ActivityInfo.SCREEN_ORIENTATION_UNSPECIFIED
            stopSession()
        }
    }

    LaunchedEffect(
        snapshot?.state,
        snapshot?.streamWidth,
        snapshot?.streamHeight,
        viewportW,
        viewportH,
        pipEnabled,
        audioMuted,
    ) {
        val isStreaming = snapshot?.state == "streaming"
        onUpdatePipState(
            isStreaming,
            snapshot?.streamWidth?.toInt() ?: 0,
            snapshot?.streamHeight?.toInt() ?: 0,
            viewportW.coerceAtLeast(16),
            viewportH.coerceAtLeast(9),
            pipEnabled,
            audioMuted,
        )
        if (isStreaming) {
            AndroidClientKeepAliveService.startOrUpdate(context, hostName, audioMuted)
        }
    }

    LaunchedEffect(isInPipMode) {
        if (isInPipMode) {
            showControlsSheet = false
            showFilesPanel = false
            showDisplayDialog = false
            editLayoutMode = false
            savedTransformBeforePip = transformController.transform
            transformController.reset()
        } else {
            val prev = savedTransformBeforePip
            savedTransformBeforePip = null
            if (prev != null) {
                transformController.applyTransform(prev)
            }
        }
    }

    LaunchedEffect(pipMuteToggleSeq) {
        if (pipMuteToggleSeq != lastHandledPipMuteSeq) {
            lastHandledPipMuteSeq = pipMuteToggleSeq
            val next = !audioMuted
            audioMuted = next
            scope.launch(Dispatchers.IO) { setAudioMuted(next) }
            AndroidClientKeepAliveService.startOrUpdate(context, hostName, next)
        }
    }

    LaunchedEffect(pipDisconnectSeq) {
        if (pipDisconnectSeq != lastHandledPipDiscSeq) {
            lastHandledPipDiscSeq = pipDisconnectSeq
            releaseLatchedModifiers()
            stopSession()
            onDisconnect()
        }
    }

    LaunchedEffect(
        activeProfile.gyroMode,
        activeProfile.gyroTarget,
        activeProfile.gyroSensitivity,
        activeProfile.gyroInvertY,
        activeProfile.stickDeadzone,
        snapshot?.state,
        isInPipMode,
        isViewOnly,
        allowMicGamepads,
    ) {
        gamepadManager.setConfiguredStickDeadzone(activeProfile.stickDeadzone)
        gyroBridge.configure(
            active = snapshot?.state == "streaming" && !isInPipMode && !isViewOnly && allowMicGamepads,
            mode = activeProfile.gyroMode,
            target = activeProfile.gyroTarget,
            sensitivity = activeProfile.gyroSensitivity,
            invertY = activeProfile.gyroInvertY,
        )
    }

    val densityVal = LocalDensity.current.density
    val keysBarHeightPx = with(LocalDensity.current) { 60.dp.roundToPx() }
    val portraitTopLockFraction = computePortraitTopLockFraction(
        viewportW = viewportW,
        viewportH = viewportH,
        density = densityVal,
        virtualGamepadVisible = showVirtualGamepad,
        imeInsetPx = imeInsetPx,
        keysBarHeightPx = if (imeOpen || showKeysBar) keysBarHeightPx else 0,
    )

    LaunchedEffect(portraitTopLockFraction) {
        transformController.topLockFraction = portraitTopLockFraction
        inputViewRef?.syncAfterViewportBoundsChange()
    }

    LaunchedEffect(portraitHandheldMode) {
        if (portraitHandheldMode) {
            transformController.reset()
        }
        inputViewRef?.virtualGamepadActive = showVirtualGamepad
    }

    LaunchedEffect(ticketCode, viewportW, viewportH, resolutionPreset, portraitHandheldMode, liveResizeEnabled, imeInsetPx, isInPipMode) {
        if (isInPipMode) return@LaunchedEffect
        val pv = presetViewport ?: return@LaunchedEffect
        if (!started) {
            started = true
            lastSentCursorForwarding = sessionCursorForwarding
            val res = withContext(Dispatchers.IO) {
                runCatching {
                    startSession(
                        ticketCode = ticketCode,
                        widthPx = pv.widthPx.toUInt(),
                        heightPx = pv.heightPx.toUInt(),
                        densityDpi = pv.effectiveDensityDpi.toUInt(),
                        refreshHz = refreshHz,
                        supportedCodecs = supportedCodecs,
                        cursorForwarding = sessionCursorForwarding,
                        initialLaunchApp = initialLaunchAppId,
                    )
                }
            }
            res.onSuccess {
                snapshot = it
                if (!liveResizeSynced) {
                    liveResizeEnabled = it.liveResize
                    liveResizeSynced = true
                }
                if (!targetFpsSynced) {
                    targetFps = it.targetFps.toInt()
                    targetFpsSynced = true
                }
                if (!displayScaleSynced) {
                    displayScalePct = it.displayScalePct.toInt()
                    displayScaleSynced = true
                }
            }
                .onFailure { startError = it.message ?: it.toString() }
        } else if (shouldSendAutoDisplayResize(started, liveResizeEnabled, isInPipMode, imeInsetPx, viewportW, viewportH)) {
            val hadRecentIme = lastImeActiveMs > 0L && (System.currentTimeMillis() - lastImeActiveMs) < 1200L
            delay(if (hadRecentIme) 600L else 250L)
            if (shouldSendAutoDisplayResize(started, liveResizeEnabled, isInPipMode, imeInsetPx, viewportW, viewportH)) {
                withContext(Dispatchers.IO) {
                    requestDisplayResize(
                        widthPx = pv.widthPx.toUInt(),
                        heightPx = pv.heightPx.toUInt(),
                        densityDpi = pv.effectiveDensityDpi.toUInt(),
                        refreshHz = refreshHz,
                    )
                }
            }
        }
    }

    LaunchedEffect(started, micPushToTalk) {
        if (started) {
            withContext(Dispatchers.IO) {
                setMicPttMode(micPushToTalk)
            }
        }
        if (!micPushToTalk) {
            pttHeld = false
            withContext(Dispatchers.IO) { setMicPttHeld(false) }
        }
    }

    LaunchedEffect(micEnabled, isInPipMode) {
        if (!micEnabled || isInPipMode) {
            pttHeld = false
            withContext(Dispatchers.IO) { setMicPttHeld(false) }
        }
    }

    LaunchedEffect(Unit) {
        while (isActive) {
            val s = withContext(Dispatchers.IO) { getSessionSnapshot() }
            if (s.state != "idle") {
                snapshot = s
                audioMuted = s.audioMuted
                if (!liveResizeSynced) {
                    liveResizeEnabled = s.liveResize
                    liveResizeSynced = true
                }
                if (s.decodeFps > 0u || s.rxFps > 0u) {
                    hasRenderedVideo = true
                }
            }
            fileTransfers = withContext(Dispatchers.IO) { getFileTransfers() }
            val completedReceives = fileTransfers.filter {
                it.status == "completed" && it.direction == "receive" && it.savedPath.isNotEmpty()
            }
            if (!firstTransferPollDone) {
                firstTransferPollDone = true
                completedReceives.forEach { seenCompletedReceiveIds.add(it.transferId) }
            } else {
                val fresh = completedReceives.firstOrNull { !seenCompletedReceiveIds.contains(it.transferId) }
                if (fresh != null) {
                    completedReceives.forEach { seenCompletedReceiveIds.add(it.transferId) }
                    arrivalToastTransfer = fresh
                }
            }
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
            if (AndroidClientKeepAliveService.muteToggleRequestedSeq != lastNotifMuteSeq) {
                lastNotifMuteSeq = AndroidClientKeepAliveService.muteToggleRequestedSeq
                val next = !audioMuted
                audioMuted = next
                setAudioMuted(next)
                AndroidClientKeepAliveService.startOrUpdate(context, hostName, next)
            }
            if (AndroidClientKeepAliveService.disconnectRequestedSeq != lastNotifDiscSeq) {
                lastNotifDiscSeq = AndroidClientKeepAliveService.disconnectRequestedSeq
                releaseLatchedModifiers()
                stopSession()
                onDisconnect()
                break
            }
            delay(if (micEnabled) 100L else 250L)
        }
    }

    LaunchedEffect(
        ticketCode,
        virtualGamepadRequested,
        virtualGamepadAutoHide,
        virtualGamepadHaptics,
        snapshot?.state,
    ) {
        gamepadManager.configureVirtualPad(
            enabled = virtualGamepadRequested,
            autoHideOnPhysical = virtualGamepadAutoHide,
            hapticsEnabled = virtualGamepadHaptics,
        )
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

    LaunchedEffect(ticketCode, snapshot?.state, sessionCursorForwarding) {
        while (isActive && snapshot?.state == "streaming" && sessionCursorForwarding) {
            val updates = withContext(Dispatchers.IO) { pollCursorUpdates() }
            if (updates.isNotEmpty()) {
                inputViewRef?.applyCursorUpdates(updates)
            }
            delay(33)
        }
    }

    // Auto-hide the floating toolbar 4s after launch/interaction while streaming cleanly.
    LaunchedEffect(
        toolbarExpanded,
        toolbarActivityEpoch,
        autoHideToolbar,
        hasRenderedVideo,
        showControlsSheet,
        showFilesPanel,
        showDisplayDialog,
    ) {
        if (autoHideToolbar && toolbarExpanded && hasRenderedVideo &&
            !showControlsSheet && !showFilesPanel && !showDisplayDialog
        ) {
            delay(4000)
            toolbarExpanded = false
        }
    }

    // Auto-dismiss incoming file toast after 5 seconds.
    LaunchedEffect(arrivalToastTransfer?.transferId) {
        if (arrivalToastTransfer != null) {
            delay(5000)
            arrivalToastTransfer = null
        }
    }

    val liveTarget = remember(presetViewport, refreshHz) {
        presetViewport?.let { pv ->
            computeAndroidDisplayTarget(
                pv.widthPx.toUInt(),
                pv.heightPx.toUInt(),
                pv.effectiveDensityDpi.toUInt(),
                refreshHz,
            )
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
            title = { Text("Monitor & App Windows", fontWeight = FontWeight.Bold) },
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
                                            transformController.reset()
                                            scope.launch(Dispatchers.IO) { selectCaptureMonitor(m.id) }
                                            showDisplayDialog = false
                                        },
                                        modifier = Modifier.fillMaxWidth().heightIn(min = 48.dp),
                                    ) {
                                        Text(label, fontSize = 12.sp)
                                    }
                                } else {
                                    OutlinedButton(
                                        onClick = {
                                            transformController.reset()
                                            scope.launch(Dispatchers.IO) { selectCaptureMonitor(m.id) }
                                            showDisplayDialog = false
                                        },
                                        modifier = Modifier.fillMaxWidth().heightIn(min = 48.dp),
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
                                            transformController.reset()
                                            scope.launch(Dispatchers.IO) { selectCaptureWindow(w.hwnd) }
                                            showDisplayDialog = false
                                        },
                                        modifier = Modifier.fillMaxWidth().heightIn(min = 48.dp),
                                    ) {
                                        Text(label, fontSize = 12.sp)
                                    }
                                } else {
                                    OutlinedButton(
                                        onClick = {
                                            transformController.reset()
                                            scope.launch(Dispatchers.IO) { selectCaptureWindow(w.hwnd) }
                                            showDisplayDialog = false
                                        },
                                        modifier = Modifier.fillMaxWidth().heightIn(min = 48.dp),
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
                    modifier = Modifier.heightIn(min = 44.dp),
                ) {
                    Text("Refresh")
                }
            },
            dismissButton = {
                TextButton(
                    onClick = { showDisplayDialog = false },
                    modifier = Modifier.heightIn(min = 44.dp),
                ) {
                    Text("Close")
                }
            },
        )
    }

    val snap = snapshot
    val activeTransferCount = fileTransfers.count {
        it.status == "hashing" || it.status == "in_progress" || it.status == "verifying"
    }
    val curZoom = transformController.transform.zoom

    if (showNewProfileDialog) {
        AlertDialog(
            onDismissRequest = { showNewProfileDialog = false },
            title = { Text("Save Controller Profile") },
            text = {
                OutlinedTextField(
                    value = newProfileNameInput,
                    onValueChange = { newProfileNameInput = it },
                    label = { Text("Profile name") },
                    singleLine = true,
                    modifier = Modifier.fillMaxWidth(),
                )
            },
            confirmButton = {
                Button(
                    onClick = {
                        val trimmed = newProfileNameInput.trim().ifBlank { "Custom ${controllerProfiles.size + 1}" }
                        val newId = "custom_${System.currentTimeMillis()}"
                        val copy = activeProfile.copy(id = newId, name = trimmed, linkedAppId = activeAppContextId)
                        val nextList = controllerProfiles + copy
                        controllerProfiles = nextList
                        activeProfileId = newId
                        ReachThemePrefs.saveControllerProfiles(context, nextList)
                        ReachThemePrefs.saveActiveControllerProfileId(context, newId)
                        newProfileNameInput = ""
                        showNewProfileDialog = false
                    },
                ) {
                    Text("Save")
                }
            },
            dismissButton = {
                TextButton(onClick = { showNewProfileDialog = false }) { Text("Cancel") }
            },
        )
    }

    if (showRestartConfirmDialog) {
        AlertDialog(
            onDismissRequest = { showRestartConfirmDialog = false },
            title = { Text("Restart $hostName?", fontWeight = FontWeight.Bold) },
            text = {
                Text(
                    "Reach will ask Windows to close open apps gracefully and restart. " +
                        "This device will wait up to 90 seconds to auto-reconnect back to the Windows login screen " +
                        "(remote login-screen unlock requires the ReachHost background service).",
                )
            },
            confirmButton = {
                Button(
                    colors = ButtonDefaults.buttonColors(
                        containerColor = MaterialTheme.colorScheme.error,
                        contentColor = MaterialTheme.colorScheme.onError,
                    ),
                    onClick = {
                        showRestartConfirmDialog = false
                        showControlsSheet = false
                        scope.launch(Dispatchers.IO) {
                            val ok = runCatching { restartHostPc() }.getOrDefault(false)
                            withContext(Dispatchers.Main) {
                                onExportFeedback(
                                    if (ok) {
                                        "Restarting $hostName — waiting up to 90s to reconnect..."
                                    } else {
                                        "Could not send restart command to $hostName"
                                    },
                                )
                            }
                        }
                    },
                ) {
                    Text("Restart & Reconnect")
                }
            },
            dismissButton = {
                TextButton(onClick = { showRestartConfirmDialog = false }) {
                    Text("Cancel")
                }
            },
        )
    }

    if (showControlsSheet) {
        val sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true)
        ModalBottomSheet(
            onDismissRequest = { showControlsSheet = false },
            sheetState = sheetState,
            containerColor = MaterialTheme.colorScheme.surface,
        ) {
            Column(
                modifier = Modifier
                    .fillMaxWidth()
                    .verticalScroll(rememberScrollState())
                    .padding(horizontal = 20.dp, vertical = 8.dp),
                verticalArrangement = Arrangement.spacedBy(14.dp),
            ) {
                Text(
                    "Session Controls",
                    style = MaterialTheme.typography.titleLarge,
                    color = MaterialTheme.colorScheme.onSurface,
                )

                if (isViewOnly || snapshot?.hostAllowFiles == false || snapshot?.hostAllowClipboard == false || !allowMicGamepads) {
                    val restricted = buildList {
                        if (isViewOnly) add("View-Only")
                        if (snapshot?.hostAllowFiles == false) add("Files off")
                        if (snapshot?.hostAllowClipboard == false) add("Clipboard off")
                        if (!allowMicGamepads) add("Mic & Gamepads off")
                    }.joinToString(" • ")
                    Surface(
                        color = ext.warning.copy(alpha = 0.16f),
                        border = BorderStroke(1.dp, ext.warning.copy(alpha = 0.6f)),
                        shape = RoundedCornerShape(10.dp),
                        modifier = Modifier.fillMaxWidth(),
                    ) {
                        Text(
                            "Host permissions: $restricted",
                            color = ext.warning,
                            style = MaterialTheme.typography.labelMedium,
                            modifier = Modifier.padding(horizontal = 12.dp, vertical = 8.dp),
                        )
                    }
                }

                val pinnedApps = snap?.pinnedApps.orEmpty()
                if (pinnedApps.isNotEmpty() && !isViewOnly) {
                    Column(verticalArrangement = Arrangement.spacedBy(6.dp)) {
                        Text("Quick Launch on Host", style = MaterialTheme.typography.titleSmall)
                        FlowRow(
                            horizontalArrangement = Arrangement.spacedBy(8.dp),
                            verticalArrangement = Arrangement.spacedBy(4.dp),
                        ) {
                            pinnedApps.forEach { app ->
                                AssistChip(
                                    onClick = {
                                        activeAppContextId = app.id
                                        val matched = resolveProfileForApp(controllerProfiles, activeProfileId, app.id)
                                        if (matched.id != activeProfileId) {
                                            activeProfileId = matched.id
                                            ReachThemePrefs.saveActiveControllerProfileId(context, matched.id)
                                        }
                                        scope.launch(Dispatchers.IO) {
                                            launchHostApp(app.id)
                                        }
                                    },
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
                }

                // Accessible Zoom Controls (+ / - / Reset 1x)
                Column(verticalArrangement = Arrangement.spacedBy(6.dp)) {
                    Row(
                        modifier = Modifier.fillMaxWidth(),
                        horizontalArrangement = Arrangement.SpaceBetween,
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        Text("Viewport Zoom", style = MaterialTheme.typography.titleSmall)
                        Text(
                            "%.1f×".format(curZoom),
                            style = MaterialTheme.typography.labelLarge,
                            color = MaterialTheme.colorScheme.primary,
                            fontFamily = FontFamily.Monospace,
                        )
                    }
                    Row(
                        modifier = Modifier.fillMaxWidth(),
                        horizontalArrangement = Arrangement.spacedBy(8.dp),
                    ) {
                        OutlinedButton(
                            onClick = { inputViewRef?.zoomAroundCurrentCursor(1f / 1.35f) ?: transformController.zoomBy(1f / 1.35f) },
                            enabled = curZoom > 1.01f,
                            modifier = Modifier.weight(1f).heightIn(min = 48.dp),
                        ) {
                            Icon(Icons.Rounded.ZoomOut, contentDescription = "Zoom out", modifier = Modifier.size(18.dp))
                            Spacer(Modifier.width(4.dp))
                            Text("Out")
                        }
                        OutlinedButton(
                            onClick = { inputViewRef?.resetZoomKeepingCenter() ?: transformController.reset() },
                            enabled = curZoom > 1.01f,
                            modifier = Modifier.weight(1f).heightIn(min = 48.dp),
                        ) {
                            Icon(Icons.Rounded.FitScreen, contentDescription = "Reset zoom to 1x", modifier = Modifier.size(18.dp))
                            Spacer(Modifier.width(4.dp))
                            Text("1.0×")
                        }
                        Button(
                            onClick = { inputViewRef?.zoomAroundCurrentCursor(1.35f) ?: transformController.zoomBy(1.35f) },
                            enabled = curZoom < ViewportTransform.MAX_ZOOM - 0.05f,
                            modifier = Modifier.weight(1f).heightIn(min = 48.dp),
                        ) {
                            Icon(Icons.Rounded.ZoomIn, contentDescription = "Zoom in", modifier = Modifier.size(18.dp))
                            Spacer(Modifier.width(4.dp))
                            Text("In")
                        }
                    }
                    Text(
                        if (cursorMode == TrackpadCursorMode.CENTERED_PAN) {
                            "Centered Pan: Desktop slides smoothly under the centered cursor when zoomed and stops cleanly at display edges • Pinch zooms on cursor • 2-finger drag scrolls."
                        } else {
                            "Gestures: Pinch in/out to zoom • 2-finger drag scrolls (or pans in Touch mode) • 3-finger drag pans while zoomed."
                        },
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }

                HorizontalDivider(color = ext.cardBorder)

                Text("Quick Macros", style = MaterialTheme.typography.titleSmall)
                FlowRow(
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                    verticalArrangement = Arrangement.spacedBy(6.dp),
                ) {
                    SessionMacro.entries.forEach { macro ->
                        OutlinedButton(
                            onClick = { triggerMacro(macro, closeSheet = true) },
                            modifier = Modifier.heightIn(min = 48.dp),
                        ) {
                            Text(macro.label)
                        }
                    }
                }
                ReachToggleRow(
                    title = "Macro Tap Haptics",
                    subtitle = "Vibrate subtly when tapping shortcut macros",
                    checked = macroHaptics,
                    onCheckedChange = { next ->
                        macroHaptics = next
                        ReachThemePrefs.saveMacroHaptics(context, next)
                    },
                )

                HorizontalDivider(color = ext.cardBorder)

                Text("Trackpad Cursor Mode", style = MaterialTheme.typography.titleSmall)
                FlowRow(
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                    verticalArrangement = Arrangement.spacedBy(6.dp),
                ) {
                    TrackpadCursorMode.entries.forEach { mode ->
                        FilterChip(
                            selected = cursorMode == mode,
                            onClick = {
                                cursorMode = mode
                                ReachThemePrefs.saveCursorMode(context, mode)
                                val nextForwarding = mode != TrackpadCursorMode.HOST_VIDEO
                                if (started && lastSentCursorForwarding != nextForwarding) {
                                    lastSentCursorForwarding = nextForwarding
                                    scope.launch(Dispatchers.IO) { setCursorForwarding(nextForwarding) }
                                }
                            },
                            label = { Text(mode.label) },
                            modifier = Modifier.heightIn(min = 48.dp),
                        )
                    }
                }
                Text(
                    text = cursorMode.subtitle,
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )

                Text("Touch Input Mode", style = MaterialTheme.typography.titleSmall)
                FlowRow(
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                    verticalArrangement = Arrangement.spacedBy(6.dp),
                ) {
                    FilterChip(
                        selected = touchMode == TouchInputMode.TRACKPAD,
                        onClick = { touchMode = TouchInputMode.TRACKPAD },
                        leadingIcon = { Icon(Icons.Rounded.Mouse, contentDescription = null, modifier = Modifier.size(18.dp)) },
                        label = { Text("Trackpad") },
                        modifier = Modifier.heightIn(min = 48.dp),
                    )
                    FilterChip(
                        selected = touchMode == TouchInputMode.DIRECT,
                        onClick = { touchMode = TouchInputMode.DIRECT },
                        leadingIcon = { Icon(Icons.Rounded.TouchApp, contentDescription = null, modifier = Modifier.size(18.dp)) },
                        label = { Text("Direct Touch") },
                        modifier = Modifier.heightIn(min = 48.dp),
                    )
                }

                Text("Hardware Mouse Policy", style = MaterialTheme.typography.titleSmall)
                FlowRow(
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                    verticalArrangement = Arrangement.spacedBy(6.dp),
                ) {
                    listOf(
                        "auto" to "Auto",
                        "force_absolute" to "Absolute",
                        "force_relative" to "Relative (Gaming)",
                    ).forEach { (pol, label) ->
                        FilterChip(
                            selected = mousePolicy == pol,
                            onClick = {
                                mousePolicy = pol
                                scope.launch(Dispatchers.IO) { setMouseModePolicy(pol) }
                            },
                            label = { Text(label) },
                            modifier = Modifier.heightIn(min = 48.dp),
                        )
                    }
                }

                Text("Orientation Lock", style = MaterialTheme.typography.titleSmall)
                FlowRow(
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                    verticalArrangement = Arrangement.spacedBy(6.dp),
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
                Text(
                    text = orientationLock.subtitle,
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )

                ReachToggleRow(
                    title = "Auto-Resize Host Display",
                    subtitle = if (liveResizeEnabled) {
                        "Host display matches this screen size (turn OFF on phones or to keep PC native resolution)"
                    } else {
                        "Off — keeping your PC's native resolution (no automatic resizing)"
                    },
                    checked = liveResizeEnabled,
                    onCheckedChange = { next ->
                        liveResizeEnabled = next
                        liveResizeSynced = true
                        val pvNow = presetViewport
                        scope.launch(Dispatchers.IO) {
                            setSessionLiveResize(next)
                            if (next && started && pvNow != null) {
                                requestDisplayResize(
                                    widthPx = pvNow.widthPx.toUInt(),
                                    heightPx = pvNow.heightPx.toUInt(),
                                    densityDpi = pvNow.effectiveDensityDpi.toUInt(),
                                    refreshHz = refreshHz,
                                )
                            }
                        }
                    },
                )

                Text("Resolution Preset", style = MaterialTheme.typography.titleSmall)
                FlowRow(
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                    verticalArrangement = Arrangement.spacedBy(6.dp),
                ) {
                    ResolutionPreset.entries.forEach { preset ->
                        FilterChip(
                            selected = resolutionPreset == preset,
                            enabled = liveResizeEnabled,
                            onClick = {
                                resolutionPreset = preset
                                ReachThemePrefs.saveResolutionPreset(context, preset)
                                if (started && liveResizeEnabled && viewportW > 0 && viewportH > 0) {
                                    val pv = computeSessionViewport(viewportW, viewportH, densityDpi, preset, portraitHandheldMode)
                                    scope.launch(Dispatchers.IO) {
                                        requestDisplayResize(
                                            widthPx = pv.widthPx.toUInt(),
                                            heightPx = pv.heightPx.toUInt(),
                                            densityDpi = pv.effectiveDensityDpi.toUInt(),
                                            refreshHz = refreshHz,
                                        )
                                    }
                                }
                            },
                            label = { Text(preset.label) },
                            modifier = Modifier.heightIn(min = 48.dp),
                        )
                    }
                }
                Text(
                    text = if (!liveResizeEnabled) {
                        "Auto-Resize is off — enable Auto-Resize Host Display above to apply resolution presets."
                    } else if (presetViewport != null) {
                        "${presetViewport.widthPx}×${presetViewport.heightPx} • ${resolutionPreset.subtitle}"
                    } else {
                        resolutionPreset.subtitle
                    },
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )

                Text("Target Frame Rate", style = MaterialTheme.typography.titleSmall)
                FlowRow(
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                    verticalArrangement = Arrangement.spacedBy(6.dp),
                ) {
                    listOf(
                        0 to "Auto",
                        15 to "15 fps (Low BW)",
                        30 to "30 fps (Stability)",
                        60 to "60 fps",
                        120 to "120 fps",
                    ).forEach { (hz, label) ->
                        FilterChip(
                            selected = targetFps == hz,
                            onClick = {
                                targetFps = hz
                                targetFpsSynced = true
                                scope.launch(Dispatchers.IO) { setSessionTargetFps(hz.toUInt(), refreshHz) }
                            },
                            label = { Text(label) },
                            modifier = Modifier.heightIn(min = 48.dp),
                        )
                    }
                }
                val streamHzNow = snap?.streamRefreshHz ?: 0u
                Text(
                    "Active stream: ${if (streamHzNow > 0u) "$streamHzNow Hz" else "connecting"} • 15 fps caps bitrate ≤4 Mbps for low-bandwidth cellular/Wi-Fi; 30 fps reduces GPU load.",
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )

                Text("Display Scale (DPI)", style = MaterialTheme.typography.titleSmall)
                FlowRow(
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                    verticalArrangement = Arrangement.spacedBy(6.dp),
                ) {
                    listOf(
                        0 to "Auto",
                        100 to "100%",
                        125 to "125%",
                        150 to "150%",
                        175 to "175%",
                        200 to "200%",
                    ).forEach { (pct, label) ->
                        FilterChip(
                            selected = displayScalePct == pct,
                            onClick = {
                                displayScalePct = pct
                                displayScaleSynced = true
                                scope.launch(Dispatchers.IO) {
                                    val reqW = (presetViewport?.widthPx ?: viewportW).toUInt()
                                    val reqH = (presetViewport?.heightPx ?: viewportH).toUInt()
                                    val reqDpi = (presetViewport?.effectiveDensityDpi ?: densityDpi).toUInt()
                                    setSessionDisplayScale(
                                        pct.toUInt(),
                                        reqW,
                                        reqH,
                                        reqDpi,
                                        refreshHz,
                                    )
                                }
                            },
                            label = { Text(label) },
                            modifier = Modifier.heightIn(min = 48.dp),
                        )
                    }
                }
                val activeScalePct = (snap?.requestedScalePermille ?: 1000u) / 10u
                Text(
                    "Requested scale: $activeScalePct% (Windows virtual display adjusts automatically).",
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )

                HorizontalDivider(color = ext.cardBorder)

                Text("Virtual Xbox Gamepad", style = MaterialTheme.typography.titleSmall)
                ReachToggleRow(
                    title = "On-Screen Virtual Xbox Gamepad",
                    subtitle = if (virtualGamepadRequested && gamepadCount > 0 && virtualGamepadAutoHide) {
                        "Auto-hidden while physical controller is connected"
                    } else {
                        "Translucent touch sticks, D-pad, ABXY & triggers"
                    },
                    checked = virtualGamepadRequested,
                    onCheckedChange = { virtualGamepadRequested = it },
                )
                ReachToggleRow(
                    title = "Auto-Hide With Physical Controller",
                    subtitle = "Hide touch overlay when a Bluetooth/USB gamepad connects",
                    checked = virtualGamepadAutoHide,
                    onCheckedChange = { next ->
                        virtualGamepadAutoHide = next
                        ReachThemePrefs.saveVirtualGamepadAutoHide(context, next)
                    },
                )
                ReachToggleRow(
                    title = "Gamepad Haptics & Rumble",
                    subtitle = "Play button tap haptics & game rumble on this device",
                    checked = virtualGamepadHaptics,
                    onCheckedChange = { next ->
                        virtualGamepadHaptics = next
                        ReachThemePrefs.saveVirtualGamepadHaptics(context, next)
                    },
                )
                Column(verticalArrangement = Arrangement.spacedBy(2.dp)) {
                    Row(
                        modifier = Modifier.fillMaxWidth(),
                        horizontalArrangement = Arrangement.SpaceBetween,
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        Text("Overlay Opacity", style = MaterialTheme.typography.titleSmall)
                        Text(
                            "${(virtualGamepadOpacity * 100f).toInt()}%",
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
                }
                Column(verticalArrangement = Arrangement.spacedBy(2.dp)) {
                    Row(
                        modifier = Modifier.fillMaxWidth(),
                        horizontalArrangement = Arrangement.SpaceBetween,
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        Text("Overlay Size", style = MaterialTheme.typography.titleSmall)
                        Text(
                            "${(virtualGamepadScale * 100f).toInt()}%",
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
                }

                HorizontalDivider(color = ext.cardBorder)

                Text("Controller Profile & Gyro Aim", style = MaterialTheme.typography.titleSmall)
                FlowRow(
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                    verticalArrangement = Arrangement.spacedBy(6.dp),
                ) {
                    controllerProfiles.forEach { prof ->
                        FilterChip(
                            selected = prof.id == activeProfile.id,
                            onClick = {
                                activeProfileId = prof.id
                                ReachThemePrefs.saveActiveControllerProfileId(context, prof.id)
                            },
                            label = {
                                Text(
                                    if (prof.linkedAppId.isNotBlank()) "${prof.name} ★" else prof.name,
                                    maxLines = 1,
                                )
                            },
                            modifier = Modifier.heightIn(min = 44.dp),
                        )
                    }
                }
                FlowRow(
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                    verticalArrangement = Arrangement.spacedBy(6.dp),
                ) {
                    OutlinedButton(
                        onClick = {
                            newProfileNameInput = ""
                            showNewProfileDialog = true
                        },
                        modifier = Modifier.heightIn(min = 44.dp),
                    ) {
                        Icon(Icons.Rounded.Add, contentDescription = null, modifier = Modifier.size(16.dp))
                        Spacer(Modifier.width(4.dp))
                        Text("Save New")
                    }
                    OutlinedButton(
                        onClick = {
                            showControlsSheet = false
                            virtualGamepadRequested = true
                            editLayoutMode = true
                        },
                        modifier = Modifier.heightIn(min = 44.dp),
                    ) {
                        Icon(Icons.Rounded.Edit, contentDescription = null, modifier = Modifier.size(16.dp))
                        Spacer(Modifier.width(4.dp))
                        Text("Customize Layout")
                    }
                    if (activeAppContextId.isNotBlank()) {
                        OutlinedButton(
                            onClick = {
                                val nextLink = if (activeProfile.linkedAppId.equals(activeAppContextId, ignoreCase = true)) {
                                    ""
                                } else {
                                    activeAppContextId
                                }
                                updateActiveProfile { it.copy(linkedAppId = nextLink) }
                            },
                            modifier = Modifier.heightIn(min = 44.dp),
                        ) {
                            Text(if (activeProfile.linkedAppId.equals(activeAppContextId, ignoreCase = true)) "Unlink App" else "Link to App")
                        }
                    }
                    if (controllerProfiles.size > 1 && activeProfile.id != "default") {
                        OutlinedButton(
                            onClick = {
                                val nextList = controllerProfiles.filterNot { it.id == activeProfile.id }
                                controllerProfiles = nextList
                                activeProfileId = nextList.first().id
                                ReachThemePrefs.saveControllerProfiles(context, nextList)
                                ReachThemePrefs.saveActiveControllerProfileId(context, activeProfileId)
                            },
                            modifier = Modifier.heightIn(min = 44.dp),
                        ) {
                            Icon(Icons.Rounded.Delete, contentDescription = null, modifier = Modifier.size(16.dp))
                            Spacer(Modifier.width(4.dp))
                            Text("Delete")
                        }
                    }
                }
                Column(verticalArrangement = Arrangement.spacedBy(2.dp)) {
                    Row(
                        modifier = Modifier.fillMaxWidth(),
                        horizontalArrangement = Arrangement.SpaceBetween,
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        Text("Stick Deadzone", style = MaterialTheme.typography.titleSmall)
                        Text(
                            "${(activeProfile.stickDeadzone * 100f).toInt()}%",
                            style = MaterialTheme.typography.labelLarge,
                            fontFamily = FontFamily.Monospace,
                            color = MaterialTheme.colorScheme.primary,
                        )
                    }
                    Slider(
                        value = activeProfile.stickDeadzone,
                        onValueChange = { dz -> updateActiveProfile { it.copy(stickDeadzone = dz.coerceIn(0.02f, 0.30f)) } },
                        valueRange = 0.02f..0.30f,
                    )
                }
                ReachToggleRow(
                    title = "LT Trigger Lock (Toggle ADS)",
                    subtitle = "Tap LT once to hold aim until tapped again",
                    checked = activeProfile.triggerLockLt,
                    onCheckedChange = { v -> updateActiveProfile { it.copy(triggerLockLt = v) } },
                )
                ReachToggleRow(
                    title = "RT Trigger Lock (Cruise)",
                    subtitle = "Tap RT once to hold throttle/fire until tapped again",
                    checked = activeProfile.triggerLockRt,
                    onCheckedChange = { v -> updateActiveProfile { it.copy(triggerLockRt = v) } },
                )
                ReachToggleRow(
                    title = "Swap Left Stick & D-Pad",
                    checked = activeProfile.swapLeftStickAndDpad,
                    onCheckedChange = { v -> updateActiveProfile { it.copy(swapLeftStickAndDpad = v) } },
                )
                ReachToggleRow(
                    title = "Swap Right Stick & ABXY",
                    checked = activeProfile.swapRightStickAndFaceButtons,
                    onCheckedChange = { v -> updateActiveProfile { it.copy(swapRightStickAndFaceButtons = v) } },
                )
                Text("Gyro Aiming", style = MaterialTheme.typography.titleSmall)
                FlowRow(
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                    verticalArrangement = Arrangement.spacedBy(6.dp),
                ) {
                    GyroAimMode.entries.forEach { mode ->
                        FilterChip(
                            selected = activeProfile.gyroMode == mode,
                            onClick = { updateActiveProfile { it.copy(gyroMode = mode) } },
                            label = { Text(mode.label) },
                            modifier = Modifier.heightIn(min = 44.dp),
                        )
                    }
                }
                if (activeProfile.gyroMode != GyroAimMode.OFF) {
                    if (!gyroBridge.isSensorAvailable) {
                        Text(
                            "No hardware gyroscope detected on this device.",
                            style = MaterialTheme.typography.bodySmall,
                            color = ext.warning,
                        )
                    }
                    FlowRow(
                        horizontalArrangement = Arrangement.spacedBy(8.dp),
                        verticalArrangement = Arrangement.spacedBy(6.dp),
                    ) {
                        GyroAimTarget.entries.forEach { target ->
                            FilterChip(
                                selected = activeProfile.gyroTarget == target,
                                onClick = { updateActiveProfile { it.copy(gyroTarget = target) } },
                                label = { Text(target.label) },
                                modifier = Modifier.heightIn(min = 44.dp),
                            )
                        }
                    }
                    Column(verticalArrangement = Arrangement.spacedBy(2.dp)) {
                        Row(
                            modifier = Modifier.fillMaxWidth(),
                            horizontalArrangement = Arrangement.SpaceBetween,
                            verticalAlignment = Alignment.CenterVertically,
                        ) {
                            Text("Gyro Sensitivity", style = MaterialTheme.typography.titleSmall)
                            Text(
                                "%.2f×".format(activeProfile.gyroSensitivity),
                                style = MaterialTheme.typography.labelLarge,
                                fontFamily = FontFamily.Monospace,
                                color = MaterialTheme.colorScheme.primary,
                            )
                        }
                        Slider(
                            value = activeProfile.gyroSensitivity,
                            onValueChange = { s -> updateActiveProfile { it.copy(gyroSensitivity = s.coerceIn(0.25f, 3.00f)) } },
                            valueRange = 0.25f..3.00f,
                        )
                    }
                    ReachToggleRow(
                        title = "Invert Gyro Vertical (Y)",
                        checked = activeProfile.gyroInvertY,
                        onCheckedChange = { v -> updateActiveProfile { it.copy(gyroInvertY = v) } },
                    )
                }

                HorizontalDivider(color = ext.cardBorder)

                Text("Picture-in-Picture & Stylus", style = MaterialTheme.typography.titleSmall)
                ReachToggleRow(
                    title = "Picture-in-Picture on Home",
                    subtitle = "Keep audio & video active in a floating mini-window when switching apps",
                    checked = pipEnabled,
                    onCheckedChange = { next ->
                        pipEnabled = next
                        ReachThemePrefs.savePipEnabled(context, next)
                    },
                )
                ReachToggleRow(
                    title = "Tablet Stylus / S-Pen Palm Rejection",
                    subtitle = "Ignore accidental finger touches while a stylus hovers or writes",
                    checked = stylusPalmRejection,
                    onCheckedChange = { next ->
                        stylusPalmRejection = next
                        ReachThemePrefs.saveStylusPalmRejection(context, next)
                    },
                )

                HorizontalDivider(color = ext.cardBorder)

                ReachToggleRow(
                    title = "Quick Modifier Keys Bar",
                    subtitle = "Show Ctrl, Alt, Win, F1-F12 & arrows below the screen",
                    checked = showKeysBar,
                    onCheckedChange = { showKeysBar = it },
                )
                ReachToggleRow(
                    title = "Performance Overlay (HUD)",
                    subtitle = "Show FPS, RTT, decoder latency & zoom level",
                    checked = showHud,
                    onCheckedChange = { showHud = it },
                )
                ReachToggleRow(
                    title = "Auto-Hide Top Toolbar (4s)",
                    subtitle = "Collapse the floating bar cleanly while streaming",
                    checked = autoHideToolbar,
                    onCheckedChange = { next ->
                        autoHideToolbar = next
                        ReachThemePrefs.saveAutoHideToolbar(context, next)
                    },
                )
                Column(verticalArrangement = Arrangement.spacedBy(2.dp)) {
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
                }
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
                    title = "Mute Host Audio",
                    checked = audioMuted,
                    onCheckedChange = { next ->
                        audioMuted = next
                        scope.launch(Dispatchers.IO) { setAudioMuted(next) }
                    },
                )
                ReachToggleRow(
                    title = "Microphone Forwarding",
                    subtitle = if (gamepadCount > 0) {
                        "${VoiceAndPowerControls.formatMicStatusLabel(micEnabled, micPushToTalk, pttHeld)} • $gamepadCount gamepad(s)"
                    } else {
                        VoiceAndPowerControls.formatMicStatusLabel(micEnabled, micPushToTalk, pttHeld)
                    },
                    checked = micEnabled,
                    onCheckedChange = { next ->
                        if (!next) {
                            micEnabled = false
                            pttHeld = false
                            scope.launch(Dispatchers.IO) {
                                setMicPttHeld(false)
                                setMicEnabled(false)
                            }
                        } else {
                            val hasPerm = ContextCompat.checkSelfPermission(
                                context,
                                Manifest.permission.RECORD_AUDIO,
                            ) == PackageManager.PERMISSION_GRANTED
                            if (hasPerm) {
                                micEnabled = true
                                scope.launch(Dispatchers.IO) {
                                    setMicPttMode(micPushToTalk)
                                    setMicEnabled(true)
                                }
                            } else {
                                onSuppressAutoPip(true)
                                micPermissionLauncher.launch(Manifest.permission.RECORD_AUDIO)
                            }
                        }
                    },
                )

                if (allowMicGamepads) {
                    val meterVal = VoiceAndPowerControls.clampMeterLevel(snap?.micLevel ?: 0f)
                    val meterColor = when (VoiceAndPowerControls.meterZone(meterVal)) {
                        MicMeterZone.PEAK -> MaterialTheme.colorScheme.error
                        MicMeterZone.WARM -> ext.warning
                        MicMeterZone.NOMINAL -> ext.online
                        MicMeterZone.SILENT -> MaterialTheme.colorScheme.primary
                    }
                    Row(
                        modifier = Modifier.fillMaxWidth(),
                        horizontalArrangement = Arrangement.spacedBy(8.dp),
                    ) {
                        FilterChip(
                            selected = !micPushToTalk,
                            onClick = {
                                micPushToTalk = false
                                pttHeld = false
                                ReachThemePrefs.saveMicPushToTalk(context, false)
                                scope.launch(Dispatchers.IO) {
                                    setMicPttMode(false)
                                    setMicPttHeld(false)
                                }
                            },
                            label = { Text("Always-On Toggle") },
                            modifier = Modifier.heightIn(min = 44.dp),
                        )
                        FilterChip(
                            selected = micPushToTalk,
                            onClick = {
                                micPushToTalk = true
                                pttHeld = false
                                ReachThemePrefs.saveMicPushToTalk(context, true)
                                scope.launch(Dispatchers.IO) {
                                    setMicPttMode(true)
                                    setMicPttHeld(false)
                                }
                            },
                            label = { Text("Push-to-Talk (Hold)") },
                            modifier = Modifier.heightIn(min = 44.dp),
                        )
                    }
                    Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
                        Row(
                            modifier = Modifier.fillMaxWidth(),
                            horizontalArrangement = Arrangement.SpaceBetween,
                        ) {
                            Text(
                                "Mic Input Level",
                                style = MaterialTheme.typography.labelMedium,
                                color = MaterialTheme.colorScheme.onSurfaceVariant,
                            )
                            Text(
                                "${(meterVal * 100f).toInt()}%",
                                fontFamily = FontFamily.Monospace,
                                style = MaterialTheme.typography.labelMedium,
                                color = if (micEnabled) meterColor else MaterialTheme.colorScheme.onSurfaceVariant,
                            )
                        }
                        Box(
                            modifier = Modifier
                                .fillMaxWidth()
                                .height(8.dp)
                                .clip(RoundedCornerShape(999.dp))
                                .background(MaterialTheme.colorScheme.surfaceVariant),
                        ) {
                            if (micEnabled && meterVal > 0.01f) {
                                Box(
                                    modifier = Modifier
                                        .fillMaxWidth(meterVal)
                                        .height(8.dp)
                                        .clip(RoundedCornerShape(999.dp))
                                        .background(meterColor),
                                )
                            }
                        }
                    }
                }

                FlowRow(
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                    verticalArrangement = Arrangement.spacedBy(8.dp),
                ) {
                    OutlinedButton(
                        onClick = {
                            showControlsSheet = false
                            onRequestEnterPip()
                        },
                        modifier = Modifier.heightIn(min = 48.dp),
                    ) {
                        Icon(Icons.Rounded.PictureInPictureAlt, contentDescription = null, modifier = Modifier.size(18.dp))
                        Spacer(Modifier.width(6.dp))
                        Text("Enter PiP")
                    }
                    OutlinedButton(
                        enabled = liveResizeEnabled,
                        onClick = {
                            showControlsSheet = false
                            scope.launch(Dispatchers.IO) { forceDisplayResize() }
                        },
                        modifier = Modifier.heightIn(min = 48.dp),
                    ) {
                        Icon(Icons.Rounded.AspectRatio, contentDescription = null, modifier = Modifier.size(18.dp))
                        Spacer(Modifier.width(6.dp))
                        Text(if (snap?.resizeFrozen == true) "Unfreeze Resize" else "Force Resize")
                    }
                    OutlinedButton(
                        onClick = {
                            showControlsSheet = false
                            showDisplayDialog = true
                            scope.launch(Dispatchers.IO) {
                                refreshCaptureSources()
                                captureSources = getCaptureSources()
                            }
                        },
                        modifier = Modifier.heightIn(min = 48.dp),
                    ) {
                        Icon(Icons.Rounded.DesktopWindows, contentDescription = null, modifier = Modifier.size(18.dp))
                        Spacer(Modifier.width(6.dp))
                        Text("Displays & Apps")
                    }
                    OutlinedButton(
                        onClick = {
                            scope.launch {
                                val res = withContext(Dispatchers.IO) {
                                    LogExporter.exportReport(context, buildDiagnosticReport())
                                }
                                res.onSuccess { onExportFeedback("Exported to ${it.displayPath}") }
                                    .onFailure { onExportFeedback("Export failed: ${it.message}") }
                            }
                        },
                        modifier = Modifier.heightIn(min = 48.dp),
                    ) {
                        Icon(Icons.Rounded.SaveAlt, contentDescription = null, modifier = Modifier.size(18.dp))
                        Spacer(Modifier.width(6.dp))
                        Text("Export Logs")
                    }
                    if (!isViewOnly) {
                        OutlinedButton(
                            onClick = { showRestartConfirmDialog = true },
                            modifier = Modifier.heightIn(min = 48.dp),
                        ) {
                            Icon(Icons.Rounded.RestartAlt, contentDescription = null, modifier = Modifier.size(18.dp))
                            Spacer(Modifier.width(6.dp))
                            Text("Restart Host PC")
                        }
                    }
                    Button(
                        colors = ButtonDefaults.buttonColors(
                            containerColor = MaterialTheme.colorScheme.error,
                            contentColor = MaterialTheme.colorScheme.onError,
                        ),
                        onClick = {
                            showControlsSheet = false
                            releaseLatchedModifiers()
                            stopSession()
                            onDisconnect()
                        },
                        modifier = Modifier.heightIn(min = 48.dp),
                    ) {
                        Icon(Icons.Rounded.CallEnd, contentDescription = null, modifier = Modifier.size(18.dp))
                        Spacer(Modifier.width(6.dp))
                        Text("Disconnect")
                    }
                }
                Spacer(Modifier.height(16.dp))
            }
        }
    }

    Box(
        modifier = Modifier
            .fillMaxSize()
            .background(Color.Black)
            .systemBarsPadding(),
    ) {
        // Full-bleed viewport: floating overlays (and soft keyboard + Quick-Keys bar) live outside sizing so collapsing toolbars or opening IME never resizes the host display.
        Box(
            modifier = Modifier
                .fillMaxSize()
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
                transformController = transformController,
            )

            AndroidView(
                modifier = Modifier.fillMaxSize(),
                factory = { ctx ->
                    ReachInputOverlayView(ctx).also { v ->
                        inputViewRef = v
                        v.transformController = transformController
                        transformController.onTransformChanged = { v.invalidate() }
                        v.gamepadManager = gamepadManager
                        v.touchMode = touchMode
                        v.cursorMode = cursorMode
                        v.sessionUsesCursorForwarding = sessionCursorForwarding
                        v.trackpadSensitivity = trackpadSensitivity
                        v.naturalScroll = naturalScroll
                        v.stylusPalmRejection = stylusPalmRejection
                        v.virtualGamepadActive = showVirtualGamepad
                        v.onPointerCaptureChangedCallback = { cap -> pointerCaptured = cap }
                        v.hasLatchedModifiers = { latchedMods.values.any { it } }
                        v.onConsumeLatchedModifiers = { releaseLatchedModifiers() }
                        v.syncViewportCursorMode()
                    }
                },
                update = { v ->
                    inputViewRef = v
                    v.transformController = transformController
                    transformController.onTransformChanged = { v.invalidate() }
                    v.gamepadManager = gamepadManager
                    v.touchMode = touchMode
                    v.cursorMode = cursorMode
                    v.sessionUsesCursorForwarding = sessionCursorForwarding
                    v.trackpadSensitivity = trackpadSensitivity
                    v.naturalScroll = naturalScroll
                    v.stylusPalmRejection = stylusPalmRejection
                    v.hostMouseMode = snap?.hostMouseMode ?: "absolute"
                    v.mousePolicy = mousePolicy
                    v.streamWidth = snap?.streamWidth?.toInt() ?: 0
                    v.streamHeight = snap?.streamHeight?.toInt() ?: 0
                    v.resizeFrozen = snap?.resizeFrozen ?: false
                    v.virtualGamepadActive = showVirtualGamepad
                    v.onPointerCaptureChangedCallback = { cap -> pointerCaptured = cap }
                    v.hasLatchedModifiers = { latchedMods.values.any { it } }
                    v.onConsumeLatchedModifiers = { releaseLatchedModifiers() }
                    v.syncViewportCursorMode()
                },
            )

            if (showVirtualGamepad && !isInPipMode) {
                AndroidView(
                    modifier = Modifier.fillMaxSize(),
                    factory = { ctx ->
                        VirtualGamepadOverlayView(ctx).also { v ->
                            v.overlayOpacity = virtualGamepadOpacity
                            v.overlayScale = virtualGamepadScale
                            v.hapticsEnabled = virtualGamepadHaptics
                            v.profile = activeProfile
                            v.editLayoutMode = editLayoutMode
                            v.onProfileControlMoved = { ctrlId, nextOff ->
                                updateActiveProfile { it.copy(controlOffsets = it.controlOffsets + (ctrlId to nextOff)) }
                            }
                            v.onResetLayoutOffsets = {
                                updateActiveProfile { it.copy(controlOffsets = emptyMap()) }
                            }
                            v.onExitEditLayout = { editLayoutMode = false }
                            v.onStateChanged = { out -> gamepadManager.updateVirtualPadState(out) }
                        }
                    },
                    update = { v ->
                        v.overlayOpacity = virtualGamepadOpacity
                        v.overlayScale = virtualGamepadScale
                        v.hapticsEnabled = virtualGamepadHaptics
                        v.profile = activeProfile
                        v.editLayoutMode = editLayoutMode
                        v.onProfileControlMoved = { ctrlId, nextOff ->
                            updateActiveProfile { it.copy(controlOffsets = it.controlOffsets + (ctrlId to nextOff)) }
                        }
                        v.onResetLayoutOffsets = {
                            updateActiveProfile { it.copy(controlOffsets = emptyMap()) }
                        }
                        v.onExitEditLayout = { editLayoutMode = false }
                        v.onStateChanged = { out -> gamepadManager.updateVirtualPadState(out) }
                    },
                )
            }

            // Sleek Floating Translucent Top Toolbar (collapsible without resizing video surface)
            androidx.compose.animation.AnimatedVisibility(
                visible = toolbarExpanded && !isInPipMode && !editLayoutMode,
                enter = fadeIn() + slideInVertically { -it / 2 },
                exit = fadeOut() + slideOutVertically { -it / 2 },
                modifier = Modifier
                    .align(Alignment.TopCenter)
                    .padding(horizontal = 10.dp, vertical = 8.dp),
            ) {
                Surface(
                    shape = RoundedCornerShape(16.dp),
                    color = ext.glassSurface,
                    border = BorderStroke(1.dp, ext.glassBorder),
                    shadowElevation = 6.dp,
                ) {
                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .padding(horizontal = 10.dp, vertical = 6.dp),
                        horizontalArrangement = Arrangement.SpaceBetween,
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        val badge = snap?.pathBadge ?: "WAIT"
                        val rtt = snap?.rttMs ?: 0.0
                        val dotColor = if (badge == "DIRECT") ext.online else ext.warning
                        Row(
                            modifier = Modifier.weight(1f).padding(end = 6.dp),
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.spacedBy(8.dp),
                        ) {
                            Box(
                                modifier = Modifier
                                    .size(9.dp)
                                    .background(dotColor, CircleShape),
                            )
                            Column(modifier = Modifier.weight(1f)) {
                                Text(
                                    text = snap?.hostName?.takeIf { it.isNotEmpty() } ?: hostName,
                                    fontWeight = FontWeight.SemiBold,
                                    fontSize = 13.sp,
                                    color = ext.onGlass,
                                    maxLines = 1,
                                    overflow = TextOverflow.Ellipsis,
                                )
                                Text(
                                    text = "$badge %.1f ms".format(rtt) + if (transformController.transform.isZoomed) " • %.1f×".format(curZoom) else "",
                                    fontSize = 11.sp,
                                    fontFamily = FontFamily.Monospace,
                                    color = dotColor,
                                    maxLines = 1,
                                )
                            }
                            if (isViewOnly) {
                                Surface(
                                    color = ext.warning.copy(alpha = 0.2f),
                                    border = BorderStroke(1.dp, ext.warning),
                                    shape = RoundedCornerShape(6.dp),
                                ) {
                                    Text(
                                        "View-Only",
                                        color = ext.warning,
                                        fontSize = 10.sp,
                                        fontWeight = FontWeight.SemiBold,
                                        modifier = Modifier.padding(horizontal = 6.dp, vertical = 2.dp),
                                    )
                                }
                            }
                        }

                        Row(
                            modifier = Modifier.horizontalScroll(rememberScrollState()),
                            horizontalArrangement = Arrangement.spacedBy(2.dp),
                            verticalAlignment = Alignment.CenterVertically,
                        ) {
                            SessionToolbarIcon(
                                icon = if (touchMode == TouchInputMode.TRACKPAD) Icons.Rounded.Mouse else Icons.Rounded.TouchApp,
                                contentDesc = if (touchMode == TouchInputMode.TRACKPAD) "Switch to Direct Touch mode" else "Switch to Trackpad mode",
                                tint = ext.onGlass,
                                active = touchMode == TouchInputMode.DIRECT,
                                onClick = {
                                    toolbarActivityEpoch++
                                    touchMode = if (touchMode == TouchInputMode.TRACKPAD) TouchInputMode.DIRECT else TouchInputMode.TRACKPAD
                                },
                            )
                            SessionToolbarIcon(
                                icon = if (imeOpen) Icons.Rounded.KeyboardHide else Icons.Rounded.Keyboard,
                                contentDesc = if (imeOpen) "Hide soft keyboard" else "Show soft keyboard",
                                tint = ext.onGlass,
                                active = imeOpen,
                                onClick = {
                                    toolbarActivityEpoch++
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
                            SessionToolbarIcon(
                                icon = Icons.Rounded.SportsEsports,
                                contentDesc = if (virtualGamepadVisible) {
                                    "Hide on-screen virtual Xbox gamepad"
                                } else {
                                    "Show on-screen virtual Xbox gamepad"
                                },
                                tint = if (virtualGamepadVisible) ext.online else ext.onGlass,
                                active = virtualGamepadVisible,
                                onClick = {
                                    toolbarActivityEpoch++
                                    val next = !virtualGamepadRequested
                                    virtualGamepadRequested = next
                                    if (next && gamepadCount > 0 && virtualGamepadAutoHide) {
                                        onExportFeedback("Physical controller active — disable Auto-Hide in Controls to show touch overlay too")
                                    }
                                },
                            )
                            if (allowMicGamepads) {
                                val tbMeter = VoiceAndPowerControls.clampMeterLevel(snap?.micLevel ?: 0f)
                                val tbTx = VoiceAndPowerControls.shouldTransmitMic(micEnabled, micPushToTalk, pttHeld)
                                val tbMicColor = when {
                                    !micEnabled -> ext.onGlass
                                    tbTx -> ext.online
                                    else -> ext.warning
                                }
                                SessionToolbarIcon(
                                    icon = if (micEnabled) Icons.Rounded.Mic else Icons.Rounded.MicOff,
                                    contentDesc = if (micEnabled) "Mute microphone" else "Enable microphone",
                                    tint = tbMicColor,
                                    active = micEnabled,
                                    onClick = {
                                        toolbarActivityEpoch++
                                        if (micEnabled) {
                                            micEnabled = false
                                            pttHeld = false
                                            scope.launch(Dispatchers.IO) {
                                                setMicPttHeld(false)
                                                setMicEnabled(false)
                                            }
                                        } else {
                                            val hasPerm = ContextCompat.checkSelfPermission(
                                                context,
                                                Manifest.permission.RECORD_AUDIO,
                                            ) == PackageManager.PERMISSION_GRANTED
                                            if (hasPerm) {
                                                micEnabled = true
                                                scope.launch(Dispatchers.IO) {
                                                    setMicPttMode(micPushToTalk)
                                                    setMicEnabled(true)
                                                }
                                            } else {
                                                onSuppressAutoPip(true)
                                                micPermissionLauncher.launch(Manifest.permission.RECORD_AUDIO)
                                            }
                                        }
                                    },
                                )
                                if (micEnabled) {
                                    val barColor = when (VoiceAndPowerControls.meterZone(tbMeter)) {
                                        MicMeterZone.PEAK -> MaterialTheme.colorScheme.error
                                        MicMeterZone.WARM -> ext.warning
                                        MicMeterZone.NOMINAL -> ext.online
                                        MicMeterZone.SILENT -> ext.onGlassMuted.copy(alpha = 0.5f)
                                    }
                                    Box(
                                        modifier = Modifier
                                            .padding(end = 4.dp)
                                            .width(26.dp)
                                            .height(6.dp)
                                            .clip(RoundedCornerShape(999.dp))
                                            .background(ext.glassBorder),
                                    ) {
                                        if (tbMeter > 0.01f) {
                                            Box(
                                                modifier = Modifier
                                                    .fillMaxWidth(tbMeter)
                                                    .height(6.dp)
                                                    .clip(RoundedCornerShape(999.dp))
                                                    .background(barColor),
                                            )
                                        }
                                    }
                                }
                            }
                            SessionToolbarIcon(
                                icon = Icons.Rounded.FolderOpen,
                                contentDesc = if (activeTransferCount > 0) "File transfers ($activeTransferCount active)" else "File transfers and clipboard",
                                tint = if (activeTransferCount > 0) ext.online else ext.onGlass,
                                active = showFilesPanel,
                                onClick = {
                                    toolbarActivityEpoch++
                                    showFilesPanel = !showFilesPanel
                                },
                            )
                            SessionToolbarIcon(
                                icon = Icons.Rounded.Tune,
                                contentDesc = "Open session controls, audio, mic, displays and trackpad settings",
                                tint = ext.onGlass,
                                onClick = {
                                    toolbarActivityEpoch++
                                    showControlsSheet = true
                                },
                            )
                            SessionToolbarIcon(
                                icon = Icons.Rounded.CallEnd,
                                contentDesc = "Disconnect session",
                                tint = MaterialTheme.colorScheme.error,
                                onClick = {
                                    releaseLatchedModifiers()
                                    stopSession()
                                    onDisconnect()
                                },
                            )
                            SessionToolbarIcon(
                                icon = Icons.Rounded.ExpandLess,
                                contentDesc = "Minimize toolbar",
                                tint = ext.onGlassMuted,
                                onClick = { toolbarExpanded = false },
                            )
                        }
                    }
                }
            }

            // Collapsed corner pill to restore toolbar smoothly (sits in the bezel strip below video in portrait handheld mode)
            val densityLocal = LocalDensity.current
            val handheldBezelPillTopDp = if (portraitHandheldMode && viewportH > 0) {
                val deckTopPx = viewportH * PORTRAIT_HANDHELD_TOP_FRACTION
                val videoBottomPx = transformController.currentVideoRect()?.let { it.top + it.height } ?: deckTopPx
                val gapPx = deckTopPx - videoBottomPx
                val minGapPx = with(densityLocal) { 60.dp.toPx() }
                if (gapPx >= minGapPx) {
                    with(densityLocal) { (videoBottomPx + (gapPx - 48.dp.toPx()) * 0.5f).toDp() }
                } else {
                    null
                }
            } else {
                null
            }
            androidx.compose.animation.AnimatedVisibility(
                visible = !toolbarExpanded && !isInPipMode && !editLayoutMode,
                enter = fadeIn(),
                exit = fadeOut(),
                modifier = if (handheldBezelPillTopDp != null) {
                    Modifier
                        .align(Alignment.TopEnd)
                        .offset(y = handheldBezelPillTopDp)
                        .padding(horizontal = 10.dp)
                } else {
                    Modifier
                        .align(Alignment.TopEnd)
                        .padding(10.dp)
                },
            ) {
                Surface(
                    onClick = { toolbarExpanded = true },
                    shape = RoundedCornerShape(999.dp),
                    color = ext.glassSurface,
                    border = BorderStroke(1.dp, ext.glassBorder),
                    modifier = Modifier
                        .heightIn(min = 48.dp)
                        .semantics { contentDescription = "Show session toolbar" },
                ) {
                    Row(
                        modifier = Modifier.padding(horizontal = 12.dp, vertical = 10.dp),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(6.dp),
                    ) {
                        val badge = snap?.pathBadge ?: "WAIT"
                        Box(
                            modifier = Modifier
                                .size(8.dp)
                                .background(if (isViewOnly) ext.warning else if (badge == "DIRECT") ext.online else ext.warning, CircleShape),
                        )
                        if (isViewOnly) {
                            Text(
                                "View-Only",
                                color = ext.warning,
                                fontSize = 11.sp,
                                fontWeight = FontWeight.SemiBold,
                            )
                        }
                        Icon(
                            Icons.Rounded.Tune,
                            contentDescription = null,
                            tint = ext.onGlass,
                            modifier = Modifier.size(18.dp),
                        )
                    }
                }
            }

            // Incoming File Toast overlay with Save to Downloads & Files shortcut
            val arrived = arrivalToastTransfer
            androidx.compose.animation.AnimatedVisibility(
                visible = arrived != null && !showFilesPanel && !isInPipMode,
                enter = fadeIn() + slideInVertically { it / 2 },
                exit = fadeOut() + slideOutVertically { it / 2 },
                modifier = Modifier
                    .align(Alignment.BottomCenter)
                    .padding(horizontal = 16.dp, vertical = 14.dp),
            ) {
                if (arrived != null) {
                    Surface(
                        shape = RoundedCornerShape(16.dp),
                        color = ext.glassSurface,
                        border = BorderStroke(1.dp, ext.online),
                        shadowElevation = 8.dp,
                    ) {
                        Row(
                            modifier = Modifier.padding(horizontal = 14.dp, vertical = 10.dp),
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.spacedBy(10.dp),
                        ) {
                            Icon(
                                Icons.Rounded.FolderOpen,
                                contentDescription = null,
                                tint = ext.online,
                                modifier = Modifier.size(20.dp),
                            )
                            Column(modifier = Modifier.weight(1f, fill = false)) {
                                Text(
                                    "File received",
                                    fontSize = 11.sp,
                                    fontWeight = FontWeight.Bold,
                                    color = ext.online,
                                )
                                Text(
                                    arrived.fileName,
                                    fontSize = 13.sp,
                                    fontWeight = FontWeight.SemiBold,
                                    color = ext.onGlass,
                                    maxLines = 1,
                                    overflow = TextOverflow.Ellipsis,
                                )
                            }
                            TextButton(
                                onClick = {
                                    val savedPath = arrived.savedPath
                                    val fileName = arrived.fileName
                                    arrivalToastTransfer = null
                                    scope.launch {
                                        val res = withContext(Dispatchers.IO) {
                                            LogExporter.saveFileToDownloads(context, File(savedPath), fileName)
                                        }
                                        res.onSuccess { onExportFeedback("Saved to $it") }
                                            .onFailure { onExportFeedback("Save failed: ${it.message}") }
                                    }
                                },
                            ) {
                                Text("Save")
                            }
                            TextButton(
                                onClick = {
                                    arrivalToastTransfer = null
                                    showFilesPanel = true
                                },
                            ) {
                                Text("Files")
                            }
                        }
                    }
                }
            }

            // Floating Zoom Reset Pill when zoomed in > 1.0x (stays above the gamepad deck in portrait handheld mode)
            val zoomResetBottomPad = if (portraitHandheldMode && viewportH > 0) {
                with(densityLocal) { (viewportH * (1f - PORTRAIT_HANDHELD_TOP_FRACTION)).toDp() } + 10.dp
            } else {
                12.dp
            }
            // Floating Hold-to-Talk Push-to-Talk pill with live mic level meter
            androidx.compose.animation.AnimatedVisibility(
                visible = micEnabled && micPushToTalk && allowMicGamepads && !isInPipMode && !editLayoutMode,
                enter = fadeIn(),
                exit = fadeOut(),
                modifier = Modifier
                    .align(Alignment.BottomStart)
                    .padding(start = 12.dp, end = 12.dp, top = 12.dp, bottom = zoomResetBottomPad),
            ) {
                val pttMeter = VoiceAndPowerControls.clampMeterLevel(snap?.micLevel ?: 0f)
                val pttColor = when (VoiceAndPowerControls.meterZone(pttMeter)) {
                    MicMeterZone.PEAK -> MaterialTheme.colorScheme.error
                    MicMeterZone.WARM -> ext.warning
                    else -> ext.online
                }
                Surface(
                    shape = RoundedCornerShape(999.dp),
                    color = if (pttHeld) ext.online.copy(alpha = 0.28f) else ext.glassSurface,
                    border = BorderStroke(
                        width = if (pttHeld) 2.dp else 1.dp,
                        color = if (pttHeld) ext.online else ext.warning.copy(alpha = 0.8f),
                    ),
                    shadowElevation = 6.dp,
                    modifier = Modifier
                        .heightIn(min = 52.dp)
                        .pointerInput(micEnabled, micPushToTalk) {
                            awaitEachGesture {
                                awaitFirstDown(requireUnconsumed = false)
                                pttHeld = true
                                hostView.performHapticFeedback(HapticFeedbackConstants.KEYBOARD_TAP)
                                setMicPttHeld(true)
                                try {
                                    waitForUpOrCancellation()
                                } finally {
                                    pttHeld = false
                                    setMicPttHeld(false)
                                }
                            }
                        },
                ) {
                    Row(
                        modifier = Modifier.padding(horizontal = 16.dp, vertical = 10.dp),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(8.dp),
                    ) {
                        Icon(
                            imageVector = if (pttHeld) Icons.Rounded.Mic else Icons.Rounded.MicOff,
                            contentDescription = null,
                            tint = if (pttHeld) ext.online else ext.warning,
                            modifier = Modifier.size(18.dp),
                        )
                        Text(
                            text = if (pttHeld) "TALKING" else "HOLD TO TALK",
                            color = ext.onGlass,
                            fontSize = 12.sp,
                            fontWeight = FontWeight.Bold,
                        )
                        Box(
                            modifier = Modifier
                                .width(42.dp)
                                .height(7.dp)
                                .clip(RoundedCornerShape(999.dp))
                                .background(ext.glassBorder),
                        ) {
                            if (pttMeter > 0.01f) {
                                Box(
                                    modifier = Modifier
                                        .fillMaxWidth(pttMeter)
                                        .height(7.dp)
                                        .clip(RoundedCornerShape(999.dp))
                                        .background(pttColor),
                                )
                            }
                        }
                    }
                }
            }
            androidx.compose.animation.AnimatedVisibility(
                visible = transformController.transform.isZoomed && !isInPipMode,
                enter = fadeIn(),
                exit = fadeOut(),
                modifier = Modifier
                    .align(Alignment.BottomEnd)
                    .padding(start = 12.dp, end = 12.dp, top = 12.dp, bottom = zoomResetBottomPad),
            ) {
                Surface(
                    onClick = { inputViewRef?.resetZoomKeepingCenter() ?: transformController.reset() },
                    shape = RoundedCornerShape(999.dp),
                    color = ext.glassSurface,
                    border = BorderStroke(1.dp, MaterialTheme.colorScheme.primary.copy(alpha = 0.7f)),
                    modifier = Modifier
                        .heightIn(min = 48.dp)
                        .semantics {
                            contentDescription = "Zoomed to %.1f times. Double tap to reset to 1x.".format(curZoom)
                        },
                ) {
                    Row(
                        modifier = Modifier.padding(horizontal = 14.dp, vertical = 10.dp),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(6.dp),
                    ) {
                        Icon(
                            Icons.Rounded.FitScreen,
                            contentDescription = null,
                            tint = MaterialTheme.colorScheme.primary,
                            modifier = Modifier.size(18.dp),
                        )
                        Text(
                            text = "%.1f× Reset".format(curZoom),
                            color = ext.onGlass,
                            fontSize = 12.sp,
                            fontWeight = FontWeight.SemiBold,
                            fontFamily = FontFamily.Monospace,
                        )
                    }
                }
            }

            val isReconnecting = snap?.state == "reconnecting"
            val showConnectingCard = !isReconnecting && (
                snap == null ||
                    snap.state != "streaming" ||
                    !hasRenderedVideo
                )

            if (isReconnecting && snap != null) {
                Box(
                    modifier = Modifier
                        .fillMaxSize()
                        .background(Color.Black.copy(alpha = 0.48f)),
                    contentAlignment = Alignment.Center,
                ) {
                    Card(
                        colors = CardDefaults.cardColors(containerColor = ext.glassSurface),
                        border = BorderStroke(1.dp, ext.warning.copy(alpha = 0.7f)),
                        shape = MaterialTheme.shapes.large,
                        modifier = Modifier
                            .padding(24.dp)
                            .widthIn(max = 440.dp)
                            .fillMaxWidth(),
                    ) {
                        Column(
                            modifier = Modifier.padding(20.dp),
                            verticalArrangement = Arrangement.spacedBy(12.dp),
                        ) {
                            Row(
                                verticalAlignment = Alignment.CenterVertically,
                                horizontalArrangement = Arrangement.spacedBy(12.dp),
                            ) {
                                CircularProgressIndicator(
                                    modifier = Modifier.size(22.dp),
                                    strokeWidth = 2.5.dp,
                                    color = ext.warning,
                                )
                                val isRebooting = VoiceAndPowerControls.isRebootReconnectMessage(
                                    snap.statusMessage,
                                    snap.reconnectRemainingSecs,
                                )
                                Column {
                                    Text(
                                        text = VoiceAndPowerControls.formatReconnectTitle(hostName, isRebooting),
                                        style = MaterialTheme.typography.titleMedium,
                                        color = ext.onGlass,
                                    )
                                    Text(
                                        text = "Attempt #${snap.reconnectAttempt} · ${snap.reconnectRemainingSecs}s remaining",
                                        style = MaterialTheme.typography.bodySmall,
                                        color = ext.warning,
                                        fontWeight = FontWeight.SemiBold,
                                    )
                                }
                            }
                            if (snap.statusMessage.isNotBlank()) {
                                Text(
                                    text = snap.statusMessage,
                                    fontFamily = FontFamily.Monospace,
                                    fontSize = 12.sp,
                                    color = ext.onGlassMuted,
                                )
                            }
                            OutlinedButton(
                                onClick = {
                                    releaseLatchedModifiers()
                                    stopSession()
                                    onDisconnect()
                                },
                                modifier = Modifier
                                    .fillMaxWidth()
                                    .heightIn(min = 48.dp),
                            ) {
                                Text("Cancel & Disconnect")
                            }
                        }
                    }
                }
            }

            if (showConnectingCard) {
                Card(
                    colors = CardDefaults.cardColors(containerColor = ext.glassSurface),
                    border = BorderStroke(1.dp, ext.glassBorder),
                    shape = MaterialTheme.shapes.large,
                    modifier = Modifier
                        .align(Alignment.Center)
                        .padding(24.dp)
                        .widthIn(max = 480.dp)
                        .fillMaxWidth(),
                ) {
                    Column(
                        modifier = Modifier.padding(20.dp),
                        verticalArrangement = Arrangement.spacedBy(12.dp),
                    ) {
                        Row(
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.spacedBy(12.dp),
                        ) {
                            CircularProgressIndicator(
                                modifier = Modifier.size(22.dp),
                                strokeWidth = 2.5.dp,
                                color = MaterialTheme.colorScheme.primary,
                            )
                            Text(
                                text = if (snap?.state == "streaming") {
                                    "Waiting for first decoded keyframe..."
                                } else {
                                    startError ?: snap?.statusMessage ?: "Connecting to $hostName..."
                                },
                                style = MaterialTheme.typography.titleMedium,
                                color = ext.onGlass,
                            )
                        }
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
                            lineHeight = 18.sp,
                            color = ext.onGlassMuted,
                        )

                        if (snap?.state == "auth_required") {
                            Button(
                                onClick = {
                                    stopSession()
                                    onPairRequested(ticketCode)
                                },
                                modifier = Modifier.fillMaxWidth().heightIn(min = 48.dp),
                            ) {
                                Text("Host Requires Pairing — Pair This Device")
                            }
                        } else if (snap?.state in listOf("closed", "error", "taken_over") || startError != null) {
                            OutlinedButton(
                                onClick = {
                                    releaseLatchedModifiers()
                                    stopSession()
                                    onDisconnect()
                                },
                                modifier = Modifier.fillMaxWidth().heightIn(min = 48.dp),
                            ) {
                                Text("Disconnect")
                            }
                        }
                    }
                }
            }

            if (showHud && snap != null && !isInPipMode) {
                Surface(
                    color = ext.glassSurface,
                    border = BorderStroke(1.dp, ext.glassBorder),
                    shape = MaterialTheme.shapes.medium,
                    modifier = Modifier
                        .align(Alignment.TopStart)
                        .padding(start = 10.dp, top = if (toolbarExpanded) 74.dp else 10.dp),
                ) {
                    Column(
                        modifier = Modifier.padding(horizontal = 12.dp, vertical = 8.dp),
                        verticalArrangement = Arrangement.spacedBy(2.dp),
                    ) {
                        val decShort = snap.decoderName.ifEmpty { "pending" }
                        val muteTag = if (snap.audioMuted) " [MUTED]" else ""
                        val touchLabel = if (touchMode == TouchInputMode.TRACKPAD) "Trackpad" else "Touch"
                        val capLabel = if (pointerCaptured) "captured" else "free"
                        Text(
                            text = buildString {
                                val hdrBadge = if (snap.streamHdr) " HDR10" else if (snap.streamBitDepth >= 10u) " 10b" else ""
                                val zoomTag = if (transformController.transform.isZoomed) " | %.1f×".format(curZoom) else ""
                                appendLine("${snap.pathBadge} ${"%.1f".format(snap.rttMs)} ms | ${snap.streamCodec} ${snap.streamWidth}x${snap.streamHeight}@${snap.streamRefreshHz}Hz$hdrBadge$zoomTag")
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
                                if (gamepadCount > 0 || virtualGamepadVisible || snap.gamepadBackend.isNotEmpty()) {
                                    val gpBack = snap.gamepadBackend.ifEmpty { "Ready" }
                                    val padDesc = when {
                                        gamepadCount > 0 && virtualGamepadVisible -> "${gamepadCount}x + Virtual"
                                        virtualGamepadVisible -> "Virtual"
                                        else -> "${gamepadCount}x"
                                    }
                                    appendLine("Pad: $padDesc ($gpBack)")
                                }
                                append("FEC rec=${snap.fecRecovered} lost=${snap.fecLost}${if (snap.resizeFrozen) " | FROZEN" else ""}")
                            },
                            fontFamily = FontFamily.Monospace,
                            fontSize = 11.sp,
                            lineHeight = 15.sp,
                            color = ext.onGlass,
                        )
                    }
                }
            }

            if (showFilesPanel && !isInPipMode) {
                Card(
                    colors = CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.surface),
                    border = BorderStroke(ext.cardBorderWidth, ext.cardBorder),
                    shape = MaterialTheme.shapes.large,
                    modifier = Modifier
                        .align(Alignment.TopEnd)
                        .padding(start = 10.dp, end = 10.dp, top = if (toolbarExpanded) 74.dp else 10.dp)
                        .widthIn(max = 430.dp)
                        .fillMaxWidth(0.92f),
                ) {
                    Column(
                        modifier = Modifier.padding(16.dp),
                        verticalArrangement = Arrangement.spacedBy(10.dp),
                    ) {
                        Row(
                            modifier = Modifier.fillMaxWidth(),
                            horizontalArrangement = Arrangement.SpaceBetween,
                            verticalAlignment = Alignment.CenterVertically,
                        ) {
                            Text(
                                "Files & Clipboard",
                                style = MaterialTheme.typography.titleMedium,
                            )
                            Row(horizontalArrangement = Arrangement.spacedBy(6.dp), verticalAlignment = Alignment.CenterVertically) {
                                Button(
                                    contentPadding = PaddingValues(horizontal = 12.dp, vertical = 6.dp),
                                    onClick = {
                                        onSuppressAutoPip(true)
                                        pickFileLauncher.launch(arrayOf("*/*"))
                                    },
                                    modifier = Modifier.heightIn(min = 44.dp),
                                ) {
                                    Text("Send", fontSize = 12.sp)
                                }
                                OutlinedButton(
                                    contentPadding = PaddingValues(horizontal = 10.dp, vertical = 6.dp),
                                    onClick = { scope.launch(Dispatchers.IO) { clearFinishedFileTransfers() } },
                                    modifier = Modifier.heightIn(min = 44.dp),
                                ) {
                                    Text("Clear", fontSize = 12.sp)
                                }
                                IconButton(
                                    onClick = { showFilesPanel = false },
                                    modifier = Modifier.size(44.dp),
                                ) {
                                    Icon(Icons.Rounded.Close, contentDescription = "Close files panel")
                                }
                            }
                        }

                        ReachToggleRow(
                            title = "Allow incoming files",
                            checked = allowIncomingFiles,
                            onCheckedChange = { allow ->
                                allowIncomingFiles = allow
                                scope.launch(Dispatchers.IO) { setAllowIncomingFiles(allow) }
                            },
                        )

                        Surface(
                            color = ext.subtleSurface,
                            border = BorderStroke(1.dp, ext.cardBorder),
                            shape = MaterialTheme.shapes.small,
                            modifier = Modifier.fillMaxWidth(),
                        ) {
                            Text(
                                text = "How file sharing works: Tap 'Send' (or share from any Android app to Reach) to push files straight into the PC's Inbox. Files sent from the PC appear below with 'Save to Downloads'.",
                                style = MaterialTheme.typography.bodySmall,
                                color = MaterialTheme.colorScheme.onSurfaceVariant,
                                modifier = Modifier.padding(10.dp),
                            )
                        }

                        val clipSummary = clipboardStatus.lastSummary.ifEmpty { "Ready" }
                        val dirPrefix = when (clipboardStatus.lastDirection) {
                            "send" -> "↑ "
                            "receive" -> "↓ "
                            else -> ""
                        }
                        ReachToggleRow(
                            title = "Clipboard sync (Text & Image)",
                            subtitle = "$dirPrefix$clipSummary",
                            checked = allowClipboardSync,
                            onCheckedChange = { allow ->
                                allowClipboardSync = allow
                                scope.launch(Dispatchers.IO) { setAllowClipboardSync(allow) }
                            },
                        )

                        Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                            OutlinedButton(
                                enabled = allowClipboardSync,
                                onClick = { pushLocalClipboard(true) },
                                modifier = Modifier.heightIn(min = 44.dp),
                            ) {
                                Text("Push Clipboard", fontSize = 12.sp)
                            }
                            if (clipboardStatus.remoteFileCount > 0u) {
                                Button(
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
                                    modifier = Modifier.heightIn(min = 44.dp),
                                ) {
                                    Text("Pull Files (${clipboardStatus.remoteFileCount})", fontSize = 12.sp)
                                }
                            }
                        }

                        Column(
                            modifier = Modifier
                                .fillMaxWidth()
                                .heightIn(max = 240.dp)
                                .verticalScroll(rememberScrollState()),
                            verticalArrangement = Arrangement.spacedBy(8.dp),
                        ) {
                            if (fileTransfers.isEmpty()) {
                                Text(
                                    "No transfers yet. Tap 'Send' or push files from the host.",
                                    style = MaterialTheme.typography.bodySmall,
                                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                                )
                            } else {
                                for (t in fileTransfers) {
                                    Surface(
                                        color = ext.subtleSurface,
                                        border = BorderStroke(1.dp, ext.cardBorder),
                                        shape = MaterialTheme.shapes.small,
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
                                                    fontWeight = FontWeight.SemiBold,
                                                    fontSize = 12.sp,
                                                    maxLines = 1,
                                                    overflow = TextOverflow.Ellipsis,
                                                    modifier = Modifier.weight(1f),
                                                )
                                                Text(
                                                    text = t.status.uppercase(),
                                                    fontSize = 10.sp,
                                                    fontWeight = FontWeight.Bold,
                                                    color = when (t.status) {
                                                        "completed" -> ext.online
                                                        "failed", "cancelled" -> MaterialTheme.colorScheme.error
                                                        else -> MaterialTheme.colorScheme.primary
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
                                                color = MaterialTheme.colorScheme.onSurfaceVariant,
                                            )
                                            if (t.error.isNotEmpty()) {
                                                Text(t.error, color = MaterialTheme.colorScheme.error, fontSize = 11.sp)
                                            }
                                            val active = t.status == "hashing" || t.status == "in_progress" || t.status == "verifying"
                                            if (active) {
                                                OutlinedButton(
                                                    onClick = { scope.launch(Dispatchers.IO) { cancelFileTransfer(t.transferId) } },
                                                    modifier = Modifier.heightIn(min = 40.dp),
                                                ) {
                                                    Text("Cancel", fontSize = 11.sp)
                                                }
                                            } else if (t.status == "completed" && t.savedPath.isNotEmpty()) {
                                                OutlinedButton(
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
                                                    modifier = Modifier.heightIn(min = 40.dp),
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

        // Docked Modifier & Quick-Keys Bar (floats above soft keyboard without shrinking the video viewport)
        if ((showKeysBar || imeOpen) && !isInPipMode && !editLayoutMode) {
            Surface(
                color = MaterialTheme.colorScheme.surface,
                border = BorderStroke(1.dp, ext.cardBorder),
                modifier = Modifier
                    .align(Alignment.BottomCenter)
                    .fillMaxWidth()
                    .imePadding(),
            ) {
                Row(
                    modifier = Modifier
                        .fillMaxWidth()
                        .horizontalScroll(rememberScrollState())
                        .padding(horizontal = 8.dp, vertical = 6.dp),
                    horizontalArrangement = Arrangement.spacedBy(6.dp),
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    KeyChip(
                        label = if (imeOpen) "Hide KB" else "Soft KB",
                        accessibleName = if (imeOpen) "Hide soft keyboard" else "Show soft keyboard",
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
                            accessibleName = modKey.accessibleName,
                            active = active,
                            onClick = {
                                val next = !active
                                latchedMods[modKey.hidUsage] = next
                                sendKeyHid(modKey.hidUsage, next)
                            },
                        )
                    }

                    for (macro in SessionMacro.entries) {
                        KeyChip(
                            label = macro.label,
                            accessibleName = macro.accessibleName,
                            active = false,
                            onClick = { triggerMacro(macro, closeSheet = false) },
                        )
                    }

                    for (qk in QUICK_KEYS) {
                        KeyChip(
                            label = qk.label,
                            accessibleName = qk.accessibleName,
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
}

@Composable
private fun SessionToolbarIcon(
    icon: ImageVector,
    contentDesc: String,
    tint: Color,
    active: Boolean = false,
    onClick: () -> Unit,
) {
    Surface(
        onClick = onClick,
        shape = RoundedCornerShape(10.dp),
        color = if (active) MaterialTheme.colorScheme.primary.copy(alpha = 0.24f) else Color.Transparent,
        modifier = Modifier
            .size(44.dp)
            .semantics { contentDescription = contentDesc },
    ) {
        Box(contentAlignment = Alignment.Center) {
            Icon(
                imageVector = icon,
                contentDescription = null,
                tint = if (active) MaterialTheme.colorScheme.primary else tint,
                modifier = Modifier.size(20.dp),
            )
        }
    }
}

@Composable
private fun KeyChip(
    label: String,
    accessibleName: String,
    active: Boolean,
    onClick: () -> Unit,
) {
    val ext = ReachColors
    Surface(
        onClick = onClick,
        shape = RoundedCornerShape(10.dp),
        color = if (active) MaterialTheme.colorScheme.primary else MaterialTheme.colorScheme.surfaceVariant,
        border = BorderStroke(
            width = 1.dp,
            color = if (active) MaterialTheme.colorScheme.primary else ext.cardBorder,
        ),
        modifier = Modifier
            .heightIn(min = 44.dp)
            .semantics { contentDescription = accessibleName },
    ) {
        Box(contentAlignment = Alignment.Center) {
            Text(
                text = label,
                color = if (active) MaterialTheme.colorScheme.onPrimary else MaterialTheme.colorScheme.onSurface,
                fontSize = 12.sp,
                fontWeight = if (active) FontWeight.Bold else FontWeight.Medium,
                modifier = Modifier.padding(horizontal = 12.dp, vertical = 8.dp),
            )
        }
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
