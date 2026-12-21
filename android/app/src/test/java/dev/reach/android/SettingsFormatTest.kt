package dev.reach.android

import org.junit.Assert.assertEquals
import org.junit.Test

class SettingsFormatTest {
    @Test
    fun formatDisplayTargetSummaryHandlesPercentSignSafely() {
        val text = formatDisplayTargetSummary(
            previewW = 1080,
            previewH = 2152,
            densityDpi = 420,
            refreshHz = 120f,
            targetW = 1080u,
            targetH = 2152u,
            scalePermille = 2500u,
            refreshMhz = 120_000u,
        )
        assertEquals(
            "Viewport: 1080x2152 px @ 420 dpi (120.0 Hz)\nWindows Target: 1080x2152 @ 250% (120 Hz)",
            text,
        )
    }
}
