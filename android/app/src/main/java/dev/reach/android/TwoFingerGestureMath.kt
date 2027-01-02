package dev.reach.android

import kotlin.math.abs
import kotlin.math.hypot

enum class TwoFingerMode {
    UNDECIDED,
    PINCH_ZOOM,
    SCROLL,
    ZOOM_PAN,
}

data class TwoFingerMoveResult(
    val mode: TwoFingerMode,
    val scaleFactor: Float,
    val oldFocalX: Float,
    val oldFocalY: Float,
    val newFocalX: Float,
    val newFocalY: Float,
    val dxPx: Float,
    val dyPx: Float,
)

data class TwoFingerTapOutcome(
    val shouldRightClick: Boolean,
    val restorePreLandingCursor: Boolean,
    val wasPinchZoom: Boolean,
)

/**
 * Pure-Kotlin state machine classifying two-finger touch gestures into right-click tap,
 * scroll/pan, or pinch-zoom with generous finger-roll tolerances so natural two-finger taps
 * are not accidentally swallowed by early scroll/pinch engagement.
 */
class TwoFingerGestureTracker {
    var mode: TwoFingerMode = TwoFingerMode.UNDECIDED
        private set
    var startMs: Long = 0L
        private set
    var startSpanPx: Float = 0f
        private set
    var startFocalX: Float = 0f
        private set
    var startFocalY: Float = 0f
        private set
    var maxFocalTravelPx: Float = 0f
        private set
    var maxSpanDeltaPx: Float = 0f
        private set

    private var prevSpanPx: Float = 0f
    private var prevFocalX: Float = 0f
    private var prevFocalY: Float = 0f
    private var rightClickFired: Boolean = false
    private var emittedScrollOrPan: Boolean = false
    private var cumulativePinchScale: Float = 1f
    private var canRestorePreLandingCursor: Boolean = false
    private var preLandingElapsedMsSaved: Long = 0L

    fun reset() {
        mode = TwoFingerMode.UNDECIDED
        startMs = 0L
        startSpanPx = 0f
        prevSpanPx = 0f
        startFocalX = 0f
        startFocalY = 0f
        prevFocalX = 0f
        prevFocalY = 0f
        maxFocalTravelPx = 0f
        maxSpanDeltaPx = 0f
        rightClickFired = false
        emittedScrollOrPan = false
        cumulativePinchScale = 1f
        canRestorePreLandingCursor = false
        preLandingElapsedMsSaved = 0L
    }

    fun start(
        nowMs: Long,
        spanPx: Float,
        focalX: Float,
        focalY: Float,
        density: Float,
        preLandingElapsedMs: Long,
        preLandingTravelPx: Float,
    ) {
        val safeDensity = density.coerceAtLeast(1f)
        startMs = nowMs
        mode = TwoFingerMode.UNDECIDED
        startSpanPx = spanPx
        prevSpanPx = spanPx
        startFocalX = focalX
        startFocalY = focalY
        prevFocalX = focalX
        prevFocalY = focalY
        maxFocalTravelPx = 0f
        maxSpanDeltaPx = 0f
        rightClickFired = false
        emittedScrollOrPan = false
        cumulativePinchScale = 1f
        preLandingElapsedMsSaved = preLandingElapsedMs
        canRestorePreLandingCursor =
            preLandingElapsedMs in 0..PRE_LANDING_RESTORE_MAX_MS &&
            (preLandingTravelPx / safeDensity) <= PRE_LANDING_RESTORE_MAX_TRAVEL_DP
    }

    fun onMove(
        spanPx: Float,
        focalX: Float,
        focalY: Float,
        density: Float,
        allowPinch: Boolean,
        panWhenZoomed: Boolean,
        isZoomed: Boolean,
    ): TwoFingerMoveResult {
        val safeDensity = density.coerceAtLeast(1f)
        val spanDeltaPx = abs(spanPx - startSpanPx)
        val focalTravelPx = hypot(focalX - startFocalX, focalY - startFocalY)
        val spanRatio = if (startSpanPx > 1f) spanPx / startSpanPx else 1f
        val spanDeltaDp = spanDeltaPx / safeDensity
        val focalTravelDp = focalTravelPx / safeDensity
        if (focalTravelPx > maxFocalTravelPx) maxFocalTravelPx = focalTravelPx
        if (spanDeltaPx > maxSpanDeltaPx) maxSpanDeltaPx = spanDeltaPx

        if (mode == TwoFingerMode.UNDECIDED) {
            val isPinch = allowPinch &&
                spanDeltaDp >= PINCH_MIN_SPAN_DELTA_DP &&
                (spanDeltaDp >= focalTravelDp * 0.55f || abs(spanRatio - 1f) >= 0.20f)
            if (isPinch) {
                mode = TwoFingerMode.PINCH_ZOOM
                prevSpanPx = spanPx
                prevFocalX = focalX
                prevFocalY = focalY
            } else if (focalTravelDp >= SCROLL_MIN_FOCAL_TRAVEL_DP) {
                mode = if (panWhenZoomed && isZoomed) TwoFingerMode.ZOOM_PAN else TwoFingerMode.SCROLL
                prevFocalX = focalX
                prevFocalY = focalY
            }
        } else if (
            (mode == TwoFingerMode.SCROLL || mode == TwoFingerMode.ZOOM_PAN) &&
            allowPinch &&
            spanDeltaDp >= PINCH_UPGRADE_SPAN_DELTA_DP &&
            abs(spanRatio - 1f) >= 0.18f
        ) {
            mode = TwoFingerMode.PINCH_ZOOM
            prevSpanPx = spanPx
            prevFocalX = focalX
            prevFocalY = focalY
        }

        val oldFx = prevFocalX
        val oldFy = prevFocalY
        val dx = focalX - prevFocalX
        val dy = focalY - prevFocalY

        return when (mode) {
            TwoFingerMode.PINCH_ZOOM -> {
                val scaleFactor = (spanPx / prevSpanPx.coerceAtLeast(1f)).coerceIn(0.75f, 1.35f)
                cumulativePinchScale *= scaleFactor
                prevSpanPx = spanPx
                prevFocalX = focalX
                prevFocalY = focalY
                TwoFingerMoveResult(mode, scaleFactor, oldFx, oldFy, focalX, focalY, dx, dy)
            }
            TwoFingerMode.SCROLL, TwoFingerMode.ZOOM_PAN -> {
                prevFocalX = focalX
                prevFocalY = focalY
                TwoFingerMoveResult(mode, 1f, oldFx, oldFy, focalX, focalY, dx, dy)
            }
            TwoFingerMode.UNDECIDED -> {
                TwoFingerMoveResult(mode, 1f, oldFx, oldFy, focalX, focalY, 0f, 0f)
            }
        }
    }

    fun markScrollOrPanEmitted() {
        emittedScrollOrPan = true
    }

    fun onPointerUp(nowMs: Long, density: Float): TwoFingerTapOutcome {
        val wasPinch = mode == TwoFingerMode.PINCH_ZOOM
        val safeDensity = density.coerceAtLeast(1f)
        val elapsedMs = nowMs - startMs
        val meaningfulPinch = abs(cumulativePinchScale - 1f) >= MEANINGFUL_PINCH_DELTA
        val qualifies = !rightClickFired &&
            startMs > 0L &&
            elapsedMs in 0..TAP_MAX_DURATION_MS &&
            !emittedScrollOrPan &&
            !meaningfulPinch &&
            (maxFocalTravelPx / safeDensity) <= TAP_MAX_FOCAL_TRAVEL_DP &&
            (maxSpanDeltaPx / safeDensity) <= TAP_MAX_SPAN_DELTA_DP
        if (qualifies) {
            rightClickFired = true
        }
        return TwoFingerTapOutcome(
            shouldRightClick = qualifies,
            restorePreLandingCursor = qualifies && canRestorePreLandingCursor,
            wasPinchZoom = wasPinch,
        )
    }

    fun chooseDirectTapTarget(downX: Float, downY: Float, density: Float): Pair<Float, Float> {
        val safeDensity = density.coerceAtLeast(1f)
        return if (
            preLandingElapsedMsSaved > DIRECT_HOLD_STAGGER_MS ||
            (startSpanPx / safeDensity) > DIRECT_HOLD_WIDE_SPAN_DP
        ) {
            downX to downY
        } else {
            startFocalX to startFocalY
        }
    }

    companion object {
        const val TAP_MAX_DURATION_MS = 420L
        const val PINCH_MIN_SPAN_DELTA_DP = 24f
        const val PINCH_UPGRADE_SPAN_DELTA_DP = 30f
        const val SCROLL_MIN_FOCAL_TRAVEL_DP = 24f
        const val TAP_MAX_FOCAL_TRAVEL_DP = 40f
        const val TAP_MAX_SPAN_DELTA_DP = 36f
        const val MEANINGFUL_PINCH_DELTA = 0.10f
        const val PRE_LANDING_RESTORE_MAX_MS = 150L
        const val PRE_LANDING_RESTORE_MAX_TRAVEL_DP = 24f
        const val DIRECT_HOLD_STAGGER_MS = 150L
        const val DIRECT_HOLD_WIDE_SPAN_DP = 96f
    }
}
