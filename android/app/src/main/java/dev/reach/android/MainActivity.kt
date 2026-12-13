package dev.reach.android

import android.content.Context
import android.net.wifi.WifiManager
import android.os.Build
import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.compose.foundation.layout.Arrangement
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
import androidx.compose.material3.Button
import androidx.compose.material3.Card
import androidx.compose.material3.CardDefaults
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TopAppBar
import androidx.compose.material3.darkColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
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
import uniffi.reach_android.ParsedTicketInfo
import uniffi.reach_android.buildDiagnosticReport
import uniffi.reach_android.discoverLanHosts
import uniffi.reach_android.initAndroidCore
import uniffi.reach_android.logInfo
import uniffi.reach_android.parseTicketCode
import uniffi.reach_android.probeHostStatus
import uniffi.reach_android.recentLogLines
import uniffi.reach_android.setDiagnosticSection
import uniffi.reach_android.setRelayUrl

class MainActivity : ComponentActivity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        enableEdgeToEdge()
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
                    ReachAndroidScreen()
                }
            }
        }
    }
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun ReachAndroidScreen() {
    val context = LocalContext.current
    val scope = rememberCoroutineScope()

    var coreInfo by remember { mutableStateOf<CoreInfo?>(null) }
    var deviceProbe by remember { mutableStateOf<AndroidDeviceProbe?>(null) }
    var statusBanner by remember { mutableStateOf("Initializing Rust core...") }
    var lastShareFile by remember { mutableStateOf<File?>(null) }

    var lanScanning by remember { mutableStateOf(false) }
    var lanHosts by remember { mutableStateOf<List<DiscoveredHostInfo>>(emptyList()) }

    var ticketInput by remember { mutableStateOf("") }
    var parsedTicket by remember { mutableStateOf<ParsedTicketInfo?>(null) }
    var probeBusy by remember { mutableStateOf(false) }
    var probeResult by remember { mutableStateOf<HostProbeInfo?>(null) }
    var probeError by remember { mutableStateOf<String?>(null) }

    var relayInput by remember { mutableStateOf("") }
    var logLines by remember { mutableStateOf<List<String>>(emptyList()) }

    fun refreshLogs() {
        logLines = recentLogLines(25u)
    }

    LaunchedEffect(Unit) {
        withContext(Dispatchers.IO) {
            val deviceName = "${Build.MANUFACTURER} ${Build.MODEL}".trim()
            val info = initAndroidCore(context.filesDir.absolutePath, deviceName)
            val probe = AndroidDiagnostics.probeDevice(context)
            setDiagnosticSection("Android Device & MediaCodec", probe.formatDiagnosticSection())
            logInfo("Android diagnostics ready (${probe.displaySummary})")
            coreInfo = info
            relayInput = info.customRelayUrl
            deviceProbe = probe
            logLines = recentLogLines(25u)
            statusBanner = "Rust core online (${info.shortId}) — ready for 4.2 streaming UI"
        }
    }

    fun launchProbe(code: String) {
        val trimmed = code.trim()
        if (trimmed.isEmpty() || probeBusy) return
        probeBusy = true
        probeError = null
        probeResult = null
        scope.launch {
            val res = withContext(Dispatchers.IO) {
                runCatching { probeHostStatus(trimmed, 8000u) }
            }
            res.onSuccess {
                probeResult = it
                statusBanner = "Host ${it.hostName} reachable via ${it.pathBadge} (%.1f ms)".format(it.rttMs)
            }.onFailure {
                probeError = it.message ?: it.toString()
                statusBanner = "Host probe failed: ${probeError}"
            }
            refreshLogs()
            probeBusy = false
        }
    }

    Scaffold(
        topBar = {
            TopAppBar(
                title = {
                    Column {
                        Text("Reach (Android)", fontWeight = FontWeight.Bold)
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
                                    val report = buildDiagnosticReport()
                                    LogExporter.exportReport(context, report)
                                }
                                out.onSuccess { exported ->
                                    lastShareFile = exported.shareFile
                                    statusBanner = "Exported logs to ${exported.displayPath}"
                                }.onFailure { err ->
                                    statusBanner = "Log export failed: ${err.message}"
                                }
                                refreshLogs()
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
    ) { padding ->
        Column(
            modifier = Modifier
                .fillMaxSize()
                .padding(padding)
                .verticalScroll(rememberScrollState())
                .padding(16.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            // Card 1: Core Identity & Relay Settings
            SectionCard("1. Rust Core & Device Identity (cargo-ndk + UniFFI)") {
                val info = coreInfo
                if (info == null) {
                    Text("Loading libreach_android.so...")
                } else {
                    Text("Device: ${info.deviceName}", fontWeight = FontWeight.SemiBold)
                    Text("Endpoint ID: ${info.shortId} (v${info.version}, sha ${info.gitSha})")
                    SelectionContainer {
                        Text(
                            info.endpointId,
                            fontSize = 11.sp,
                            fontFamily = FontFamily.Monospace,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                    }
                    Text("Relay: ${info.relayModeLabel}")
                    Spacer(Modifier.height(8.dp))
                    Row(
                        modifier = Modifier.fillMaxWidth(),
                        horizontalArrangement = Arrangement.spacedBy(8.dp),
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        OutlinedTextField(
                            value = relayInput,
                            onValueChange = { relayInput = it },
                            label = { Text("Custom Relay URL (blank = n0 default)") },
                            singleLine = true,
                            modifier = Modifier.weight(1f),
                        )
                        Button(onClick = {
                            scope.launch {
                                val res = withContext(Dispatchers.IO) {
                                    runCatching { setRelayUrl(relayInput) }
                                }
                                res.onSuccess { saved ->
                                    relayInput = saved
                                    val refreshed = withContext(Dispatchers.IO) {
                                        initAndroidCore(context.filesDir.absolutePath, "${Build.MANUFACTURER} ${Build.MODEL}")
                                    }
                                    coreInfo = refreshed
                                    statusBanner = if (saved.isEmpty()) "Reset to n0 Public Relays" else "Saved custom relay: $saved"
                                }.onFailure { err ->
                                    statusBanner = "Invalid relay URL: ${err.message}"
                                }
                                refreshLogs()
                            }
                        }) {
                            Text("Save")
                        }
                    }
                }
            }

            // Card 2: LAN Discovery & Live Host Probe
            SectionCard("2. LAN Discovery & Live QUIC Host Probe") {
                Row(
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    Button(
                        enabled = !lanScanning,
                        onClick = {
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
                                refreshLogs()
                            }
                        },
                    ) {
                        Text(if (lanScanning) "Scanning LAN..." else "Scan LAN (2.5s)")
                    }
                    Text(
                        "${lanHosts.size} host(s) on subnet",
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }

                lanHosts.forEach { host ->
                    Card(
                        colors = CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.surfaceVariant),
                        modifier = Modifier
                            .fillMaxWidth()
                            .padding(top = 8.dp),
                    ) {
                        Row(
                            modifier = Modifier
                                .fillMaxWidth()
                                .padding(12.dp),
                            horizontalArrangement = Arrangement.SpaceBetween,
                            verticalAlignment = Alignment.CenterVertically,
                        ) {
                            Column(modifier = Modifier.weight(1f)) {
                                Text(host.hostName, fontWeight = FontWeight.Bold)
                                Text(
                                    "${host.shortId} • ${host.sourceIp} (${host.addrCount} addr)",
                                    style = MaterialTheme.typography.bodySmall,
                                )
                            }
                            Button(
                                enabled = !probeBusy,
                                onClick = {
                                    ticketInput = host.ticketCode
                                    launchProbe(host.ticketCode)
                                },
                            ) {
                                Text("Probe")
                            }
                        }
                    }
                }

                Spacer(Modifier.height(10.dp))
                OutlinedTextField(
                    value = ticketInput,
                    onValueChange = { ticketInput = it },
                    label = { Text("Paste reach1:... or reachpair1:... code") },
                    singleLine = true,
                    modifier = Modifier.fillMaxWidth(),
                )
                Spacer(Modifier.height(8.dp))
                Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    OutlinedButton(onClick = {
                        runCatching { parseTicketCode(ticketInput) }
                            .onSuccess { parsed ->
                                parsedTicket = parsed
                                probeError = null
                                statusBanner = "Valid ${parsed.kind} ticket for ${parsed.hostName}"
                            }
                            .onFailure { err ->
                                parsedTicket = null
                                probeError = err.message
                                statusBanner = "Invalid ticket: ${err.message}"
                            }
                    }) {
                        Text("Validate Code")
                    }
                    Button(
                        enabled = !probeBusy && ticketInput.isNotBlank(),
                        onClick = { launchProbe(ticketInput) },
                    ) {
                        Text(if (probeBusy) "Probing..." else "Probe Host Over QUIC")
                    }
                }

                parsedTicket?.let { p ->
                    Text(
                        "Parsed: kind=${p.kind} host=${p.hostName} (${p.shortId}) relay=${p.hasRelay}" +
                            if (p.pin.isNotEmpty()) " pin=${p.pin}" else "",
                        modifier = Modifier.padding(top = 8.dp),
                        color = MaterialTheme.colorScheme.secondary,
                    )
                }
                probeResult?.let { pr ->
                    Text(
                        "PROBE OK: ${pr.hostName} | Path: ${pr.pathBadge} (${pr.pathLabel}) | " +
                            "Paired=${pr.paired} | Busy=${pr.busyWithPeer}",
                        modifier = Modifier.padding(top = 8.dp),
                        color = Color(0xFF4CD97B),
                        fontWeight = FontWeight.SemiBold,
                    )
                }
                probeError?.let { err ->
                    Text(
                        "Error: $err",
                        modifier = Modifier.padding(top = 8.dp),
                        color = Color(0xFFFF7A7A),
                    )
                }
            }

            // Card 3: Tablet Hardware & MediaCodec Diagnostics
            SectionCard("3. Hardware Video Decoders (MediaCodec)") {
                val probe = deviceProbe
                if (probe == null) {
                    Text("Probing MediaCodec...")
                } else {
                    Text("${probe.deviceTitle} • ${probe.osSummary}", fontWeight = FontWeight.SemiBold)
                    Text("Display: ${probe.displaySummary}")
                    Spacer(Modifier.height(6.dp))
                    probe.decoders.forEach { dec ->
                        val decList = if (dec.decoders.isEmpty()) "none (SW)" else dec.decoders.joinToString(", ")
                        Text(
                            "${dec.mimeLabel}: $decList\n  low_latency=${dec.lowLatencySupported} • ${dec.maxSummary}",
                            fontSize = 12.sp,
                            fontFamily = FontFamily.Monospace,
                            modifier = Modifier.padding(vertical = 2.dp),
                        )
                    }
                }
            }

            // Card 4: Recent Logs
            SectionCard("4. Rust Core Log Tail (${logLines.size} lines)") {
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.End,
                ) {
                    OutlinedButton(onClick = { refreshLogs() }) {
                        Text("Refresh Logs")
                    }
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
