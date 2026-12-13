package dev.reach.android

import android.app.Activity
import android.content.Context
import android.content.ContextWrapper
import android.media.AudioManager
import android.os.Build
import android.view.WindowManager
import androidx.activity.compose.BackHandler
import androidx.compose.foundation.background
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.systemBarsPadding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.Button
import androidx.compose.material3.Card
import androidx.compose.material3.CardDefaults
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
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
import kotlinx.coroutines.delay
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import uniffi.reach_android.SessionSnapshot
import uniffi.reach_android.buildDiagnosticReport
import uniffi.reach_android.computeAndroidDisplayTarget
import uniffi.reach_android.forceDisplayResize
import uniffi.reach_android.getSessionSnapshot
import uniffi.reach_android.requestDisplayResize
import uniffi.reach_android.setAudioMuted
import uniffi.reach_android.startSession
import uniffi.reach_android.stopSession

private tailrec fun Context.findActivity(): Activity? = when (this) {
    is Activity -> this
    is ContextWrapper -> baseContext.findActivity()
    else -> null
}

@Suppress("DEPRECATION")
@Composable
fun SessionScreen(
    ticketCode: String,
    hostName: String,
    supportedCodecs: List<String>,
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

    BackHandler {
        stopSession()
        onDisconnect()
    }

    DisposableEffect(ticketCode, activity) {
        val prevVolumeStream = activity?.volumeControlStream ?: AudioManager.USE_DEFAULT_STREAM_TYPE
        activity?.window?.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        activity?.volumeControlStream = AudioManager.STREAM_MUSIC
        onDispose {
            activity?.window?.clearFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
            activity?.volumeControlStream = prevVolumeStream
            stopSession()
        }
    }

    // Start session once the viewport is measured so initial Hello matches exact tablet dimensions.
    LaunchedEffect(ticketCode, viewportW, viewportH) {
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
        } else {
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
            }
            delay(250)
        }
    }

    val liveTarget = remember(viewportW, viewportH, densityDpi, refreshHz) {
        if (viewportW > 0 && viewportH > 0) {
            computeAndroidDisplayTarget(viewportW.toUInt(), viewportH.toUInt(), densityDpi.toUInt(), refreshHz)
        } else {
            null
        }
    }

    Column(
        modifier = Modifier
            .fillMaxSize()
            .background(Color.Black)
            .systemBarsPadding(),
    ) {
        // Slim top bar with session controls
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

            val btnPad = PaddingValues(horizontal = 10.dp, vertical = 4.dp)
            Row(
                modifier = Modifier.horizontalScroll(rememberScrollState()),
                horizontalArrangement = Arrangement.spacedBy(6.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                OutlinedButton(
                    contentPadding = btnPad,
                    onClick = { showHud = !showHud },
                ) {
                    Text(if (showHud) "Hide HUD" else "HUD", fontSize = 12.sp)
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
                    onClick = { scope.launch(Dispatchers.IO) { forceDisplayResize() } },
                ) {
                    Text(if (snapshot?.resizeFrozen == true) "Unfreeze" else "Resize", fontSize = 12.sp)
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
                        stopSession()
                        onDisconnect()
                    },
                ) {
                    Text("Disconnect", fontSize = 12.sp)
                }
            }
        }

        // Full-bleed hardware SurfaceView viewport + toggleable HUD overlay + connecting/auth state card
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

            val showConnectingCard = snap == null ||
                snap.state != "streaming" ||
                (snap.decodeFps == 0u && snap.rxFps == 0u)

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
                                    appendLine("Stream: ${snap.streamCodec} ${snap.streamWidth}x${snap.streamHeight} @ ${snap.streamRefreshHz} Hz")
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
                        Text(
                            text = buildString {
                                appendLine("${snap.pathBadge} %.1f ms | ${snap.streamCodec} ${snap.streamWidth}x${snap.streamHeight}@${snap.streamRefreshHz}Hz".format(snap.rttMs))
                                appendLine("Dec: ${snap.decodeFps} fps (rx ${snap.rxFps}) | p50 %.2fms p99 %.2fms".format(snap.decodeP50Ms, snap.decodeP99Ms))
                                appendLine("HW: $decShort")
                                appendLine("Audio: ${snap.audioMode}$muteTag | buf %.1fms xrun=${snap.audioUnderruns}".format(snap.audioBufferMs))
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
        }
    }
}
