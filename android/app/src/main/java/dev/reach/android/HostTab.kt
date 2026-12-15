package dev.reach.android

import android.Manifest
import android.app.Activity
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.media.projection.MediaProjectionManager
import android.os.Build
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.Canvas
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.Card
import androidx.compose.material3.CardDefaults
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Slider
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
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
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.core.content.ContextCompat
import androidx.core.content.FileProvider
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import uniffi.reach_android.AndroidHostSnapshot
import uniffi.reach_android.AndroidTrustedPeerInfo
import uniffi.reach_android.ClipboardStatusInfo
import uniffi.reach_android.FileTransferInfo
import uniffi.reach_android.cancelAndroidHostPairing
import uniffi.reach_android.cancelFileTransfer
import uniffi.reach_android.clearFinishedFileTransfers
import uniffi.reach_android.getAllowClipboardSync
import uniffi.reach_android.getAllowIncomingFiles
import uniffi.reach_android.getAndroidHostSnapshot
import uniffi.reach_android.getClipboardStatus
import uniffi.reach_android.getFileTransfers
import uniffi.reach_android.listAndroidTrustedPeers
import uniffi.reach_android.listInboxFiles
import uniffi.reach_android.pullRemoteClipboardFiles
import uniffi.reach_android.revokeAndroidTrustedPeer
import uniffi.reach_android.sendClipboardImagePng
import uniffi.reach_android.sendClipboardText
import uniffi.reach_android.sendFileFromPath
import uniffi.reach_android.setAllowClipboardSync
import uniffi.reach_android.setAllowIncomingFiles
import uniffi.reach_android.setDiagnosticSection
import uniffi.reach_android.startAndroidHostPairing
import java.io.File

@Composable
fun HostTab(
    onStatusMessage: (String) -> Unit,
) {
    val context = LocalContext.current
    val scope = rememberCoroutineScope()

    var preferredCodec by remember { mutableStateOf("auto") }
    var bitrateMbps by remember { mutableIntStateOf(20) }
    var maxLongEdge by remember { mutableIntStateOf(1920) }

    var snapshot by remember { mutableStateOf(getAndroidHostSnapshot()) }
    var trustedPeers by remember { mutableStateOf<List<AndroidTrustedPeerInfo>>(emptyList()) }
    var hwEncBenchOutput by remember { mutableStateOf<String?>(null) }
    var benchRunning by remember { mutableStateOf(false) }

    var preferShizuku by remember { mutableStateOf(AndroidHostInputRouter.isPreferShizuku(context)) }
    var accConnected by remember { mutableStateOf(ReachAccessibilityService.isConnected()) }
    var accEnabled by remember { mutableStateOf(ReachAccessibilityService.isEnabledInSettings(context)) }
    var shizukuLabel by remember { mutableStateOf(ShizukuInputBackend.statusLabel(context)) }

    var allowIncomingFiles by remember { mutableStateOf(getAllowIncomingFiles()) }
    var allowClipboardSync by remember { mutableStateOf(getAllowClipboardSync()) }
    var clipStatus by remember { mutableStateOf<ClipboardStatusInfo>(getClipboardStatus()) }
    var transfers by remember { mutableStateOf<List<FileTransferInfo>>(emptyList()) }
    var inboxFiles by remember { mutableStateOf<List<String>>(emptyList()) }

    val hwCodecs = remember { AndroidScreenEncoder.supportedHardwareCodecs() }

    LaunchedEffect(Unit) {
        ShizukuInputBackend.init(context)
        trustedPeers = withContext(Dispatchers.IO) { listAndroidTrustedPeers() }
        while (true) {
            snapshot = getAndroidHostSnapshot()
            accConnected = ReachAccessibilityService.isConnected()
            accEnabled = ReachAccessibilityService.isEnabledInSettings(context)
            shizukuLabel = ShizukuInputBackend.statusLabel(context)
            withContext(Dispatchers.IO) {
                if (snapshot.hosting) {
                    trustedPeers = listAndroidTrustedPeers()
                }
                transfers = getFileTransfers()
                clipStatus = getClipboardStatus()
                inboxFiles = listInboxFiles()
            }
            delay(500L)
        }
    }

    val pickHostFilesLauncher = rememberLauncherForActivityResult(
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
                res.onSuccess { count ->
                    onStatusMessage("Sending $count file(s) from Android host")
                }.onFailure { err ->
                    onStatusMessage("Host file send failed: ${err.message}")
                }
            }
        }
    }

    val projectionLauncher = rememberLauncherForActivityResult(
        contract = ActivityResultContracts.StartActivityForResult(),
    ) { res ->
        val data = res.data
        if (res.resultCode == Activity.RESULT_OK && data != null) {
            AndroidHostService.start(
                context = context,
                resultCode = res.resultCode,
                data = data,
                preferredCodec = preferredCodec,
                bitrateMbps = bitrateMbps,
                maxLongEdge = maxLongEdge,
            )
            onStatusMessage("Started Android MediaProjection host")
        } else {
            onStatusMessage("Screen capture permission cancelled")
        }
    }

    fun launchProjectionConsent() {
        val mpm = context.getSystemService(Context.MEDIA_PROJECTION_SERVICE) as MediaProjectionManager
        projectionLauncher.launch(mpm.createScreenCaptureIntent())
    }

    val notifLauncher = rememberLauncherForActivityResult(
        contract = ActivityResultContracts.RequestPermission(),
    ) { _ ->
        launchProjectionConsent()
    }

    fun startHostingClicked() {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU &&
            ContextCompat.checkSelfPermission(context, Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED
        ) {
            notifLauncher.launch(Manifest.permission.POST_NOTIFICATIONS)
        } else {
            launchProjectionConsent()
        }
    }

    Column(
        modifier = Modifier
            .fillMaxSize()
            .verticalScroll(rememberScrollState())
            .padding(16.dp),
        verticalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        HostCard("Share This Android Screen (MediaProjection + Hardware MediaCodec)") {
            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.spacedBy(10.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                if (!snapshot.hosting && !AndroidHostService.isRunning) {
                    Button(
                        onClick = { startHostingClicked() },
                        colors = ButtonDefaults.buttonColors(containerColor = Color(0xFF2E9150)),
                    ) {
                        Text("Start Android Host")
                    }
                } else {
                    Button(
                        onClick = {
                            AndroidHostService.stop(context)
                            onStatusMessage("Stopped Android host")
                        },
                        colors = ButtonDefaults.buttonColors(containerColor = Color(0xFFB33838)),
                    ) {
                        Text("Stop Host")
                    }
                }
                Text(
                    text = snapshot.statusMessage,
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.secondary,
                )
            }

            if (snapshot.lastError.isNotEmpty() || AndroidHostService.lastServiceError.isNotEmpty()) {
                val err = AndroidHostService.lastServiceError.ifEmpty { snapshot.lastError }
                Spacer(Modifier.height(6.dp))
                Text(err, color = MaterialTheme.colorScheme.error, fontSize = 12.sp)
            }

            if (snapshot.statsLine.isNotEmpty()) {
                Spacer(Modifier.height(6.dp))
                Text(
                    snapshot.statsLine,
                    fontFamily = FontFamily.Monospace,
                    fontSize = 11.sp,
                    color = MaterialTheme.colorScheme.primary,
                )
            }

            if (snapshot.ticketCode.isNotEmpty()) {
                Spacer(Modifier.height(10.dp))
                Text("Connection Ticket", fontWeight = FontWeight.SemiBold, fontSize = 13.sp)
                SelectionContainer {
                    Text(
                        snapshot.ticketCode,
                        fontFamily = FontFamily.Monospace,
                        fontSize = 11.sp,
                        modifier = Modifier.padding(vertical = 4.dp),
                    )
                }
                Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    OutlinedButton(
                        onClick = {
                            val cb = context.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
                            cb.setPrimaryClip(ClipData.newPlainText("Reach Ticket", snapshot.ticketCode))
                            onStatusMessage("Copied Android host ticket")
                        },
                    ) {
                        Text("Copy Ticket")
                    }
                    if (!snapshot.pairingOpen) {
                        Button(
                            onClick = {
                                scope.launch {
                                    val res = withContext(Dispatchers.IO) { runCatching { startAndroidHostPairing() } }
                                    res.onSuccess { snapshot = it }
                                        .onFailure { onStatusMessage("Pair error: ${it.message}") }
                                }
                            },
                        ) {
                            Text("Pair New Device (PIN + QR)")
                        }
                    }
                }
            }

            if (snapshot.pairingOpen) {
                Spacer(Modifier.height(10.dp))
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.spacedBy(12.dp),
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    Column(modifier = Modifier.weight(1f)) {
                        Text(
                            "PIN: ${snapshot.pairingPin}",
                            style = MaterialTheme.typography.headlineSmall,
                            fontWeight = FontWeight.Bold,
                            color = MaterialTheme.colorScheme.secondary,
                        )
                        Text("Scan QR or enter PIN on the client", fontSize = 12.sp)
                        Spacer(Modifier.height(6.dp))
                        Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                            OutlinedButton(
                                onClick = {
                                    val cb = context.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
                                    cb.setPrimaryClip(ClipData.newPlainText("Reach Pairing", snapshot.pairingCode))
                                    onStatusMessage("Copied pairing code")
                                },
                            ) {
                                Text("Copy Code")
                            }
                            OutlinedButton(onClick = {
                                cancelAndroidHostPairing()
                                snapshot = getAndroidHostSnapshot()
                            }) {
                                Text("Cancel")
                            }
                        }
                    }
                    if (snapshot.qrSize > 0u && snapshot.qrModules.isNotEmpty()) {
                        QrMatrixCanvas(snapshot.qrSize.toInt(), snapshot.qrModules, Modifier.size(136.dp))
                    }
                }
            }
        }

        HostCard("Encoder Settings (next Start)") {
            Text("Hardware Encoders Detected: ${hwCodecs.joinToString(", ")}", fontSize = 12.sp)
            Spacer(Modifier.height(6.dp))
            Row(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                listOf("auto", "av1", "hevc", "h264").forEach { c ->
                    val enabled = c == "auto" || hwCodecs.contains(c)
                    OutlinedButton(
                        enabled = enabled && !snapshot.hosting,
                        onClick = { preferredCodec = c },
                        colors = if (preferredCodec == c) {
                            ButtonDefaults.outlinedButtonColors(containerColor = MaterialTheme.colorScheme.primary.copy(alpha = 0.2f))
                        } else {
                            ButtonDefaults.outlinedButtonColors()
                        },
                    ) {
                        Text(c.uppercase(), fontSize = 11.sp)
                    }
                }
            }
            Spacer(Modifier.height(8.dp))
            Text("Max Bitrate: $bitrateMbps Mbps")
            Slider(
                value = bitrateMbps.toFloat(),
                onValueChange = { bitrateMbps = it.toInt() },
                valueRange = 5f..60f,
                enabled = !snapshot.hosting,
            )
            Text("Max Long Edge Resolution: ${maxLongEdge}px (aspect ratio locked)")
            Row(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                listOf(1280, 1920, 2560).forEach { edge ->
                    OutlinedButton(
                        enabled = !snapshot.hosting,
                        onClick = { maxLongEdge = edge },
                        colors = if (maxLongEdge == edge) {
                            ButtonDefaults.outlinedButtonColors(containerColor = MaterialTheme.colorScheme.primary.copy(alpha = 0.2f))
                        } else {
                            ButtonDefaults.outlinedButtonColors()
                        },
                    ) {
                        Text("${edge}p", fontSize = 12.sp)
                    }
                }
            }
        }

        HostCard("Input Control Backend") {
            val activeInput = if (snapshot.hosting) {
                snapshot.inputBackend
            } else {
                AndroidHostInputRouter.currentBackendLabel(context)
            }
            Text("Active Backend: $activeInput", fontWeight = FontWeight.SemiBold, fontSize = 13.sp)
            if (snapshot.activePeerId.isNotEmpty()) {
                Text(
                    "Injected Events: ${snapshot.inputEventsInjected}",
                    fontFamily = FontFamily.Monospace,
                    fontSize = 11.sp,
                    color = MaterialTheme.colorScheme.secondary,
                )
            }
            val accState = when {
                accConnected -> "Connected"
                accEnabled -> "Enabled (waiting for bind)"
                else -> "Disabled"
            }
            Text("AccessibilityService: $accState (tap, drag, scroll, basic keys)", fontSize = 12.sp)
            Text("Shizuku: $shizukuLabel", fontSize = 12.sp)
            Spacer(Modifier.height(6.dp))
            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.SpaceBetween,
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Text("Prefer Shizuku (ADB Mouse/Keyboard)", fontSize = 13.sp)
                Switch(
                    checked = preferShizuku,
                    onCheckedChange = { v ->
                        preferShizuku = v
                        AndroidHostInputRouter.setPreferShizuku(context, v)
                    },
                )
            }
            Spacer(Modifier.height(6.dp))
            Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                OutlinedButton(onClick = {
                    ReachAccessibilityService.openAccessibilitySettings(context)
                    onStatusMessage("Enable 'Reach Remote Input' in Accessibility settings")
                }) {
                    Text(if (accConnected) "Accessibility Settings" else "Enable Accessibility", fontSize = 12.sp)
                }
                OutlinedButton(onClick = {
                    if (ShizukuInputBackend.requestPermission()) {
                        shizukuLabel = ShizukuInputBackend.statusLabel(context)
                        onStatusMessage("Requested Shizuku input permission")
                    } else {
                        shizukuLabel = ShizukuInputBackend.statusLabel(context)
                        onStatusMessage("Shizuku status: $shizukuLabel")
                    }
                }) {
                    Text("Request Shizuku", fontSize = 12.sp)
                }
            }
        }

        HostCard("File & Clipboard Sharing") {
            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.SpaceBetween,
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Text("Allow Incoming Files -> Inbox", fontSize = 13.sp)
                Switch(
                    checked = allowIncomingFiles,
                    onCheckedChange = { v ->
                        allowIncomingFiles = v
                        setAllowIncomingFiles(v)
                    },
                )
            }
            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.SpaceBetween,
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Text("Sync Clipboard (Text & Images)", fontSize = 13.sp)
                Switch(
                    checked = allowClipboardSync,
                    onCheckedChange = { v ->
                        allowClipboardSync = v
                        setAllowClipboardSync(v)
                    },
                )
            }
            if (clipStatus.lastSummary.isNotEmpty()) {
                Text(
                    "Clipboard: ${clipStatus.lastSummary} (synced=${clipStatus.syncedCount})",
                    fontSize = 11.sp,
                    color = MaterialTheme.colorScheme.secondary,
                )
            }
            Spacer(Modifier.height(8.dp))
            val clientConnected = snapshot.activePeerId.isNotEmpty()
            Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                Button(
                    enabled = clientConnected,
                    onClick = { pickHostFilesLauncher.launch(arrayOf("*/*")) },
                ) {
                    Text("Send File(s)", fontSize = 12.sp)
                }
                OutlinedButton(
                    enabled = clientConnected,
                    onClick = {
                        scope.launch(Dispatchers.IO) {
                            val clip = ClipboardHelper.readCurrentClip(context)
                            val msg = when (clip) {
                                is LocalClip.Text -> {
                                    if (runCatching { sendClipboardText(clip.text) }.getOrDefault(false)) {
                                        "Pushed clipboard text to peer"
                                    } else {
                                        "Clipboard push skipped (unchanged or blocked)"
                                    }
                                }
                                is LocalClip.PngBytes -> {
                                    if (runCatching { sendClipboardImagePng(clip.bytes) }.getOrDefault(false)) {
                                        "Pushed clipboard image to peer"
                                    } else {
                                        "Clipboard push skipped"
                                    }
                                }
                                null -> "Android clipboard is empty"
                            }
                            withContext(Dispatchers.Main) { onStatusMessage(msg) }
                        }
                    },
                ) {
                    Text("Push Clipboard", fontSize = 12.sp)
                }
            }
            if (clipStatus.remoteFileCount > 0u) {
                Spacer(Modifier.height(6.dp))
                OutlinedButton(
                    enabled = clientConnected,
                    onClick = {
                        scope.launch {
                            val res = withContext(Dispatchers.IO) { runCatching { pullRemoteClipboardFiles() } }
                            res.onSuccess { pulled ->
                                onStatusMessage("Pulled ${pulled.size} clipboard file(s) to Inbox")
                            }.onFailure { err ->
                                onStatusMessage("Pull failed: ${err.message}")
                            }
                        }
                    },
                ) {
                    Text("Pull Remote Clipboard Files (${clipStatus.remoteFileCount})", fontSize = 12.sp)
                }
            }

            if (transfers.isNotEmpty()) {
                Spacer(Modifier.height(8.dp))
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.SpaceBetween,
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    Text("Transfers (${transfers.size})", fontWeight = FontWeight.SemiBold, fontSize = 12.sp)
                    OutlinedButton(onClick = { clearFinishedFileTransfers() }) {
                        Text("Clear Done", fontSize = 11.sp)
                    }
                }
                transfers.forEach { tr ->
                    val frac = if (tr.totalBytes > 0uL) {
                        (tr.transferredBytes.toDouble() / tr.totalBytes.toDouble()).toFloat().coerceIn(0f, 1f)
                    } else {
                        0f
                    }
                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .padding(vertical = 3.dp),
                        horizontalArrangement = Arrangement.SpaceBetween,
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        Column(modifier = Modifier.weight(1f)) {
                            Text("${tr.direction}: ${tr.fileName} (${tr.status})", fontSize = 11.sp)
                            LinearProgressIndicator(progress = { frac }, modifier = Modifier.fillMaxWidth())
                            if (tr.error.isNotEmpty()) {
                                Text(tr.error, color = MaterialTheme.colorScheme.error, fontSize = 10.sp)
                            }
                        }
                        if (tr.status == "in_progress" || tr.status == "hashing") {
                            OutlinedButton(onClick = { cancelFileTransfer(tr.transferId) }) {
                                Text("Cancel", fontSize = 10.sp)
                            }
                        }
                    }
                }
            }

            if (inboxFiles.isNotEmpty()) {
                Spacer(Modifier.height(8.dp))
                Text("Reach Inbox (${inboxFiles.size} files)", fontWeight = FontWeight.SemiBold, fontSize = 12.sp)
                inboxFiles.take(8).forEach { path ->
                    val f = File(path)
                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .padding(vertical = 2.dp),
                        horizontalArrangement = Arrangement.SpaceBetween,
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        Text(
                            "${f.name} (${f.length()} B)",
                            fontSize = 11.sp,
                            fontFamily = FontFamily.Monospace,
                            modifier = Modifier.weight(1f),
                        )
                        OutlinedButton(onClick = {
                            runCatching {
                                val uri = FileProvider.getUriForFile(
                                    context,
                                    "${context.packageName}.fileprovider",
                                    f,
                                )
                                val mime = context.contentResolver.getType(uri) ?: "*/*"
                                val intent = Intent(Intent.ACTION_VIEW).apply {
                                    setDataAndType(uri, mime)
                                    addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
                                }
                                context.startActivity(Intent.createChooser(intent, "Open ${f.name}"))
                            }.onFailure { err ->
                                onStatusMessage("Open failed: ${err.message}")
                            }
                        }) {
                            Text("Open", fontSize = 11.sp)
                        }
                    }
                }
            }
        }

        HostCard("Hardware Encoder Self-Test") {
            Button(
                enabled = !benchRunning && !snapshot.hosting,
                onClick = {
                    benchRunning = true
                    scope.launch {
                        val rep = withContext(Dispatchers.Default) {
                            runCatching { AndroidScreenEncoder.runHardwareEncoderSelfTest(preferredCodec) }
                                .getOrElse { "Hardware encoder benchmark failed: ${it.message}" }
                        }
                        hwEncBenchOutput = rep
                        withContext(Dispatchers.IO) {
                            setDiagnosticSection("Android Hardware Encoder Benchmark", rep)
                        }
                        benchRunning = false
                        onStatusMessage("Completed MediaCodec encoder benchmark")
                    }
                },
            ) {
                Text(if (benchRunning) "Encoding 30 frames..." else "Test Hardware MediaCodec Encode (30 frames)")
            }
            hwEncBenchOutput?.let { out ->
                Spacer(Modifier.height(6.dp))
                Text(out, fontFamily = FontFamily.Monospace, fontSize = 11.sp)
            }
        }

        if (trustedPeers.isNotEmpty()) {
            HostCard("Trusted Clients (${trustedPeers.size})") {
                trustedPeers.forEach { peer ->
                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .padding(vertical = 4.dp),
                        horizontalArrangement = Arrangement.SpaceBetween,
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        Column(modifier = Modifier.weight(1f)) {
                            Text(peer.name, fontWeight = FontWeight.SemiBold)
                            Text(peer.shortId, fontFamily = FontFamily.Monospace, fontSize = 11.sp)
                        }
                        OutlinedButton(onClick = {
                            scope.launch {
                                trustedPeers = withContext(Dispatchers.IO) { revokeAndroidTrustedPeer(peer.endpointId) }
                                onStatusMessage("Revoked ${peer.name}")
                            }
                        }) {
                            Text("Revoke")
                        }
                    }
                }
            }
        }
    }
}

@Composable
private fun QrMatrixCanvas(
    size: Int,
    modules: List<Boolean>,
    modifier: Modifier = Modifier,
) {
    Canvas(modifier = modifier) {
        drawRect(color = Color.White, size = this.size)
        val quiet = 2f
        val total = size + quiet * 2f
        val cell = this.size.minDimension / total
        for (y in 0 until size) {
            for (x in 0 until size) {
                if (modules[y * size + x]) {
                    drawRect(
                        color = Color.Black,
                        topLeft = Offset((x + quiet) * cell, (y + quiet) * cell),
                        size = Size(cell + 0.5f, cell + 0.5f),
                    )
                }
            }
        }
    }
}

@Composable
private fun HostCard(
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
