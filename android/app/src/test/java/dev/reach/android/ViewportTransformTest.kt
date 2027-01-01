package dev.reach.android

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class ViewportTransformTest {
    @Test
    fun aspectFitAtOneX_letterboxAndPillarbox() {
        // 16:9 stream in 4:3 view -> letterboxed vertically
        val letterbox = ViewportGeometry.computeVideoRect(
            viewW = 1200f,
            viewH = 900f,
            streamW = 1920,
            streamH = 1080,
            transform = ViewportTransform(),
        )
        assertEquals(1200f, letterbox.width, 0.01f)
        assertEquals(675f, letterbox.height, 0.01f)
        assertEquals(0f, letterbox.left, 0.01f)
        assertEquals(112.5f, letterbox.top, 0.01f)
        assertEquals(0f, letterbox.maxPanX, 0.01f)
        assertEquals(0f, letterbox.maxPanY, 0.01f)

        // 4:3 stream in 16:9 view -> pillarboxed horizontally
        val pillarbox = ViewportGeometry.computeVideoRect(
            viewW = 1920f,
            viewH = 1080f,
            streamW = 1200,
            streamH = 900,
            transform = ViewportTransform(),
        )
        assertEquals(1440f, pillarbox.width, 0.01f)
        assertEquals(1080f, pillarbox.height, 0.01f)
        assertEquals(240f, pillarbox.left, 0.01f)
        assertEquals(0f, pillarbox.top, 0.01f)
    }

    @Test
    fun pinchZoomAnchorsPointUnderFocalPoint() {
        val viewW = 1920f
        val viewH = 1080f
        val streamW = 1920
        val streamH = 1080
        val focalX = 1400f
        val focalY = 300f

        val before = ViewportTransform()
        val (nxBefore, nyBefore) = ViewportGeometry.viewCoordsToNormalized(
            px = focalX,
            py = focalY,
            viewW = viewW,
            viewH = viewH,
            streamW = streamW,
            streamH = streamH,
            transform = before,
        )

        val after = ViewportGeometry.applyPinchAndPan(
            current = before,
            viewW = viewW,
            viewH = viewH,
            streamW = streamW,
            streamH = streamH,
            oldFocalX = focalX,
            oldFocalY = focalY,
            newFocalX = focalX,
            newFocalY = focalY,
            scaleFactor = 2.0f,
        )

        assertEquals(2.0f, after.zoom, 0.001f)
        assertTrue(after.isZoomed)

        val (nxAfter, nyAfter) = ViewportGeometry.viewCoordsToNormalized(
            px = focalX,
            py = focalY,
            viewW = viewW,
            viewH = viewH,
            streamW = streamW,
            streamH = streamH,
            transform = after,
        )
        assertEquals(nxBefore, nxAfter, 0.01f)
        assertEquals(nyBefore, nyAfter, 0.01f)
    }

    @Test
    fun panClampsWithinBoundsAtOneXAndZoomed() {
        val atOneX = ViewportGeometry.clamp(
            current = ViewportTransform(zoom = 1f, panX = 350f, panY = -200f),
            viewW = 1600f,
            viewH = 900f,
            streamW = 1920,
            streamH = 1080,
        )
        assertEquals(0f, atOneX.panX, 0.001f)
        assertEquals(0f, atOneX.panY, 0.001f)

        // 2.5x zoom on 1600x900 gives scaled size 4000x2250 -> maxPan = (1200, 675)
        val zoomed = ViewportGeometry.panBy(
            current = ViewportTransform(zoom = 2.5f, panX = 0f, panY = 0f),
            viewW = 1600f,
            viewH = 900f,
            streamW = 1600,
            streamH = 900,
            dx = 5000f,
            dy = -5000f,
        )
        assertEquals(1200f, zoomed.panX, 0.01f)
        assertEquals(-675f, zoomed.panY, 0.01f)
    }

    @Test
    fun viewCoordsToNormalizedTracksZoomAndPan() {
        // 2.0x zoom on 1000x500, panned left by +200px (showing more of the left half)
        val tf = ViewportTransform(zoom = 2.0f, panX = 200f, panY = 0f)
        // Video rect: width=2000, height=1000, centerX=500+200=700 -> left=-300, right=1700
        // Screen pixel x=500 -> (500 - (-300)) / 2000 = 800 / 2000 = 0.4
        val (nx, ny) = ViewportGeometry.viewCoordsToNormalized(
            px = 500f,
            py = 250f,
            viewW = 1000f,
            viewH = 500f,
            streamW = 1000,
            streamH = 500,
            transform = tf,
        )
        assertEquals(0.4f, nx, 0.001f)
        assertEquals(0.5f, ny, 0.001f)
    }

    @Test
    fun ensureCursorVisibleAutoPansWhenApproachingEdge() {
        val tf = ViewportTransform(zoom = 2.0f, panX = 0f, panY = 0f)
        // 1000x500 view, 2x zoom -> video rect [-500..1500] x [-250..750]
        // cursorX = 0.90 -> pixel x = -500 + 0.9 * 2000 = 1300 (off-screen right!)
        val adjusted = ViewportGeometry.ensureCursorVisible(
            current = tf,
            viewW = 1000f,
            viewH = 500f,
            streamW = 1000,
            streamH = 500,
            cursorX = 0.90f,
            cursorY = 0.50f,
            marginPx = 50f,
        )
        assertTrue("Expected panX to shift negative to reveal right edge", adjusted.panX < -200f)
        val rect = ViewportGeometry.computeVideoRect(1000f, 500f, 1000, 500, adjusted)
        val cursorScreenX = rect.left + 0.90f * rect.width
        assertTrue("Cursor should now lie inside viewport", cursorScreenX <= 1000f - 49f)
    }

    @Test
    fun snapIfNearResetSnapsSmallZoomToOneX() {
        val snapped = ViewportGeometry.snapIfNearReset(ViewportTransform(zoom = 1.03f, panX = 12f, panY = -8f))
        assertEquals(1f, snapped.zoom, 0.001f)
        assertEquals(0f, snapped.panX, 0.001f)
        assertEquals(0f, snapped.panY, 0.001f)
        assertFalse(snapped.isZoomed)

        val kept = ViewportGeometry.snapIfNearReset(ViewportTransform(zoom = 1.25f, panX = 12f, panY = -8f))
        assertEquals(1.25f, kept.zoom, 0.001f)
        assertTrue(kept.isZoomed)
    }

    @Test
    fun centeredPanClampsToDisplayEdgesAtOneXWithNoVoid() {
        val viewW = 1600f
        val viewH = 900f
        val streamW = 1600
        val streamH = 900

        // At 1.0x zoom, centering on any corner must keep pan at (0, 0) so no off-edge void appears.
        val topLeftTf = ViewportGeometry.centerOnCursor(1f, viewW, viewH, streamW, streamH, 0f, 0f)
        assertEquals(0f, topLeftTf.panX, 0.01f)
        assertEquals(0f, topLeftTf.panY, 0.01f)
        val (sx0, sy0) = ViewportGeometry.normalizedToViewCoords(
            0f, 0f, viewW, viewH, streamW, streamH, topLeftTf, allowOverscroll = false,
        )
        assertEquals(0f, sx0, 0.01f)
        assertEquals(0f, sy0, 0.01f)

        val botRightTf = ViewportGeometry.centerOnCursor(1f, viewW, viewH, streamW, streamH, 1f, 1f)
        assertEquals(0f, botRightTf.panX, 0.01f)
        assertEquals(0f, botRightTf.panY, 0.01f)
        val (sx1, sy1) = ViewportGeometry.normalizedToViewCoords(
            1f, 1f, viewW, viewH, streamW, streamH, botRightTf, allowOverscroll = false,
        )
        assertEquals(viewW, sx1, 0.01f)
        assertEquals(viewH, sy1, 0.01f)
    }

    @Test
    fun centeredPanZoomPinsInteriorCursorAndMovesOffCenterAtEdges() {
        val viewW = 1600f
        val viewH = 900f
        val streamW = 1600
        val streamH = 900

        // Interior cursor at 2.0x stays pinned at exact screen center with no void.
        val cxMid = 0.35f
        val cyMid = 0.60f
        val midTf = ViewportGeometry.centerOnCursor(2.0f, viewW, viewH, streamW, streamH, cxMid, cyMid)
        val midRect = ViewportGeometry.computeVideoRect(viewW, viewH, streamW, streamH, midTf, allowOverscroll = false)
        assertTrue(midRect.left <= 0.01f)
        assertTrue(midRect.left + midRect.width >= viewW - 0.01f)
        assertTrue(midRect.top <= 0.01f)
        assertTrue(midRect.top + midRect.height >= viewH - 0.01f)
        val (midSx, midSy) = ViewportGeometry.normalizedToViewCoords(
            cxMid, cyMid, viewW, viewH, streamW, streamH, midTf, allowOverscroll = false,
        )
        assertEquals(viewW * 0.5f, midSx, 0.01f)
        assertEquals(viewH * 0.5f, midSy, 0.01f)

        // Near top-left edge: video rect clamps flush to (0, 0), cursor slides off-center to reach (0.05, 0.05).
        val nearTf = ViewportGeometry.centerOnCursor(2.0f, viewW, viewH, streamW, streamH, 0.05f, 0.05f)
        val nearRect = ViewportGeometry.computeVideoRect(viewW, viewH, streamW, streamH, nearTf, allowOverscroll = false)
        assertEquals(0f, nearRect.left, 0.01f)
        assertEquals(0f, nearRect.top, 0.01f)
        val (nearSx, nearSy) = ViewportGeometry.normalizedToViewCoords(
            0.05f, 0.05f, viewW, viewH, streamW, streamH, nearTf, allowOverscroll = false,
        )
        assertEquals(160f, nearSx, 0.05f)
        assertEquals(90f, nearSy, 0.05f)

        // At top-left corner (0, 0): rect flush at (0, 0), cursor at (0, 0).
        val corner0Tf = ViewportGeometry.centerOnCursor(2.0f, viewW, viewH, streamW, streamH, 0f, 0f)
        val corner0Rect = ViewportGeometry.computeVideoRect(viewW, viewH, streamW, streamH, corner0Tf, allowOverscroll = false)
        assertEquals(0f, corner0Rect.left, 0.01f)
        assertEquals(0f, corner0Rect.top, 0.01f)
        val (c0x, c0y) = ViewportGeometry.normalizedToViewCoords(
            0f, 0f, viewW, viewH, streamW, streamH, corner0Tf, allowOverscroll = false,
        )
        assertEquals(0f, c0x, 0.01f)
        assertEquals(0f, c0y, 0.01f)

        // At bottom-right corner (1, 1): rect flush at (viewW, viewH), cursor at (viewW, viewH).
        val corner1Tf = ViewportGeometry.centerOnCursor(2.0f, viewW, viewH, streamW, streamH, 1f, 1f)
        val corner1Rect = ViewportGeometry.computeVideoRect(viewW, viewH, streamW, streamH, corner1Tf, allowOverscroll = false)
        assertEquals(viewW, corner1Rect.left + corner1Rect.width, 0.01f)
        assertEquals(viewH, corner1Rect.top + corner1Rect.height, 0.01f)
        val (c1x, c1y) = ViewportGeometry.normalizedToViewCoords(
            1f, 1f, viewW, viewH, streamW, streamH, corner1Tf, allowOverscroll = false,
        )
        assertEquals(viewW, c1x, 0.01f)
        assertEquals(viewH, c1y, 0.01f)
    }

    @Test
    fun centeredPanWithExplicitOverscrollKeepsLegacyBehaviorWhenRequested() {
        val viewW = 1280f
        val viewH = 800f
        val streamW = 1920
        val streamH = 1080
        val cx = 0.23f
        val cy = 0.81f

        val zoomed = ViewportGeometry.centerOnCursor(
            2.4f, viewW, viewH, streamW, streamH, cx, cy, allowOverscroll = true,
        )
        val (sx, sy) = ViewportGeometry.normalizedToViewCoords(
            cx, cy, viewW, viewH, streamW, streamH, zoomed, allowOverscroll = true,
        )
        assertEquals(viewW * 0.5f, sx, 0.01f)
        assertEquals(viewH * 0.5f, sy, 0.01f)
    }

    @Test
    fun disablingOverscrollClampsBackToStandardBounds() {
        val overscrolled = ViewportTransform(zoom = 1f, panX = 500f, panY = -300f)
        val clamped = ViewportGeometry.clamp(overscrolled, 1600f, 900f, 1600, 900, allowOverscroll = false)
        assertEquals(1f, clamped.zoom, 0.001f)
        assertEquals(0f, clamped.panX, 0.001f)
        assertEquals(0f, clamped.panY, 0.001f)
    }

    @Test
    fun isPortraitHandheldModeRequiresPortraitAndVisibleGamepad() {
        assertTrue(isPortraitHandheldMode(1080, 2400, true))
        assertFalse(isPortraitHandheldMode(1080, 2400, false))
        assertFalse(isPortraitHandheldMode(2400, 1080, true))
        assertFalse(isPortraitHandheldMode(1080, 1080, true))
        assertFalse(isPortraitHandheldMode(0, 2400, true))
    }

    @Test
    fun portraitHandheldModeLocks16x9And4x3AndPortraitStreamsToTopHalf() {
        val viewW = 1080f
        val viewH = 2400f
        val deckTop = viewH * PORTRAIT_HANDHELD_TOP_FRACTION

        // 16:9 widescreen -> full width, locked flush to top (y = 0)
        val r16x9 = ViewportGeometry.computeVideoRect(
            viewW = viewW,
            viewH = viewH,
            streamW = 1920,
            streamH = 1080,
            transform = ViewportTransform(),
            allowOverscroll = true,
            topLockFraction = PORTRAIT_HANDHELD_TOP_FRACTION,
        )
        assertEquals(0f, r16x9.left, 0.01f)
        assertEquals(0f, r16x9.top, 0.01f)
        assertEquals(1080f, r16x9.width, 0.01f)
        assertEquals(607.5f, r16x9.height, 0.01f)
        assertTrue(r16x9.top + r16x9.height <= deckTop + 0.01f)

        // 4:3 stream -> full width, locked flush to top (y = 0)
        val r4x3 = ViewportGeometry.computeVideoRect(
            viewW = viewW,
            viewH = viewH,
            streamW = 1200,
            streamH = 900,
            transform = ViewportTransform(),
            topLockFraction = PORTRAIT_HANDHELD_TOP_FRACTION,
        )
        assertEquals(0f, r4x3.left, 0.01f)
        assertEquals(0f, r4x3.top, 0.01f)
        assertEquals(1080f, r4x3.width, 0.01f)
        assertEquals(810f, r4x3.height, 0.01f)
        assertTrue(r4x3.top + r4x3.height <= deckTop + 0.01f)

        // Tall portrait stream -> constrained inside top half so bottom never goes behind gamepad
        val rPort = ViewportGeometry.computeVideoRect(
            viewW = viewW,
            viewH = viewH,
            streamW = 1080,
            streamH = 2400,
            transform = ViewportTransform(),
            topLockFraction = PORTRAIT_HANDHELD_TOP_FRACTION,
        )
        assertEquals(0f, rPort.top, 0.01f)
        assertEquals(deckTop, rPort.height, 0.01f)
        assertEquals(540f, rPort.width, 0.01f)
        assertEquals(270f, rPort.left, 0.01f)
    }

    @Test
    fun portraitHandheldPinchZoomAndTouchMappingStayLockedToTopHalf() {
        val viewW = 1080f
        val viewH = 2400f
        val fitH = viewH * PORTRAIT_HANDHELD_TOP_FRACTION

        // Zoom 2.5x on 16:9: base = 1080x607.5 -> scaled = 2700x1518.75 (> fitH 1200)
        val zoomed = ViewportGeometry.applyPinchAndPan(
            current = ViewportTransform(),
            viewW = viewW,
            viewH = viewH,
            streamW = 1920,
            streamH = 1080,
            oldFocalX = 540f,
            oldFocalY = 100f,
            newFocalX = 540f,
            newFocalY = 600f,
            scaleFactor = 2.0f,
            allowOverscroll = true,
            topLockFraction = PORTRAIT_HANDHELD_TOP_FRACTION,
        )
        val r = ViewportGeometry.computeVideoRect(
            viewW = viewW,
            viewH = viewH,
            streamW = 1920,
            streamH = 1080,
            transform = zoomed,
            topLockFraction = PORTRAIT_HANDHELD_TOP_FRACTION,
        )
        // Trying to pull down past y=0 must clamp flush to top = 0f.
        assertEquals(0f, r.top, 0.01f)

        val panned = ViewportGeometry.panBy(
            current = ViewportTransform(zoom = 2.5f, panX = 0f, panY = 0f),
            viewW = viewW,
            viewH = viewH,
            streamW = 1920,
            streamH = 1080,
            dx = 0f,
            dy = -5000f,
            topLockFraction = PORTRAIT_HANDHELD_TOP_FRACTION,
        )
        val rp = ViewportGeometry.computeVideoRect(
            viewW = viewW,
            viewH = viewH,
            streamW = 1920,
            streamH = 1080,
            transform = panned,
            topLockFraction = PORTRAIT_HANDHELD_TOP_FRACTION,
        )
        assertEquals(fitH, rp.top + rp.height, 0.05f)

        // Coordinate round-trip for top-locked cursor/touch mapping.
        val (sx, sy) = ViewportGeometry.normalizedToViewCoords(
            nx = 0.25f,
            ny = 0.75f,
            viewW = viewW,
            viewH = viewH,
            streamW = 1920,
            streamH = 1080,
            transform = panned,
            topLockFraction = PORTRAIT_HANDHELD_TOP_FRACTION,
        )
        val (nx, ny) = ViewportGeometry.viewCoordsToNormalized(
            px = sx,
            py = sy,
            viewW = viewW,
            viewH = viewH,
            streamW = 1920,
            streamH = 1080,
            transform = panned,
            topLockFraction = PORTRAIT_HANDHELD_TOP_FRACTION,
        )
        assertEquals(0.25f, nx, 0.005f)
        assertEquals(0.75f, ny, 0.005f)
    }

    @Test
    fun portraitPhoneTopLockHoldsVideoFlushToTopAboveKeyboard() {
        // 1080x2400 @ 2.75x density -> 392dp wide (phone)
        assertTrue(isPortraitPhoneLayout(1080, 2400, 2.75f))
        assertFalse(isPortraitPhoneLayout(2400, 1080, 2.75f))
        // 1600x2560 @ 2.0x density -> 800dp wide (tablet)
        assertFalse(isPortraitPhoneLayout(1600, 2560, 2.0f))

        // Phone keyboard closed -> top-locked with full viewport height (1.0f)
        val closed = computePortraitTopLockFraction(
            viewportW = 1080,
            viewportH = 2400,
            density = 2.75f,
            virtualGamepadVisible = false,
            imeInsetPx = 0,
            keysBarHeightPx = 0,
        )
        assertEquals(1.0f, closed!!, 0.001f)
        val rClosed = ViewportGeometry.computeVideoRect(
            viewW = 1080f,
            viewH = 2400f,
            streamW = 1920,
            streamH = 1080,
            transform = ViewportTransform(),
            topLockFraction = closed,
        )
        assertEquals(0f, rClosed.top, 0.01f)
        assertEquals(1080f, rClosed.width, 0.01f)
        assertEquals(607.5f, rClosed.height, 0.01f)

        // Phone keyboard open (900px + 165px keys bar) -> fits cleanly in top 1335px
        val open = computePortraitTopLockFraction(
            viewportW = 1080,
            viewportH = 2400,
            density = 2.75f,
            virtualGamepadVisible = false,
            imeInsetPx = 900,
            keysBarHeightPx = 165,
        )
        assertEquals(1335f / 2400f, open!!, 0.001f)
        val rOpen = ViewportGeometry.computeVideoRect(
            viewW = 1080f,
            viewH = 2400f,
            streamW = 1920,
            streamH = 1080,
            transform = ViewportTransform(),
            topLockFraction = open,
        )
        assertEquals(0f, rOpen.top, 0.01f)
        assertTrue(rOpen.top + rOpen.height <= 1335.1f)

        // Virtual gamepad overrides to 0.50f
        assertEquals(
            PORTRAIT_HANDHELD_TOP_FRACTION,
            computePortraitTopLockFraction(1080, 2400, 2.75f, true, 0, 0)!!,
            0.001f,
        )
        // Landscape phone or portrait tablet without gamepad -> null
        assertEquals(null, computePortraitTopLockFraction(2400, 1080, 2.75f, false, 0, 0))
        assertEquals(null, computePortraitTopLockFraction(1600, 2560, 2.0f, false, 0, 0))

        // Zoomed centered-pan works cleanly inside top-locked region above keyboard
        val z = ViewportGeometry.centerOnCursor(
            zoom = 2.0f,
            viewW = 1080f,
            viewH = 2400f,
            streamW = 1920,
            streamH = 1080,
            cursorX = 0.5f,
            cursorY = 0.8f,
            allowOverscroll = false,
            topLockFraction = open,
        )
        val rz = ViewportGeometry.computeVideoRect(
            viewW = 1080f,
            viewH = 2400f,
            streamW = 1920,
            streamH = 1080,
            transform = z,
            topLockFraction = open,
        )
        assertTrue("top must not show void above video", rz.top <= 0.01f)
        assertTrue("bottom edge of zoomed video must stay at or below fitH", rz.top + rz.height >= 1334.9f || rz.height <= 1335.1f)
    }
}
