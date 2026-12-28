package dev.reach.android

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class PhonePresetsAndMacrosTest {

    @Test
    fun nativeFitPreservesEvenDimensionsAndClampsMinimum() {
        val normal = computePresetViewport(2400, 1080, 420, ResolutionPreset.NATIVE_FIT)
        assertEquals(2400, normal.widthPx)
        assertEquals(1080, normal.heightPx)
        assertEquals(420, normal.effectiveDensityDpi)
        assertEquals(1.0f, normal.scaleFactor, 0.0001f)

        val odd = computePresetViewport(1921, 1081, 320, ResolutionPreset.NATIVE_FIT)
        assertEquals(0, odd.widthPx % 2)
        assertEquals(0, odd.heightPx % 2)

        val tiny = computePresetViewport(320, 240, 160, ResolutionPreset.NATIVE_FIT)
        assertEquals(640, tiny.widthPx)
        assertEquals(480, tiny.heightPx)
    }

    @Test
    fun crisp1080pPreservesAspectInLandscapeAndPortrait() {
        val phoneLand = computePresetViewport(3120, 1440, 560, ResolutionPreset.CRISP_1080P)
        assertEquals(2340, phoneLand.widthPx)
        assertEquals(1080, phoneLand.heightPx)

        val phonePort = computePresetViewport(1440, 3120, 560, ResolutionPreset.CRISP_1080P)
        assertEquals(1080, phonePort.widthPx)
        assertEquals(2340, phonePort.heightPx)

        val uhd = computePresetViewport(3840, 2160, 480, ResolutionPreset.CRISP_1080P)
        assertEquals(1920, uhd.widthPx)
        assertEquals(1080, uhd.heightPx)

        val tab = computePresetViewport(2560, 1600, 320, ResolutionPreset.CRISP_1080P)
        assertEquals(1728, tab.widthPx)
        assertEquals(1080, tab.heightPx)
    }

    @Test
    fun fast720pScalesDownWithoutUpscalingSmallScreens() {
        val phoneLand = computePresetViewport(2400, 1080, 420, ResolutionPreset.FAST_720P)
        assertEquals(1600, phoneLand.widthPx)
        assertEquals(720, phoneLand.heightPx)

        val fhd = computePresetViewport(1920, 1080, 320, ResolutionPreset.FAST_720P)
        assertEquals(1280, fhd.widthPx)
        assertEquals(720, fhd.heightPx)

        val phonePort = computePresetViewport(1080, 2400, 420, ResolutionPreset.FAST_720P)
        assertEquals(720, phonePort.widthPx)
        assertEquals(1600, phonePort.heightPx)

        val small = computePresetViewport(800, 600, 160, ResolutionPreset.FAST_720P)
        assertEquals(800, small.widthPx)
        assertEquals(600, small.heightPx)
        assertEquals(1.0f, small.scaleFactor, 0.0001f)
    }

    @Test
    fun presetScalesEffectiveDensityProportionallyAndRespectsFloor() {
        val scaled = computePresetViewport(3840, 2160, 480, ResolutionPreset.CRISP_1080P)
        assertEquals(240, scaled.effectiveDensityDpi)

        val floored = computePresetViewport(3840, 2160, 160, ResolutionPreset.FAST_720P)
        assertEquals(120, floored.effectiveDensityDpi)
    }

    @Test
    fun enumIdParsingFallsBackSafely() {
        assertEquals(OrientationLockMode.LANDSCAPE, OrientationLockMode.fromId("landscape"))
        assertEquals(OrientationLockMode.PORTRAIT, OrientationLockMode.fromId("portrait"))
        assertEquals(OrientationLockMode.AUTO, OrientationLockMode.fromId("auto"))
        assertEquals(OrientationLockMode.AUTO, OrientationLockMode.fromId("unknown"))
        assertEquals(OrientationLockMode.AUTO, OrientationLockMode.fromId(null))

        assertEquals(ResolutionPreset.CRISP_1080P, ResolutionPreset.fromId("crisp_1080p"))
        assertEquals(ResolutionPreset.FAST_720P, ResolutionPreset.fromId("fast_720p"))
        assertEquals(ResolutionPreset.NATIVE_FIT, ResolutionPreset.fromId("native_fit"))
        assertEquals(ResolutionPreset.NATIVE_FIT, ResolutionPreset.fromId("bogus"))
        assertEquals(ResolutionPreset.NATIVE_FIT, ResolutionPreset.fromId(null))
    }

    @Test
    fun sessionMacrosDefineExpectedHidChordsAndClipboardFlag() {
        assertEquals(5, SessionMacro.entries.size)

        assertEquals(listOf(0xE2u, 0x2Bu), SessionMacro.ALT_TAB.hidChord)
        assertFalse(SessionMacro.ALT_TAB.syncClipboardFirst)

        assertEquals(listOf(0xE3u, 0x07u), SessionMacro.WIN_D.hidChord)
        assertFalse(SessionMacro.WIN_D.syncClipboardFirst)

        assertEquals(listOf(0xE3u, 0x2Bu), SessionMacro.WIN_TAB.hidChord)
        assertFalse(SessionMacro.WIN_TAB.syncClipboardFirst)

        assertEquals(listOf(0xE0u, 0xE2u, 0x4Cu), SessionMacro.CTRL_ALT_DEL.hidChord)
        assertFalse(SessionMacro.CTRL_ALT_DEL.syncClipboardFirst)

        assertEquals(listOf(0xE0u, 0x19u), SessionMacro.PASTE.hidChord)
        assertTrue(SessionMacro.PASTE.syncClipboardFirst)
    }

    @Test
    fun portraitHandheldSessionViewportUsesWidescreenGamingResolutions() {
        val native = computeSessionViewport(1080, 2400, 420, ResolutionPreset.NATIVE_FIT, portraitHandheldMode = true)
        assertEquals(1920, native.widthPx)
        assertEquals(1080, native.heightPx)
        assertEquals(240, native.effectiveDensityDpi)

        val crisp = computeSessionViewport(1080, 2400, 420, ResolutionPreset.CRISP_1080P, portraitHandheldMode = true)
        assertEquals(1920, crisp.widthPx)
        assertEquals(1080, crisp.heightPx)
        assertEquals(240, crisp.effectiveDensityDpi)

        val fast = computeSessionViewport(1080, 2400, 420, ResolutionPreset.FAST_720P, portraitHandheldMode = true)
        assertEquals(1280, fast.widthPx)
        assertEquals(720, fast.heightPx)
        assertEquals(160, fast.effectiveDensityDpi)

        val normal = computeSessionViewport(1080, 2400, 420, ResolutionPreset.NATIVE_FIT, portraitHandheldMode = false)
        assertEquals(1080, normal.widthPx)
        assertEquals(2400, normal.heightPx)
        assertEquals(420, normal.effectiveDensityDpi)
    }

    @Test
    fun shouldSendAutoDisplayResizeBlocksWhenDisabledOrImeOpen() {
        assertTrue(
            shouldSendAutoDisplayResize(
                started = true,
                liveResizeEnabled = true,
                isInPipMode = false,
                imeInsetPx = 0,
                viewportW = 1920,
                viewportH = 1200,
            ),
        )
        assertFalse(
            shouldSendAutoDisplayResize(
                started = true,
                liveResizeEnabled = false,
                isInPipMode = false,
                imeInsetPx = 0,
                viewportW = 1920,
                viewportH = 1200,
            ),
        )
        assertFalse(
            shouldSendAutoDisplayResize(
                started = true,
                liveResizeEnabled = true,
                isInPipMode = false,
                imeInsetPx = 420,
                viewportW = 1920,
                viewportH = 1200,
            ),
        )
        assertFalse(
            shouldSendAutoDisplayResize(
                started = true,
                liveResizeEnabled = true,
                isInPipMode = true,
                imeInsetPx = 0,
                viewportW = 1920,
                viewportH = 1200,
            ),
        )
        assertFalse(
            shouldSendAutoDisplayResize(
                started = false,
                liveResizeEnabled = true,
                isInPipMode = false,
                imeInsetPx = 0,
                viewportW = 1920,
                viewportH = 1200,
            ),
        )
        assertFalse(
            shouldSendAutoDisplayResize(
                started = true,
                liveResizeEnabled = true,
                isInPipMode = false,
                imeInsetPx = 0,
                viewportW = 0,
                viewportH = 1200,
            ),
        )
    }
}
