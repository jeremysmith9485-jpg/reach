package dev.reach.android

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class TwoFingerGestureMathTest {

    private val density = 3.0f

    @Test
    fun quickCleanTapRightClicksAndRestoresPreLandingCursor() {
        val tracker = TwoFingerGestureTracker()
        tracker.start(
            nowMs = 1000L,
            spanPx = 50f * density,
            focalX = 300f,
            focalY = 400f,
            density = density,
            preLandingElapsedMs = 45L,
            preLandingTravelPx = 8f * density,
        )
        val move = tracker.onMove(
            spanPx = 54f * density,
            focalX = 300f + 6f * density,
            focalY = 400f,
            density = density,
            allowPinch = true,
            panWhenZoomed = false,
            isZoomed = false,
        )
        assertEquals(TwoFingerMode.UNDECIDED, move.mode)

        val outcome = tracker.onPointerUp(1090L, density)
        assertTrue(outcome.shouldRightClick)
        assertTrue(outcome.restorePreLandingCursor)
        assertFalse(outcome.wasPinchZoom)
    }

    @Test
    fun slowerSloppyTapStillRightClicksWithoutPinchOrScrollStealingIt() {
        val tracker = TwoFingerGestureTracker()
        tracker.start(
            nowMs = 2000L,
            spanPx = 55f * density,
            focalX = 300f,
            focalY = 400f,
            density = density,
            preLandingElapsedMs = 60L,
            preLandingTravelPx = 10f * density,
        )
        // 18dp focal roll and 19dp span shift used to trigger early scroll/pinch and fail old 240ms check.
        val move = tracker.onMove(
            spanPx = 74f * density,
            focalX = 300f + 18f * density,
            focalY = 400f,
            density = density,
            allowPinch = true,
            panWhenZoomed = false,
            isZoomed = false,
        )
        assertEquals(TwoFingerMode.UNDECIDED, move.mode)

        val outcome = tracker.onPointerUp(2340L, density)
        assertTrue(outcome.shouldRightClick)
        assertTrue(outcome.restorePreLandingCursor)
        assertFalse(outcome.wasPinchZoom)
    }

    @Test
    fun fingerPeelSpikeWithoutEmittedScrollTickStillRightClicks() {
        val tracker = TwoFingerGestureTracker()
        tracker.start(
            nowMs = 3000L,
            spanPx = 50f * density,
            focalX = 200f,
            focalY = 200f,
            density = density,
            preLandingElapsedMs = 30L,
            preLandingTravelPx = 4f * density,
        )
        val move = tracker.onMove(
            spanPx = 52f * density,
            focalX = 200f + 25f * density,
            focalY = 200f,
            density = density,
            allowPinch = true,
            panWhenZoomed = false,
            isZoomed = false,
        )
        assertEquals(TwoFingerMode.SCROLL, move.mode)

        // Slight additional peel before lift without any scroll detent emitted.
        tracker.onMove(
            spanPx = 54f * density,
            focalX = 200f + 32f * density,
            focalY = 200f,
            density = density,
            allowPinch = true,
            panWhenZoomed = false,
            isZoomed = false,
        )
        val outcome = tracker.onPointerUp(3180L, density)
        assertTrue(outcome.shouldRightClick)
        assertFalse(outcome.wasPinchZoom)
    }

    @Test
    fun holdFingerAfterMovingCursorThenTapSecondFingerDoesNotRestoreCursor() {
        val tracker = TwoFingerGestureTracker()
        tracker.start(
            nowMs = 4000L,
            spanPx = 60f * density,
            focalX = 400f,
            focalY = 500f,
            density = density,
            preLandingElapsedMs = 600L,
            preLandingTravelPx = 120f * density,
        )
        val outcome = tracker.onPointerUp(4130L, density)
        assertTrue(outcome.shouldRightClick)
        assertFalse(outcome.restorePreLandingCursor)
    }

    @Test
    fun deliberateScrollDoesNotRightClick() {
        val tracker = TwoFingerGestureTracker()
        tracker.start(
            nowMs = 5000L,
            spanPx = 50f * density,
            focalX = 300f,
            focalY = 400f,
            density = density,
            preLandingElapsedMs = 20L,
            preLandingTravelPx = 0f,
        )
        val move = tracker.onMove(
            spanPx = 50f * density,
            focalX = 300f,
            focalY = 400f + 55f * density,
            density = density,
            allowPinch = true,
            panWhenZoomed = false,
            isZoomed = false,
        )
        assertEquals(TwoFingerMode.SCROLL, move.mode)
        tracker.markScrollOrPanEmitted()

        val outcome = tracker.onPointerUp(5250L, density)
        assertFalse(outcome.shouldRightClick)
    }

    @Test
    fun deliberatePinchZoomDoesNotRightClick() {
        val tracker = TwoFingerGestureTracker()
        tracker.start(
            nowMs = 6000L,
            spanPx = 100f * density,
            focalX = 300f,
            focalY = 400f,
            density = density,
            preLandingElapsedMs = 20L,
            preLandingTravelPx = 0f,
        )
        val enter = tracker.onMove(
            spanPx = 130f * density,
            focalX = 300f,
            focalY = 400f,
            density = density,
            allowPinch = true,
            panWhenZoomed = false,
            isZoomed = false,
        )
        assertEquals(TwoFingerMode.PINCH_ZOOM, enter.mode)

        val grow = tracker.onMove(
            spanPx = 175f * density,
            focalX = 300f,
            focalY = 400f,
            density = density,
            allowPinch = true,
            panWhenZoomed = false,
            isZoomed = false,
        )
        assertTrue(grow.scaleFactor > 1.2f)

        val outcome = tracker.onPointerUp(6280L, density)
        assertFalse(outcome.shouldRightClick)
        assertTrue(outcome.wasPinchZoom)
    }

    @Test
    fun holdPastTimeoutDoesNotRightClick() {
        val tracker = TwoFingerGestureTracker()
        tracker.start(
            nowMs = 7000L,
            spanPx = 50f * density,
            focalX = 300f,
            focalY = 400f,
            density = density,
            preLandingElapsedMs = 20L,
            preLandingTravelPx = 0f,
        )
        val outcome = tracker.onPointerUp(7480L, density)
        assertFalse(outcome.shouldRightClick)
    }

    @Test
    fun secondPointerLiftNeverDoubleFiresRightClick() {
        val tracker = TwoFingerGestureTracker()
        tracker.start(
            nowMs = 8000L,
            spanPx = 50f * density,
            focalX = 300f,
            focalY = 400f,
            density = density,
            preLandingElapsedMs = 20L,
            preLandingTravelPx = 0f,
        )
        assertTrue(tracker.onPointerUp(8100L, density).shouldRightClick)
        assertFalse(tracker.onPointerUp(8120L, density).shouldRightClick)
    }

    @Test
    fun directTapTargetChoosesMidpointForSimultaneousTapAndFirstFingerForHoldAndTap() {
        val close = TwoFingerGestureTracker()
        close.start(
            nowMs = 9000L,
            spanPx = 50f * density,
            focalX = 250f,
            focalY = 350f,
            density = density,
            preLandingElapsedMs = 40L,
            preLandingTravelPx = 2f * density,
        )
        assertEquals(250f to 350f, close.chooseDirectTapTarget(180f, 350f, density))

        val wide = TwoFingerGestureTracker()
        wide.start(
            nowMs = 9500L,
            spanPx = 140f * density,
            focalX = 400f,
            focalY = 350f,
            density = density,
            preLandingElapsedMs = 40L,
            preLandingTravelPx = 2f * density,
        )
        assertEquals(180f to 350f, wide.chooseDirectTapTarget(180f, 350f, density))

        val staggered = TwoFingerGestureTracker()
        staggered.start(
            nowMs = 10000L,
            spanPx = 50f * density,
            focalX = 250f,
            focalY = 350f,
            density = density,
            preLandingElapsedMs = 250L,
            preLandingTravelPx = 2f * density,
        )
        assertEquals(180f to 350f, staggered.chooseDirectTapTarget(180f, 350f, density))
    }
}
