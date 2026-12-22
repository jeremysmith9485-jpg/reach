package dev.reach.android

sealed class StylusAction {
    data class MoveAbs(val nx: Float, val ny: Float) : StylusAction()
    data class MouseButton(val button: UInt, val down: Boolean) : StylusAction()
    data object CancelFingerGesture : StylusAction()
    data object HapticFeedback : StylusAction()
}

/**
 * Pure-Kotlin state machine for tablet Stylus / S-Pen hover preview, barrel-button / eraser
 * right-click, and automatic palm rejection. Uses primitive constants matching `MotionEvent` so
 * it runs cleanly inside plain JVM unit tests.
 */
class StylusInputController {
    companion object {
        const val TOOL_FINGER = 1
        const val TOOL_STYLUS = 2
        const val TOOL_MOUSE = 3
        const val TOOL_ERASER = 4

        const val BTN_SECONDARY = 2
        const val BTN_STYLUS_PRIMARY = 32
        const val BTN_STYLUS_SECONDARY = 64

        const val PALM_REJECTION_GRACE_MS = 450L

        fun isStylusToolType(toolType: Int): Boolean =
            toolType == TOOL_STYLUS || toolType == TOOL_ERASER
    }

    var isHovering: Boolean = false
        private set
    var isTipDown: Boolean = false
        private set
    var lastCursorX: Float = 0.5f
        private set
    var lastCursorY: Float = 0.5f
        private set

    private var activeButton: UInt? = null
    private var lastStylusActivityMs: Long = -10_000L
    private var hoverBarrelDownMs: Long? = null
    private var hoverBarrelConsumedByTip: Boolean = false
    private var prevHoverBarrelPressed: Boolean = false

    fun shouldRejectFingerTouch(palmRejectionEnabled: Boolean, nowMs: Long): Boolean {
        if (!palmRejectionEnabled) return false
        if (isHovering || isTipDown) return true
        return (nowMs - lastStylusActivityMs) in 0L..PALM_REJECTION_GRACE_MS
    }

    private fun isRightClickMod(toolType: Int, buttonState: Int): Boolean =
        toolType == TOOL_ERASER ||
            (buttonState and BTN_STYLUS_PRIMARY) != 0 ||
            (buttonState and BTN_SECONDARY) != 0

    private fun resolveButton(toolType: Int, buttonState: Int): UInt = when {
        isRightClickMod(toolType, buttonState) -> 1u
        (buttonState and BTN_STYLUS_SECONDARY) != 0 -> 2u
        else -> 0u
    }

    fun onHoverEnter(nx: Float, ny: Float, nowMs: Long): List<StylusAction> {
        isHovering = true
        lastStylusActivityMs = nowMs
        lastCursorX = nx.coerceIn(0f, 1f)
        lastCursorY = ny.coerceIn(0f, 1f)
        return listOf(
            StylusAction.CancelFingerGesture,
            StylusAction.MoveAbs(lastCursorX, lastCursorY),
        )
    }

    fun onHoverMove(
        nx: Float,
        ny: Float,
        buttonState: Int,
        nowMs: Long,
    ): List<StylusAction> {
        val actions = mutableListOf<StylusAction>()
        if (!isHovering) {
            actions.add(StylusAction.CancelFingerGesture)
        }
        isHovering = true
        lastStylusActivityMs = nowMs
        lastCursorX = nx.coerceIn(0f, 1f)
        lastCursorY = ny.coerceIn(0f, 1f)
        actions.add(StylusAction.MoveAbs(lastCursorX, lastCursorY))

        val barrelNow = (buttonState and BTN_STYLUS_PRIMARY) != 0
        if (barrelNow && !prevHoverBarrelPressed) {
            hoverBarrelDownMs = nowMs
            hoverBarrelConsumedByTip = false
        } else if (!barrelNow && prevHoverBarrelPressed) {
            val downAt = hoverBarrelDownMs
            hoverBarrelDownMs = null
            if (!hoverBarrelConsumedByTip && downAt != null && (nowMs - downAt) in 0L..450L) {
                actions.add(StylusAction.MouseButton(1u, true))
                actions.add(StylusAction.MouseButton(1u, false))
                actions.add(StylusAction.HapticFeedback)
            }
            hoverBarrelConsumedByTip = false
        }
        prevHoverBarrelPressed = barrelNow
        return actions
    }

    fun onHoverExit(nowMs: Long): List<StylusAction> {
        isHovering = false
        prevHoverBarrelPressed = false
        hoverBarrelDownMs = null
        hoverBarrelConsumedByTip = false
        lastStylusActivityMs = nowMs
        return emptyList()
    }

    fun onTouchDown(
        nx: Float,
        ny: Float,
        toolType: Int,
        buttonState: Int,
        nowMs: Long,
    ): List<StylusAction> {
        isHovering = false
        isTipDown = true
        lastStylusActivityMs = nowMs
        lastCursorX = nx.coerceIn(0f, 1f)
        lastCursorY = ny.coerceIn(0f, 1f)

        val btn = resolveButton(toolType, buttonState)
        if (btn == 1u && (hoverBarrelDownMs != null || prevHoverBarrelPressed)) {
            hoverBarrelConsumedByTip = true
            hoverBarrelDownMs = null
        }
        activeButton = btn

        val actions = mutableListOf<StylusAction>(
            StylusAction.CancelFingerGesture,
            StylusAction.MoveAbs(lastCursorX, lastCursorY),
            StylusAction.MouseButton(btn, true),
        )
        if (btn == 1u) {
            actions.add(StylusAction.HapticFeedback)
        }
        return actions
    }

    fun onTouchMove(
        nx: Float,
        ny: Float,
        nowMs: Long,
    ): List<StylusAction> {
        lastStylusActivityMs = nowMs
        lastCursorX = nx.coerceIn(0f, 1f)
        lastCursorY = ny.coerceIn(0f, 1f)
        return listOf(StylusAction.MoveAbs(lastCursorX, lastCursorY))
    }

    fun onTouchUp(nowMs: Long): List<StylusAction> {
        isTipDown = false
        lastStylusActivityMs = nowMs
        val btn = activeButton
        activeButton = null
        return if (btn != null) {
            listOf(StylusAction.MouseButton(btn, false))
        } else {
            emptyList()
        }
    }

    fun onTouchCancel(nowMs: Long): List<StylusAction> {
        isTipDown = false
        isHovering = false
        prevHoverBarrelPressed = false
        hoverBarrelDownMs = null
        hoverBarrelConsumedByTip = false
        lastStylusActivityMs = nowMs
        val btn = activeButton
        activeButton = null
        return if (btn != null) {
            listOf(StylusAction.MouseButton(btn, false))
        } else {
            emptyList()
        }
    }
}
