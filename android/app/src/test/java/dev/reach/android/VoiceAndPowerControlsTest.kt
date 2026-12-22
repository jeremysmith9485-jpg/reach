package dev.reach.android

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class VoiceAndPowerControlsTest {
    @Test
    fun clampAndClassifyMicMeterZones() {
        assertEquals(0f, VoiceAndPowerControls.clampMeterLevel(Float.NaN), 1e-6f)
        assertEquals(0f, VoiceAndPowerControls.clampMeterLevel(Float.POSITIVE_INFINITY), 1e-6f)
        assertEquals(0f, VoiceAndPowerControls.clampMeterLevel(-0.5f), 1e-6f)
        assertEquals(1f, VoiceAndPowerControls.clampMeterLevel(1.8f), 1e-6f)

        assertEquals(MicMeterZone.SILENT, VoiceAndPowerControls.meterZone(0f))
        assertEquals(MicMeterZone.SILENT, VoiceAndPowerControls.meterZone(0.02f))
        assertEquals(MicMeterZone.NOMINAL, VoiceAndPowerControls.meterZone(0.35f))
        assertEquals(MicMeterZone.WARM, VoiceAndPowerControls.meterZone(0.75f))
        assertEquals(MicMeterZone.PEAK, VoiceAndPowerControls.meterZone(0.92f))
    }

    @Test
    fun pushToTalkGatingAndLabels() {
        assertFalse(VoiceAndPowerControls.shouldTransmitMic(micEnabled = false, pttMode = false, pttHeld = false))
        assertTrue(VoiceAndPowerControls.shouldTransmitMic(micEnabled = true, pttMode = false, pttHeld = false))
        assertFalse(VoiceAndPowerControls.shouldTransmitMic(micEnabled = true, pttMode = true, pttHeld = false))
        assertTrue(VoiceAndPowerControls.shouldTransmitMic(micEnabled = true, pttMode = true, pttHeld = true))
        assertFalse(VoiceAndPowerControls.shouldTransmitMic(micEnabled = false, pttMode = true, pttHeld = true))

        assertEquals("Mic off", VoiceAndPowerControls.formatMicStatusLabel(false, false, false))
        assertEquals("Mic live (Always-On)", VoiceAndPowerControls.formatMicStatusLabel(true, false, false))
        assertEquals("PTT armed — hold to talk", VoiceAndPowerControls.formatMicStatusLabel(true, true, false))
        assertEquals("Transmitting (PTT)", VoiceAndPowerControls.formatMicStatusLabel(true, true, true))
    }

    @Test
    fun rebootReconnectDetectionAndTitle() {
        assertTrue(VoiceAndPowerControls.isRebootReconnectMessage("Connection lost", 85u))
        assertTrue(VoiceAndPowerControls.isRebootReconnectMessage("Restarting GAMING-PC...", 15u))
        assertFalse(VoiceAndPowerControls.isRebootReconnectMessage("Connection dropped", 28u))

        assertEquals(
            "Restarting GAMING-PC...",
            VoiceAndPowerControls.formatReconnectTitle("GAMING-PC", true),
        )
        assertEquals(
            "Reconnecting to GAMING-PC",
            VoiceAndPowerControls.formatReconnectTitle("GAMING-PC", false),
        )
    }
}
