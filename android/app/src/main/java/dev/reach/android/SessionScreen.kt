package dev.reach.android

import android.os.Build
import androidx.activity.compose.BackHandler
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.systemBarsPadding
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
import uniffi.reach_android.startSession
import uniffi.reach_android.stopSession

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

    BackHandler {
        stopSession()
        onDisconnect()
    }

    DisposableEffect(ticketCode) {
        onDispose {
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
            .background(Color(0xFF090C11))
            .systemBarsPadding(),
    ) {
        // Compact HUD top bar
        Row(
            modifier = Modifier
                .fillMaxWidth()
                .background(Color(0xFF141923))
                .padding(horizontal = 12.dp, vertical = 8.dp),
            horizontalArrangement = Arrangement.SpaceBetween,
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Column(modifier = Modifier.weight(1f)) {
                Text(
                    text = snapshot?.hostName?.takeIf { it.isNotEmpty() } ?: hostName,
                    fontWeight = FontWeight.Bold,
                    color = Color.White,
                )
                val badge = snapshot?.pathBadge ?: "CONNECTING"
                val rtt = snapshot?.rttMs ?: 0.0
                val status = startError ?: snapshot?.statusMessage ?: "Negotiating..."
                Text(
                    text = "[$badge %.1f ms] $status".format(rtt),
                    style = MaterialTheme.typography.bodySmall,
                    color = if (badge == "DIRECT") Color(0xFF4CD97B) else Color(0xFFF2B238),
                )
            }

            Row(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                OutlinedButton(
                    onClick = {
                        scope.launch(Dispatchers.IO) { forceDisplayResize() }
                    },
                ) {
                    Text(if (snapshot?.resizeFrozen == true) "Unfreeze" else "Resize")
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
                ) {
                    Text("Logs")
                }
                Button(
                    onClick = {
                        stopSession()
                        onDisconnect()
                    },
                ) {
                    Text("Disconnect")
                }
            }
        }

        // Dynamic viewport measurement region (auto-adjusts across rotation / split-screen / freeform)
        Box(
            modifier = Modifier
                .fillMaxWidth()
                .weight(1f)
                .onSizeChanged { sz ->
                    viewportW = sz.width
                    viewportH = sz.height
                }
                .padding(16.dp),
            contentAlignment = Alignment.Center,
        ) {
            val snap = snapshot
            Card(
                colors = CardDefaults.cardColors(containerColor = Color(0xFF141A24)),
                shape = RoundedCornerShape(16.dp),
                modifier = Modifier.fillMaxWidth(),
            ) {
                Column(
                    modifier = Modifier.padding(20.dp),
                    verticalArrangement = Arrangement.spacedBy(10.dp),
                ) {
                    Text(
                        "Active Display Resize & QUIC Session (4.2)",
                        style = MaterialTheme.typography.titleMedium,
                        fontWeight = FontWeight.Bold,
                        color = MaterialTheme.colorScheme.primary,
                    )

                    Text(
                        text = buildString {
                            appendLine("Session State: ${snap?.state ?: "initializing"}")
                            appendLine("Viewport Physical Pixels: ${viewportW}x${viewportH} (${densityDpi} dpi, %.0f Hz)".format(refreshHz))
                            liveTarget?.let {
                                appendLine("Computed Virtual Display: ${it.width}x${it.height} @ ${it.scalePermille / 10u}% scale")
                            }
                            if (snap != null) {
                                appendLine("Host Negotiated Stream: ${snap.streamCodec} ${snap.streamWidth}x${snap.streamHeight} @ ${snap.streamRefreshHz} Hz")
                                appendLine("Video Datagrams: ${snap.rxFps} fps | FEC recovered=${snap.fecRecovered} lost=${snap.fecLost}")
                                appendLine("Path: ${snap.pathBadge} — ${snap.pathLabel}")
                                if (snap.resizeFrozen) {
                                    appendLine("Resize Frozen by host fullscreen app (tap Unfreeze/Resize to override)")
                                }
                            }
                        },
                        fontFamily = FontFamily.Monospace,
                        fontSize = 12.sp,
                        lineHeight = 18.sp,
                        color = Color(0xFFDDE5F2),
                    )

                    Text(
                        "Try rotating your tablet, entering split-screen, or resizing a freeform window — Windows ReachVDD resizes dynamically to match. Hardware SurfaceView decode & AAudio output attach here in Step 4.3.",
                        style = MaterialTheme.typography.bodySmall,
                        color = Color(0xFF9AA8BE),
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
    }
}
