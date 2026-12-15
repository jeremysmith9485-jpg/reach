package dev.reach.android

import android.content.Context
import android.media.MediaCodecInfo
import android.media.MediaCodecList
import android.os.Build
import android.util.DisplayMetrics
import android.view.WindowManager

data class DecoderProbeEntry(
    val mimeLabel: String,
    val decoders: List<String>,
    val lowLatencySupported: Boolean,
    val maxSummary: String,
)

data class AndroidDeviceProbe(
    val deviceTitle: String,
    val osSummary: String,
    val displaySummary: String,
    val gamepadSummary: String,
    val inputSummary: String,
    val decoders: List<DecoderProbeEntry>,
    val encoders: List<DecoderProbeEntry>,
) {
    fun formatDiagnosticSection(): String = buildString {
        appendLine("Device: $deviceTitle")
        appendLine("Android: $osSummary | ABIs: ${Build.SUPPORTED_ABIS.joinToString()}")
        appendLine("Display: $displaySummary")
        appendLine(gamepadSummary)
        appendLine("Host Input Backends: $inputSummary")
        appendLine("Decoders:")
        decoders.forEach { d ->
            val hw = if (d.decoders.isEmpty()) "none (SW only)" else d.decoders.joinToString(", ")
            appendLine("  ${d.mimeLabel}: $hw | low_latency=${d.lowLatencySupported} | ${d.maxSummary}")
        }
        appendLine("Encoders:")
        encoders.forEach { e ->
            val hw = if (e.decoders.isEmpty()) "none (SW only)" else e.decoders.joinToString(", ")
            appendLine("  ${e.mimeLabel}: $hw | low_latency=${e.lowLatencySupported} | ${e.maxSummary}")
        }
    }
}

object AndroidDiagnostics {
    fun probeDevice(context: Context): AndroidDeviceProbe {
        val soc = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
            " | SoC: ${Build.SOC_MODEL}"
        } else {
            ""
        }
        val deviceTitle = "${Build.MANUFACTURER} ${Build.MODEL}$soc"
        val osSummary = "Android ${Build.VERSION.RELEASE} (API ${Build.VERSION.SDK_INT})"

        val displaySummary = readDisplaySummary(context)
        val gamepadSummary = AndroidGamepadManager.probeConnectedGamepads(context)
        val accConnected = ReachAccessibilityService.isConnected()
        val accEnabled = ReachAccessibilityService.isEnabledInSettings(context)
        val accLabel = when {
            accConnected -> "Connected"
            accEnabled -> "Enabled (binding)"
            else -> "Disabled"
        }
        val inputSummary = "Accessibility=$accLabel | Shizuku=${ShizukuInputBackend.statusLabel(context)}"
        val codecs = MediaCodecList(MediaCodecList.REGULAR_CODECS).codecInfos
        val targets = listOf(
            "AV1 (video/av01)" to "video/av01",
            "HEVC (video/hevc)" to "video/hevc",
            "H.264 (video/avc)" to "video/avc",
        )
        val decEntries = targets.map { (label, mime) -> probeMime(codecs, label, mime, wantEncoder = false) }
        val encEntries = targets.map { (label, mime) -> probeMime(codecs, label, mime, wantEncoder = true) }

        return AndroidDeviceProbe(
            deviceTitle = deviceTitle,
            osSummary = osSummary,
            displaySummary = displaySummary,
            gamepadSummary = gamepadSummary,
            inputSummary = inputSummary,
            decoders = decEntries,
            encoders = encEntries,
        )
    }

    @Suppress("DEPRECATION")
    private fun readDisplaySummary(context: Context): String {
        val wm = context.getSystemService(Context.WINDOW_SERVICE) as? WindowManager
            ?: return "unknown"
        return if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            val bounds = wm.currentWindowMetrics.bounds
            val dpi = context.resources.displayMetrics.densityDpi
            val disp = context.display
            val hz = disp?.mode?.refreshRate ?: 60f
            @Suppress("DEPRECATION")
            val hasHdr10 = disp?.hdrCapabilities?.supportedHdrTypes?.contains(
                android.view.Display.HdrCapabilities.HDR_TYPE_HDR10,
            ) == true
            "${bounds.width()}x${bounds.height()} @ %.1f Hz (${dpi} dpi, hdr10=$hasHdr10)".format(hz)
        } else {
            val dm = DisplayMetrics()
            wm.defaultDisplay?.getRealMetrics(dm)
            val hz = wm.defaultDisplay?.refreshRate ?: 60f
            "${dm.widthPixels}x${dm.heightPixels} @ %.1f Hz (${dm.densityDpi} dpi)".format(hz)
        }
    }

    private fun probeMime(
        codecs: Array<MediaCodecInfo>,
        label: String,
        mime: String,
        wantEncoder: Boolean,
    ): DecoderProbeEntry {
        val hwDecoders = mutableListOf<String>()
        var lowLatency = false
        var bestPixels = 0
        var bestDesc = "n/a"

        for (info in codecs) {
            if (info.isEncoder != wantEncoder) continue
            if (!info.supportedTypes.any { it.equals(mime, ignoreCase = true) }) continue
            if (info.isSoftwareOnly) continue

            hwDecoders.add(info.name)
            runCatching {
                val caps = info.getCapabilitiesForType(mime)
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R &&
                    caps.isFeatureSupported(MediaCodecInfo.CodecCapabilities.FEATURE_LowLatency)
                ) {
                    lowLatency = true
                }
                val vc = caps.videoCapabilities
                if (vc != null) {
                    val hasMain10 = when {
                        mime.equals("video/hevc", ignoreCase = true) -> caps.profileLevels?.any {
                            it.profile == MediaCodecInfo.CodecProfileLevel.HEVCProfileMain10 ||
                                it.profile == MediaCodecInfo.CodecProfileLevel.HEVCProfileMain10HDR10
                        } == true
                        mime.equals("video/av01", ignoreCase = true) && Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q -> caps.profileLevels?.any {
                            it.profile == MediaCodecInfo.CodecProfileLevel.AV1ProfileMain10 ||
                                it.profile == MediaCodecInfo.CodecProfileLevel.AV1ProfileMain10HDR10
                        } == true
                        else -> false
                    }
                    val maxW = vc.supportedWidths.upper
                    val maxH = vc.supportedHeights.upper
                    val px = maxW * maxH
                    if (px >= bestPixels) {
                        bestPixels = px
                        val maxFps = runCatching {
                            vc.getSupportedFrameRatesFor(
                                minOf(1920, maxW),
                                minOf(1080, maxH),
                            ).upper.toInt()
                        }.getOrDefault(60)
                        bestDesc = "max ${maxW}x${maxH} (1080p@${maxFps}fps, 10b=$hasMain10)"
                    }
                }
            }
        }

        return DecoderProbeEntry(
            mimeLabel = label,
            decoders = hwDecoders,
            lowLatencySupported = lowLatency,
            maxSummary = bestDesc,
        )
    }
}
