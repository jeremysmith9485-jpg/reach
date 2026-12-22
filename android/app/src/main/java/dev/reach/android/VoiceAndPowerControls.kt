package dev.reach.android

/**
 * Pure-Kotlin voice meter, push-to-talk gating, and reboot reconnect formatting helpers.
 * Kept free of Android framework calls so unit tests run directly under JUnit.
 */
enum class MicMeterZone {
    SILENT,
    NOMINAL,
    WARM,
    PEAK,
}

object VoiceAndPowerControls {
    fun clampMeterLevel(level: Float): Float =
        if (level.isNaN() || level.isInfinite()) 0f else level.coerceIn(0f, 1f)

    fun meterZone(level: Float): MicMeterZone {
        val v = clampMeterLevel(level)
        return when {
            v < 0.03f -> MicMeterZone.SILENT
            v < 0.62f -> MicMeterZone.NOMINAL
            v < 0.85f -> MicMeterZone.WARM
            else -> MicMeterZone.PEAK
        }
    }

    fun shouldTransmitMic(micEnabled: Boolean, pttMode: Boolean, pttHeld: Boolean): Boolean =
        micEnabled && (!pttMode || pttHeld)

    fun formatMicStatusLabel(micEnabled: Boolean, pttMode: Boolean, pttHeld: Boolean): String =
        when {
            !micEnabled -> "Mic off"
            pttMode && pttHeld -> "Transmitting (PTT)"
            pttMode -> "PTT armed — hold to talk"
            else -> "Mic live (Always-On)"
        }

    fun isRebootReconnectMessage(statusMessage: String, remainingSecs: UInt): Boolean =
        remainingSecs > 30u ||
            statusMessage.contains("Restarting", ignoreCase = true) ||
            statusMessage.contains("Windows login", ignoreCase = true)

    fun formatReconnectTitle(hostName: String, isRebooting: Boolean): String =
        if (isRebooting) "Restarting $hostName..." else "Reconnecting to $hostName"
}
