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
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.Canvas
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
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
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.rounded.AccessibilityNew
import androidx.compose.material.icons.rounded.CastConnected
import androidx.compose.material.icons.rounded.FolderOpen
import androidx.compose.material.icons.rounded.PlayArrow
import androidx.compose.material.icons.rounded.Security
import androidx.compose.material.icons.rounded.Speed
import androidx.compose.material.icons.rounded.Stop
import androidx.compose.material.icons.rounded.Tune
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.FilterChip
import androidx.compose.material3.Icon
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Slider
import androidx.compose.material3.Surface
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
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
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
import uniffi.reach_android.setAndroidTrustedPeerPermissions
import uniffi.reach_android.setDiagnosticSection
import uniffi.reach_android.startAndroidHostPairing
import java.io.File

@OptIn(ExperimentalLayoutApi::class)
@Composable
fun HostTab(
    onStatusMessage: (String) -> Unit,
) {
    val context = LocalContext.current
    val scope = rememberCoroutineScope()
    val ext = ReachColors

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

    val hostingNow = snapshot.hosting || AndroidHostService.isRunning

    Column(
        modifier = Modifier
            .fillMaxSize()
            .verticalScroll(rememberScrollState())
            .padding(16.dp),
        verticalArrangement = Arrangement.spacedBy(14.dp),
    ) {
        ReachSectionCard(
            title = "Share This Screen",
            subtitle = "MediaProjection + hardware MediaCodec stream",
            icon = Icons.Rounded.CastConnected,
            badge = {
                ReachStatusPill(
                    label = if (hostingNow) "Live" else "Idle",
                    color = if (hostingNow) ext.online else MaterialTheme.colorScheme.onSurfaceVariant,
                    containerColor = if (hostingNow) ext.onlineContainer else MaterialTheme.colorScheme.surfaceVariant,
                )
            },
        ) {
            FlowRow(
                horizontalArrangement = Arrangement.spacedBy(10.dp),
                verticalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                if (!hostingNow) {
                    Button(
                        onClick = { startHostingClicked() },
                        colors = ButtonDefaults.buttonColors(
                            containerColor = ext.online,
                            contentColor = Color.Black,
                        ),
                        modifier = Modifier.heightIn(min = 48.dp),
                    ) {
                        Icon(Icons.Rounded.PlayArrow, contentDescription = null, modifier = Modifier.size(18.dp))
                        Spacer(Modifier.width(6.dp))
                        Text("Start Android Host")
                    }
                } else {
                    Button(
                        onClick = {
                            AndroidHostService.stop(context)
                            onStatusMessage("Stopped Android host")
                        },
                        colors = ButtonDefaults.buttonColors(
                            containerColor = MaterialTheme.colorScheme.error,
                            contentColor = MaterialTheme.colorScheme.onError,
                        ),
                        modifier = Modifier.heightIn(min = 48.dp),
                    ) {
                        Icon(Icons.Rounded.Stop, contentDescription = null, modifier = Modifier.size(18.dp))
                        Spacer(Modifier.width(6.dp))
                        Text("Stop Host")
                    }
                }
            }
            Spacer(Modifier.height(6.dp))
            Text(
                text = snapshot.statusMessage,
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )

            if (snapshot.lastError.isNotEmpty() || AndroidHostService.lastServiceError.isNotEmpty()) {
                val err = AndroidHostService.lastServiceError.ifEmpty { snapshot.lastError }
                Spacer(Modifier.height(6.dp))
                Text(err, color = MaterialTheme.colorScheme.error, style = MaterialTheme.typography.bodySmall)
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
                Text("Connection Ticket", style = MaterialTheme.typography.labelLarge)
                Spacer(Modifier.height(4.dp))
                SelectionContainer {
                    Surface(
                        shape = MaterialTheme.shapes.small,
                        color = MaterialTheme.colorScheme.surfaceVariant,
                        modifier = Modifier.fillMaxWidth(),
                    ) {
                        Text(
                            snapshot.ticketCode,
                            fontFamily = FontFamily.Monospace,
                            fontSize = 11.sp,
                            modifier = Modifier.padding(10.dp),
                        )
                    }
                }
                Spacer(Modifier.height(8.dp))
                FlowRow(
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                    verticalArrangement = Arrangement.spacedBy(6.dp),
                ) {
                    OutlinedButton(
                        onClick = {
                            val cb = context.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
                            cb.setPrimaryClip(ClipData.newPlainText("Reach Ticket", snapshot.ticketCode))
                            onStatusMessage("Copied Android host ticket")
                        },
                        modifier = Modifier.heightIn(min = 48.dp),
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
                            modifier = Modifier.heightIn(min = 48.dp),
                        ) {
                            Text("Pair New Device (PIN + QR)")
                        }
                    }
                }
            }

            if (snapshot.pairingOpen) {
                Spacer(Modifier.height(12.dp))
                Surface(
                    shape = MaterialTheme.shapes.medium,
                    color = ext.subtleSurface,
                    border = BorderStroke(1.dp, ext.cardBorder),
                    modifier = Modifier.fillMaxWidth(),
                ) {
                    Row(
                        modifier = Modifier.padding(14.dp),
                        horizontalArrangement = Arrangement.spacedBy(12.dp),
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        Column(modifier = Modifier.weight(1f)) {
                            Text(
                                "PIN: ${snapshot.pairingPin}",
                                style = MaterialTheme.typography.headlineSmall,
                                fontWeight = FontWeight.Bold,
                                color = ext.online,
                            )
                            Text("Scan QR or enter PIN on client", style = MaterialTheme.typography.bodySmall)
                            Spacer(Modifier.height(8.dp))
                            FlowRow(
                                horizontalArrangement = Arrangement.spacedBy(8.dp),
                                verticalArrangement = Arrangement.spacedBy(6.dp),
                            ) {
                                OutlinedButton(
                                    onClick = {
                                        val cb = context.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
                                        cb.setPrimaryClip(ClipData.newPlainText("Reach Pairing", snapshot.pairingCode))
                                        onStatusMessage("Copied pairing code")
                                    },
                                    modifier = Modifier.heightIn(min = 44.dp),
                                ) {
                                    Text("Copy Code")
                                }
                                OutlinedButton(
                                    onClick = {
                                        cancelAndroidHostPairing()
                                        snapshot = getAndroidHostSnapshot()
                                    },
                                    modifier = Modifier.heightIn(min = 44.dp),
                                ) {
                                    Text("Cancel")
                                }
                            }
                        }
                        if (snapshot.qrSize > 0u && snapshot.qrModules.isNotEmpty()) {
                            QrMatrixCanvas(
                                size = snapshot.qrSize.toInt(),
                                modules = snapshot.qrModules,
                                contentDescriptionText = "Pairing QR code with PIN ${snapshot.pairingPin}",
                                modifier = Modifier.size(136.dp),
                            )
                        }
                    }
                }
            }
        }

        ReachSectionCard(
            title = "Encoder Settings",
            subtitle = "Hardware encoders: ${hwCodecs.joinToString(", ").ifEmpty { "none" }}",
            icon = Icons.Rounded.Tune,
        ) {
            Text("Preferred Codec", style = MaterialTheme.typography.labelLarge)
            FlowRow(
                horizontalArrangement = Arrangement.spacedBy(6.dp),
                verticalArrangement = Arrangement.spacedBy(6.dp),
            ) {
                listOf("auto", "av1", "hevc", "h264").forEach { c ->
                    val enabled = c == "auto" || hwCodecs.contains(c)
                    FilterChip(
                        selected = preferredCodec == c,
                        enabled = enabled && !snapshot.hosting,
                        onClick = { preferredCodec = c },
                        label = { Text(c.uppercase()) },
                        modifier = Modifier.heightIn(min = 48.dp),
                    )
                }
            }
            Spacer(Modifier.height(10.dp))
            Text("Max Bitrate: $bitrateMbps Mbps", style = MaterialTheme.typography.labelLarge)
            Slider(
                value = bitrateMbps.toFloat(),
                onValueChange = { bitrateMbps = it.toInt() },
                valueRange = 5f..60f,
                enabled = !snapshot.hosting,
            )
            Text("Max Long Edge: ${maxLongEdge}px", style = MaterialTheme.typography.labelLarge)
            FlowRow(
                horizontalArrangement = Arrangement.spacedBy(6.dp),
                verticalArrangement = Arrangement.spacedBy(6.dp),
            ) {
                listOf(1280, 1920, 2560).forEach { edge ->
                    FilterChip(
                        selected = maxLongEdge == edge,
                        enabled = !snapshot.hosting,
                        onClick = { maxLongEdge = edge },
                        label = { Text("${edge}p") },
                        modifier = Modifier.heightIn(min = 48.dp),
                    )
                }
            }
        }

        ReachSectionCard(
            title = "Remote Input Control",
            icon = Icons.Rounded.AccessibilityNew,
        ) {
            val activeInput = if (snapshot.hosting) {
                snapshot.inputBackend
            } else {
                AndroidHostInputRouter.currentBackendLabel(context)
            }
            Text("Active Backend: $activeInput", style = MaterialTheme.typography.titleSmall)
            if (snapshot.activePeerId.isNotEmpty()) {
                Text(
                    "Injected Events: ${snapshot.inputEventsInjected}",
                    fontFamily = FontFamily.Monospace,
                    fontSize = 11.sp,
                    color = ext.online,
                )
            }
            val accState = when {
                accConnected -> "Connected"
                accEnabled -> "Enabled (waiting for bind)"
                else -> "Disabled"
            }
            Spacer(Modifier.height(4.dp))
            Text("AccessibilityService: $accState", style = MaterialTheme.typography.bodySmall)
            Text("Shizuku: $shizukuLabel", style = MaterialTheme.typography.bodySmall)
            Spacer(Modifier.height(4.dp))
            ReachToggleRow(
                title = "Prefer Shizuku (ADB Mouse & Keyboard)",
                checked = preferShizuku,
                onCheckedChange = { v ->
                    preferShizuku = v
                    AndroidHostInputRouter.setPreferShizuku(context, v)
                },
            )
            Spacer(Modifier.height(6.dp))
            FlowRow(
                horizontalArrangement = Arrangement.spacedBy(8.dp),
                verticalArrangement = Arrangement.spacedBy(6.dp),
            ) {
                OutlinedButton(
                    onClick = {
                        ReachAccessibilityService.openAccessibilitySettings(context)
                        onStatusMessage("Enable 'Reach Remote Input' in Accessibility settings")
                    },
                    modifier = Modifier.heightIn(min = 48.dp),
                ) {
                    Text(if (accConnected) "Accessibility Settings" else "Enable Accessibility")
                }
                OutlinedButton(
                    onClick = {
                        if (ShizukuInputBackend.requestPermission()) {
                            shizukuLabel = ShizukuInputBackend.statusLabel(context)
                            onStatusMessage("Requested Shizuku input permission")
                        } else {
                            shizukuLabel = ShizukuInputBackend.statusLabel(context)
                            onStatusMessage("Shizuku status: $shizukuLabel")
                        }
                    },
                    modifier = Modifier.heightIn(min = 48.dp),
                ) {
                    Text("Request Shizuku")
                }
            }
        }

        ReachSectionCard(
            title = "Files & Clipboard Sharing",
            icon = Icons.Rounded.FolderOpen,
        ) {
            ReachToggleRow(
                title = "Allow Incoming Files to Inbox",
                checked = allowIncomingFiles,
                onCheckedChange = { v ->
                    allowIncomingFiles = v
                    setAllowIncomingFiles(v)
                },
            )
            ReachToggleRow(
                title = "Sync Clipboard (Text & Images)",
                subtitle = if (clipStatus.lastSummary.isNotEmpty()) "${clipStatus.lastSummary} (${clipStatus.syncedCount} synced)" else null,
                checked = allowClipboardSync,
                onCheckedChange = { v ->
                    allowClipboardSync = v
                    setAllowClipboardSync(v)
                },
            )
            Spacer(Modifier.height(8.dp))
            val clientConnected = snapshot.activePeerId.isNotEmpty()
            FlowRow(
                horizontalArrangement = Arrangement.spacedBy(8.dp),
                verticalArrangement = Arrangement.spacedBy(6.dp),
            ) {
                Button(
                    enabled = clientConnected,
                    onClick = { pickHostFilesLauncher.launch(arrayOf("*/*")) },
                    modifier = Modifier.heightIn(min = 48.dp),
                ) {
                    Text("Send File(s)")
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
                    modifier = Modifier.heightIn(min = 48.dp),
                ) {
                    Text("Push Clipboard")
                }
                if (clipStatus.remoteFileCount > 0u) {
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
                        modifier = Modifier.heightIn(min = 48.dp),
                    ) {
                        Text("Pull Files (${clipStatus.remoteFileCount})")
                    }
                }
            }

            if (transfers.isNotEmpty()) {
                Spacer(Modifier.height(10.dp))
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.SpaceBetween,
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    Text("Transfers (${transfers.size})", style = MaterialTheme.typography.labelLarge)
                    OutlinedButton(
                        onClick = { clearFinishedFileTransfers() },
                        modifier = Modifier.heightIn(min = 44.dp),
                    ) {
                        Text("Clear Done", fontSize = 12.sp)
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
                            .padding(vertical = 4.dp),
                        horizontalArrangement = Arrangement.SpaceBetween,
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        Column(modifier = Modifier.weight(1f)) {
                            Text("${tr.direction}: ${tr.fileName} (${tr.status})", fontSize = 12.sp)
                            LinearProgressIndicator(progress = { frac }, modifier = Modifier.fillMaxWidth())
                            if (tr.error.isNotEmpty()) {
                                Text(tr.error, color = MaterialTheme.colorScheme.error, fontSize = 11.sp)
                            }
                        }
                        if (tr.status == "in_progress" || tr.status == "hashing") {
                            OutlinedButton(
                                onClick = { cancelFileTransfer(tr.transferId) },
                                modifier = Modifier.padding(start = 8.dp).heightIn(min = 44.dp),
                            ) {
                                Text("Cancel", fontSize = 11.sp)
                            }
                        }
                    }
                }
            }

            if (inboxFiles.isNotEmpty()) {
                Spacer(Modifier.height(10.dp))
                Text("Reach Inbox (${inboxFiles.size} files)", style = MaterialTheme.typography.labelLarge)
                inboxFiles.take(8).forEach { path ->
                    val f = File(path)
                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .padding(vertical = 3.dp),
                        horizontalArrangement = Arrangement.SpaceBetween,
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        Text(
                            "${f.name} (${f.length()} B)",
                            fontSize = 12.sp,
                            fontFamily = FontFamily.Monospace,
                            modifier = Modifier.weight(1f),
                        )
                        OutlinedButton(
                            onClick = {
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
                            },
                            modifier = Modifier.heightIn(min = 44.dp),
                        ) {
                            Text("Open", fontSize = 12.sp)
                        }
                    }
                }
            }
        }

        ReachSectionCard(
            title = "Encoder Self-Test",
            icon = Icons.Rounded.Speed,
        ) {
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
                modifier = Modifier.heightIn(min = 48.dp),
            ) {
                Text(if (benchRunning) "Encoding 30 frames..." else "Test Hardware MediaCodec Encode (30 frames)")
            }
            hwEncBenchOutput?.let { out ->
                Spacer(Modifier.height(8.dp))
                Text(out, fontFamily = FontFamily.Monospace, fontSize = 11.sp)
            }
        }

        if (trustedPeers.isNotEmpty()) {
            ReachSectionCard(
                title = "Trusted Clients (${trustedPeers.size})",
                icon = Icons.Rounded.Security,
            ) {
                trustedPeers.forEach { peer ->
                    Column(
                        modifier = Modifier
                            .fillMaxWidth()
                            .padding(vertical = 6.dp),
                        verticalArrangement = Arrangement.spacedBy(6.dp),
                    ) {
                        Row(
                            modifier = Modifier.fillMaxWidth(),
                            horizontalArrangement = Arrangement.SpaceBetween,
                            verticalAlignment = Alignment.CenterVertically,
                        ) {
                            Column(modifier = Modifier.weight(1f)) {
                                Text(peer.name, style = MaterialTheme.typography.titleSmall)
                                Text(peer.shortId, fontFamily = FontFamily.Monospace, fontSize = 11.sp)
                            }
                            OutlinedButton(
                                onClick = {
                                    scope.launch {
                                        trustedPeers = withContext(Dispatchers.IO) { revokeAndroidTrustedPeer(peer.endpointId) }
                                        onStatusMessage("Revoked ${peer.name}")
                                    }
                                },
                                modifier = Modifier.heightIn(min = 48.dp),
                            ) {
                                Text("Revoke")
                            }
                        }
                        FlowRow(
                            horizontalArrangement = Arrangement.spacedBy(8.dp),
                            verticalArrangement = Arrangement.spacedBy(4.dp),
                        ) {
                            FilterChip(
                                selected = !peer.allowInput,
                                onClick = {
                                    scope.launch {
                                        trustedPeers = withContext(Dispatchers.IO) {
                                            setAndroidTrustedPeerPermissions(
                                                peer.endpointId,
                                                !peer.allowInput,
                                                peer.allowFiles,
                                                peer.allowClipboard,
                                                peer.allowMicGamepads,
                                            )
                                        }
                                    }
                                },
                                label = { Text("View-Only") },
                            )
                            FilterChip(
                                selected = peer.allowFiles,
                                onClick = {
                                    scope.launch {
                                        trustedPeers = withContext(Dispatchers.IO) {
                                            setAndroidTrustedPeerPermissions(
                                                peer.endpointId,
                                                peer.allowInput,
                                                !peer.allowFiles,
                                                peer.allowClipboard,
                                                peer.allowMicGamepads,
                                            )
                                        }
                                    }
                                },
                                label = { Text("Files") },
                            )
                            FilterChip(
                                selected = peer.allowClipboard,
                                onClick = {
                                    scope.launch {
                                        trustedPeers = withContext(Dispatchers.IO) {
                                            setAndroidTrustedPeerPermissions(
                                                peer.endpointId,
                                                peer.allowInput,
                                                peer.allowFiles,
                                                !peer.allowClipboard,
                                                peer.allowMicGamepads,
                                            )
                                        }
                                    }
                                },
                                label = { Text("Clipboard") },
                            )
                            FilterChip(
                                selected = peer.allowMicGamepads,
                                onClick = {
                                    scope.launch {
                                        trustedPeers = withContext(Dispatchers.IO) {
                                            setAndroidTrustedPeerPermissions(
                                                peer.endpointId,
                                                peer.allowInput,
                                                peer.allowFiles,
                                                peer.allowClipboard,
                                                !peer.allowMicGamepads,
                                            )
                                        }
                                    }
                                },
                                label = { Text("Mic/Pads") },
                            )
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
    contentDescriptionText: String,
    modifier: Modifier = Modifier,
) {
    Canvas(
        modifier = modifier.semantics {
            contentDescription = contentDescriptionText
        },
    ) {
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
