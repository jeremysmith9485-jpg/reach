package dev.reach.android

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.FilterChip
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Slider
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import uniffi.reach_android.SavedHostInfo
import kotlin.math.roundToInt

@OptIn(ExperimentalLayoutApi::class)
@Composable
fun HostSettingsDialog(
    host: SavedHostInfo,
    onSave: (
        codec: String,
        bitrateMbps: Int,
        presentationMode: String,
        audio: Boolean,
        liveResize: Boolean,
        targetFps: Int,
        displayScalePct: Int,
        hdrEnabled: Boolean,
        wolMacsCsv: String,
    ) -> Unit,
    onForget: () -> Unit,
    onDismiss: () -> Unit,
) {
    var codec by remember(host) { mutableStateOf(host.codecPref) }
    var bitrate by remember(host) { mutableFloatStateOf(host.maxBitrateMbps.toFloat().coerceIn(5f, 120f)) }
    var presentation by remember(host) { mutableStateOf(host.presentationMode) }
    var audio by remember(host) { mutableStateOf(host.audioEnabled) }
    var liveResize by remember(host) { mutableStateOf(host.liveResize) }
    var targetFps by remember(host) { mutableIntStateOf(host.targetFps.toInt()) }
    var displayScalePct by remember(host) { mutableIntStateOf(host.displayScalePct.toInt()) }
    var hdrEnabled by remember(host) { mutableStateOf(host.hdrEnabled) }
    var wolMacsText by remember(host) { mutableStateOf(host.wolMacs.joinToString(", ")) }

    AlertDialog(
        onDismissRequest = onDismiss,
        title = {
            Column {
                Text("Stream Settings — ${host.name}", fontWeight = FontWeight.Bold)
                Text(
                    host.shortId,
                    style = MaterialTheme.typography.bodySmall,
                    fontFamily = FontFamily.Monospace,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
        },
        text = {
            Column(
                modifier = Modifier
                    .fillMaxWidth()
                    .heightIn(max = 460.dp)
                    .verticalScroll(rememberScrollState()),
                verticalArrangement = Arrangement.spacedBy(10.dp),
            ) {
                Text("Preferred Codec", style = MaterialTheme.typography.labelLarge)
                FlowRow(
                    horizontalArrangement = Arrangement.spacedBy(6.dp),
                    verticalArrangement = Arrangement.spacedBy(6.dp),
                ) {
                    listOf(
                        "auto" to "Auto",
                        "av1" to "AV1",
                        "hevc" to "HEVC",
                        "h264" to "H.264",
                    ).forEach { (id, label) ->
                        FilterChip(
                            selected = codec == id,
                            onClick = { codec = id },
                            label = { Text(label) },
                            modifier = Modifier.heightIn(min = 48.dp),
                        )
                    }
                }

                Text("Max Bitrate Cap: ${bitrate.roundToInt()} Mbps", style = MaterialTheme.typography.labelLarge)
                Slider(
                    value = bitrate,
                    onValueChange = { bitrate = it },
                    valueRange = 5f..120f,
                )

                Text("Target Refresh Rate", style = MaterialTheme.typography.labelLarge)
                FlowRow(
                    horizontalArrangement = Arrangement.spacedBy(6.dp),
                    verticalArrangement = Arrangement.spacedBy(6.dp),
                ) {
                    listOf(
                        0 to "Auto",
                        15 to "15 Hz (Low BW)",
                        30 to "30 Hz (Stability)",
                        60 to "60 Hz",
                        120 to "120 Hz",
                        144 to "144 Hz",
                    ).forEach { (hz, label) ->
                        FilterChip(
                            selected = targetFps == hz,
                            onClick = { targetFps = hz },
                            label = { Text(label) },
                            modifier = Modifier.heightIn(min = 48.dp),
                        )
                    }
                }

                Text("Display Scale (DPI)", style = MaterialTheme.typography.labelLarge)
                FlowRow(
                    horizontalArrangement = Arrangement.spacedBy(6.dp),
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
                            onClick = { displayScalePct = pct },
                            label = { Text(label) },
                            modifier = Modifier.heightIn(min = 48.dp),
                        )
                    }
                }

                Text("Presentation Mode", style = MaterialTheme.typography.labelLarge)
                FlowRow(
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                    verticalArrangement = Arrangement.spacedBy(6.dp),
                ) {
                    FilterChip(
                        selected = presentation == "low_lat",
                        onClick = { presentation = "low_lat" },
                        label = { Text("Lowest Latency") },
                        modifier = Modifier.heightIn(min = 48.dp),
                    )
                    FilterChip(
                        selected = presentation == "smooth",
                        onClick = { presentation = "smooth" },
                        label = { Text("Smooth") },
                        modifier = Modifier.heightIn(min = 48.dp),
                    )
                }

                ReachToggleRow(
                    title = "Forward Host Audio",
                    checked = audio,
                    onCheckedChange = { audio = it },
                )
                ReachToggleRow(
                    title = "Auto-Resize Host Display",
                    subtitle = "Match host virtual display to this screen (turn OFF on phones or to keep your PC's native desktop resolution)",
                    checked = liveResize,
                    onCheckedChange = { liveResize = it },
                )
                ReachToggleRow(
                    title = "HDR 10-bit (PQ)",
                    checked = hdrEnabled,
                    onCheckedChange = { hdrEnabled = it },
                )

                OutlinedTextField(
                    value = wolMacsText,
                    onValueChange = { wolMacsText = it },
                    label = { Text("Wake-on-LAN MAC Address(es)") },
                    placeholder = { Text("Auto-detected on connect (e.g. AA:BB:CC:DD:EE:FF)") },
                    supportingText = { Text("Comma-separated physical NIC MACs for Wake PC") },
                    singleLine = true,
                    modifier = Modifier.fillMaxWidth(),
                )

                Spacer(Modifier.height(4.dp))
                OutlinedButton(
                    onClick = onForget,
                    colors = ButtonDefaults.outlinedButtonColors(contentColor = MaterialTheme.colorScheme.error),
                    modifier = Modifier.fillMaxWidth().heightIn(min = 48.dp),
                ) {
                    Text("Forget Host & Revoke Trust")
                }
            }
        },
        confirmButton = {
            Button(
                onClick = {
                    onSave(
                        codec,
                        bitrate.roundToInt(),
                        presentation,
                        audio,
                        liveResize,
                        targetFps,
                        displayScalePct,
                        hdrEnabled,
                        wolMacsText,
                    )
                },
                modifier = Modifier.heightIn(min = 44.dp),
            ) {
                Text("Save")
            }
        },
        dismissButton = {
            TextButton(
                onClick = onDismiss,
                modifier = Modifier.heightIn(min = 44.dp),
            ) {
                Text("Cancel")
            }
        },
    )
}
