package dev.reach.android

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import uniffi.reach_android.PairOutcomeInfo
import uniffi.reach_android.pairWithHost
import uniffi.reach_android.parseTicketCode
import uniffi.reach_android.saveHostFromTicket

@Composable
fun PairHostDialog(
    initialCode: String,
    onOpenQr: () -> Unit,
    onPaired: (PairOutcomeInfo) -> Unit,
    onSavedOnly: () -> Unit,
    onDismiss: () -> Unit,
) {
    val scope = rememberCoroutineScope()
    var code by remember(initialCode) { mutableStateOf(initialCode) }
    var pin by remember(initialCode) { mutableStateOf("") }
    var hostSummary by remember { mutableStateOf<String?>(null) }
    var busy by remember { mutableStateOf(false) }
    var feedback by remember { mutableStateOf<Pair<Boolean, String>?>(null) }

    LaunchedEffect(code) {
        val trimmed = code.trim()
        if (trimmed.isEmpty()) {
            hostSummary = null
            return@LaunchedEffect
        }
        runCatching { parseTicketCode(trimmed) }
            .onSuccess { p ->
                hostSummary = "${p.hostName} (${p.shortId})"
                if (p.pin.isNotEmpty() && pin.isBlank()) {
                    pin = p.pin
                }
            }
            .onFailure {
                hostSummary = null
            }
    }

    AlertDialog(
        onDismissRequest = { if (!busy) onDismiss() },
        title = { Text("Pair or Add Host", fontWeight = FontWeight.Bold) },
        text = {
            Column(verticalArrangement = Arrangement.spacedBy(10.dp)) {
                Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    OutlinedButton(
                        enabled = !busy,
                        onClick = onOpenQr,
                        modifier = Modifier.weight(1f),
                    ) {
                        Text("Scan QR Code")
                    }
                    OutlinedButton(
                        enabled = !busy && code.isNotBlank(),
                        onClick = {
                            scope.launch {
                                val res = withContext(Dispatchers.IO) {
                                    runCatching { saveHostFromTicket(code) }
                                }
                                res.onSuccess {
                                    feedback = true to "Saved ${it.name} to launcher"
                                    onSavedOnly()
                                }.onFailure { err ->
                                    feedback = false to (err.message ?: "Invalid code")
                                }
                            }
                        },
                    ) {
                        Text("Save Only")
                    }
                }

                OutlinedTextField(
                    value = code,
                    onValueChange = { code = it },
                    label = { Text("reachpair1:... or reach1:... code") },
                    singleLine = true,
                    modifier = Modifier.fillMaxWidth(),
                )

                hostSummary?.let {
                    Text(
                        "Host: $it",
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.secondary,
                    )
                }

                OutlinedTextField(
                    value = pin,
                    onValueChange = { pin = it },
                    label = { Text("6-digit Pairing PIN (auto-filled for QR)") },
                    singleLine = true,
                    modifier = Modifier.fillMaxWidth(),
                )

                feedback?.let { (ok, msg) ->
                    Text(
                        msg,
                        color = if (ok) Color(0xFF4CD97B) else Color(0xFFFF7A7A),
                        style = MaterialTheme.typography.bodySmall,
                    )
                }
            }
        },
        confirmButton = {
            Button(
                enabled = !busy && code.isNotBlank() && pin.isNotBlank(),
                onClick = {
                    busy = true
                    feedback = null
                    scope.launch {
                        val res = withContext(Dispatchers.IO) {
                            runCatching { pairWithHost(code, pin) }
                        }
                        busy = false
                        res.onSuccess { out ->
                            if (out.accepted) {
                                onPaired(out)
                            } else {
                                feedback = false to out.message
                            }
                        }.onFailure { err ->
                            feedback = false to (err.message ?: "Pairing error")
                        }
                    }
                },
            ) {
                Text(if (busy) "Pairing..." else "Pair Now")
            }
        },
        dismissButton = {
            TextButton(enabled = !busy, onClick = onDismiss) {
                Text("Close")
            }
        },
    )
}
