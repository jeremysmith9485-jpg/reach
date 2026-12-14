package dev.reach.android

import android.content.Context
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.text.InputType
import android.view.HapticFeedbackConstants
import android.view.InputDevice
import android.view.KeyEvent
import android.view.MotionEvent
import android.view.View
import android.view.ViewConfiguration
import android.view.WindowInsets
import android.view.inputmethod.BaseInputConnection
import android.view.inputmethod.EditorInfo
import android.view.inputmethod.InputConnection
import android.view.inputmethod.InputMethodManager
import kotlin.math.hypot
import kotlin.math.max
import kotlin.math.roundToInt
import uniffi.reach_android.sendAndroidKey
import uniffi.reach_android.sendAsciiKeyTap
import uniffi.reach_android.sendKeyHid
import uniffi.reach_android.sendMouseAbs
import uniffi.reach_android.sendMouseButton
import uniffi.reach_android.sendMouseRel
import uniffi.reach_android.sendMouseScroll
import uniffi.reach_android.sendReleaseAll
import uniffi.reach_android.sendTextInput

enum class TouchInputMode {
    TRACKPAD,
    DIRECT,
}

/**
 * Transparent input surface layered over [VideoDecoderSurface].
 *
 * Supports Chrome-Remote-Desktop trackpad mode, direct touch with long-press right-click,
 * Bluetooth/USB mouse with automatic pointer capture in host relative-mouse mode, and both
 * hardware keyboards and Android soft-keyboard InputConnection with sticky modifier support.
 */
class ReachInputOverlayView(context: Context) : View(context) {
    var touchMode: TouchInputMode = TouchInputMode.TRACKPAD
    var hostMouseMode: String = "absolute"
        set(value) {
            if (field != value) {
                field = value
                syncPointerCapture()
            }
        }
    var mousePolicy: String = "auto"
        set(value) {
            if (field != value) {
                field = value
                syncPointerCapture()
            }
        }
    var streamWidth: Int = 0
    var streamHeight: Int = 0
    var resizeFrozen: Boolean = false
    var hasLatchedModifiers: () -> Boolean = { false }
    var onConsumeLatchedModifiers: () -> Unit = {}
    var onPointerCaptureChangedCallback: (Boolean) -> Unit = {}
    var gamepadManager: AndroidGamepadManager? = null

    private val touchSlopPx = ViewConfiguration.get(context).scaledTouchSlop.toFloat().coerceAtLeast(12f)
    private val density = context.resources.displayMetrics.density.coerceAtLeast(1f)
    private val mainHandler = Handler(Looper.getMainLooper())

    // Trackpad virtual normalized cursor
    private var cursorX = 0.5f
    private var cursorY = 0.5f

    // Shared gesture tracking
    private var activePointerId = MotionEvent.INVALID_POINTER_ID
    private var gestureStartMs = 0L
    private var maxPointerCount = 0
    private var downX = 0f
    private var downY = 0f
    private var lastX = 0f
    private var lastY = 0f
    private var maxTravelPx = 0f

    // Trackpad tap / drag-lock / scroll state
    private var lastTapUpMs = 0L
    private var lastTapX = 0f
    private var lastTapY = 0f
    private var trackpadDragLocked = false
    private var twoFingerStartMs = 0L
    private var twoFingerFocalX = 0f
    private var twoFingerFocalY = 0f
    private var twoFingerMaxTravelPx = 0f
    private var scrollAccumX = 0f
    private var scrollAccumY = 0f

    // Direct touch state
    private var directDragging = false
    private var directRightClicked = false
    private var directLongPressScheduled = false
    private val directLongPressRunnable = Runnable {
        if (!directDragging && activePointerId != MotionEvent.INVALID_POINTER_ID && maxPointerCount == 1) {
            directRightClicked = true
            directLongPressScheduled = false
            performHapticFeedback(HapticFeedbackConstants.LONG_PRESS)
            sendMouseButton(1u, true)
            sendMouseButton(1u, false)
        }
    }

    // Physical mouse + pointer capture state
    private var mouseDeviceSeen = false
    private var uncapturedButtonMask = 0
    private var capturedButtonMask = 0
    private var relAccumX = 0f
    private var relAccumY = 0f

    init {
        isFocusable = true
        isFocusableInTouchMode = true
        isClickable = true
    }

    override fun onCheckIsTextEditor(): Boolean = true

    override fun onCreateInputConnection(outAttrs: EditorInfo): InputConnection {
        outAttrs.inputType = InputType.TYPE_CLASS_TEXT or
            InputType.TYPE_TEXT_VARIATION_VISIBLE_PASSWORD or
            InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS
        outAttrs.imeOptions = EditorInfo.IME_FLAG_NO_EXTRACT_UI or EditorInfo.IME_FLAG_NO_FULLSCREEN
        return object : BaseInputConnection(this, false) {
            private var composingText: String = ""

            private fun applyTextDelta(nextText: String, allowModifierTap: Boolean) {
                var prefix = 0
                val minLen = minOf(composingText.length, nextText.length)
                while (prefix < minLen && composingText[prefix] == nextText[prefix]) {
                    prefix++
                }
                val deletions = composingText.length - prefix
                repeat(deletions) {
                    sendKeyHid(0x2Au, true)
                    sendKeyHid(0x2Au, false)
                }
                val suffix = nextText.substring(prefix)
                if (suffix.isNotEmpty()) {
                    if (allowModifierTap && composingText.isEmpty() && hasLatchedModifiers() && suffix.length == 1 && sendAsciiKeyTap(suffix)) {
                        onConsumeLatchedModifiers()
                    } else {
                        sendTextInput(suffix)
                        if (allowModifierTap && hasLatchedModifiers()) {
                            onConsumeLatchedModifiers()
                        }
                    }
                }
            }

            override fun commitText(text: CharSequence?, newCursorPosition: Int): Boolean {
                val str = text?.toString().orEmpty()
                applyTextDelta(str, allowModifierTap = true)
                composingText = ""
                return true
            }

            override fun setComposingText(text: CharSequence?, newCursorPosition: Int): Boolean {
                val str = text?.toString().orEmpty()
                applyTextDelta(str, allowModifierTap = false)
                composingText = str
                return true
            }

            override fun finishComposingText(): Boolean {
                composingText = ""
                return true
            }

            override fun deleteSurroundingText(beforeLength: Int, afterLength: Int): Boolean {
                composingText = ""
                val count = beforeLength.coerceAtLeast(1).coerceAtMost(16)
                repeat(count) {
                    sendKeyHid(0x2Au, true)
                    sendKeyHid(0x2Au, false)
                }
                return true
            }

            override fun sendKeyEvent(event: KeyEvent): Boolean {
                return handleKeyEvent(event) || super.sendKeyEvent(event)
            }
        }
    }

    fun showSoftKeyboard() {
        post {
            requestFocus()
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                windowInsetsController?.show(WindowInsets.Type.ime())
            }
            val imm = context.getSystemService(Context.INPUT_METHOD_SERVICE) as? InputMethodManager
            imm?.showSoftInput(this, InputMethodManager.SHOW_IMPLICIT)
        }
    }

    fun hideSoftKeyboard() {
        post {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                windowInsetsController?.hide(WindowInsets.Type.ime())
            }
            val imm = context.getSystemService(Context.INPUT_METHOD_SERVICE) as? InputMethodManager
            imm?.hideSoftInputFromWindow(windowToken, 0)
        }
    }

    fun syncPointerCapture() {
        val shouldCapture = hasWindowFocus() &&
            mousePolicy != "force_absolute" &&
            (mousePolicy == "force_relative" || (hostMouseMode == "relative" && mouseDeviceSeen))
        if (shouldCapture && !hasPointerCapture()) {
            requestPointerCapture()
        } else if (!shouldCapture && hasPointerCapture()) {
            releasePointerCapture()
        }
    }

    override fun onPointerCaptureChange(hasCapture: Boolean) {
        super.onPointerCaptureChange(hasCapture)
        relAccumX = 0f
        relAccumY = 0f
        capturedButtonMask = 0
        onPointerCaptureChangedCallback(hasCapture)
    }

    override fun onWindowFocusChanged(hasWindowFocus: Boolean) {
        super.onWindowFocusChanged(hasWindowFocus)
        if (!hasWindowFocus) {
            cancelDirectLongPress()
            if (trackpadDragLocked || directDragging) {
                trackpadDragLocked = false
                directDragging = false
            }
            sendReleaseAll()
            gamepadManager?.neutralizeAll()
            gamepadManager?.cancelAllRumble()
            if (hasPointerCapture()) {
                releasePointerCapture()
            }
        } else {
            syncPointerCapture()
        }
    }

    override fun onDetachedFromWindow() {
        cancelDirectLongPress()
        sendReleaseAll()
        gamepadManager?.neutralizeAll()
        gamepadManager?.cancelAllRumble()
        if (hasPointerCapture()) {
            releasePointerCapture()
        }
        super.onDetachedFromWindow()
    }

    override fun onKeyDown(keyCode: Int, event: KeyEvent): Boolean {
        if (gamepadManager?.handleKeyEvent(event) == true) {
            return true
        }
        return handleKeyEvent(event) || super.onKeyDown(keyCode, event)
    }

    override fun onKeyUp(keyCode: Int, event: KeyEvent): Boolean {
        if (gamepadManager?.handleKeyEvent(event) == true) {
            return true
        }
        return handleKeyEvent(event) || super.onKeyUp(keyCode, event)
    }

    private fun handleKeyEvent(event: KeyEvent): Boolean {
        val code = event.keyCode
        if (code == KeyEvent.KEYCODE_VOLUME_UP ||
            code == KeyEvent.KEYCODE_VOLUME_DOWN ||
            code == KeyEvent.KEYCODE_VOLUME_MUTE ||
            code == KeyEvent.KEYCODE_BACK
        ) {
            return false
        }
        val down = when (event.action) {
            KeyEvent.ACTION_DOWN -> true
            KeyEvent.ACTION_UP -> false
            else -> return false
        }
        if (down && event.repeatCount > 0) {
            // Let Windows hold-repeat handle repeating keys without flooding control frames.
            return true
        }
        val mapped = sendAndroidKey(code.toUInt(), down)
        if (!mapped && down && event.unicodeChar != 0) {
            val ch = event.unicodeChar.toChar().toString()
            if (hasLatchedModifiers() && sendAsciiKeyTap(ch)) {
                onConsumeLatchedModifiers()
            } else {
                sendTextInput(ch)
            }
            return true
        }
        if (mapped && !down && hasLatchedModifiers() && !KeyEvent.isModifierKey(code)) {
            onConsumeLatchedModifiers()
        }
        return mapped
    }

    override fun onGenericMotionEvent(event: MotionEvent): Boolean {
        if (gamepadManager?.handleMotionEvent(event) == true) {
            return true
        }
        if (!isPointerMouse(event)) {
            return super.onGenericMotionEvent(event)
        }
        mouseDeviceSeen = true
        syncPointerCapture()
        if (hasPointerCapture()) {
            return true
        }
        when (event.actionMasked) {
            MotionEvent.ACTION_HOVER_MOVE, MotionEvent.ACTION_HOVER_ENTER -> {
                val (nx, ny) = viewCoordsToNormalized(event.x, event.y)
                cursorX = nx
                cursorY = ny
                sendMouseAbs(nx, ny)
                return true
            }
            MotionEvent.ACTION_SCROLL -> {
                val vy = (event.getAxisValue(MotionEvent.AXIS_VSCROLL) * 120f).roundToInt()
                val hx = (event.getAxisValue(MotionEvent.AXIS_HSCROLL) * 120f).roundToInt()
                if (hx != 0 || vy != 0) {
                    sendMouseScroll(hx, vy)
                }
                return true
            }
        }
        return super.onGenericMotionEvent(event)
    }

    override fun onCapturedPointerEvent(event: MotionEvent): Boolean {
        when (event.actionMasked) {
            MotionEvent.ACTION_MOVE, MotionEvent.ACTION_HOVER_MOVE -> {
                relAccumX += event.x
                relAccumY += event.y
                val dx = relAccumX.toInt()
                val dy = relAccumY.toInt()
                if (dx != 0 || dy != 0) {
                    relAccumX -= dx
                    relAccumY -= dy
                    sendMouseRel(dx, dy)
                }
            }
            MotionEvent.ACTION_SCROLL -> {
                val vy = (event.getAxisValue(MotionEvent.AXIS_VSCROLL) * 120f).roundToInt()
                val hx = (event.getAxisValue(MotionEvent.AXIS_HSCROLL) * 120f).roundToInt()
                if (hx != 0 || vy != 0) {
                    sendMouseScroll(hx, vy)
                }
            }
        }
        capturedButtonMask = syncButtonMask(capturedButtonMask, event.buttonState)
        return true
    }

    override fun onTouchEvent(event: MotionEvent): Boolean {
        if (!hasFocus()) {
            requestFocus()
        }
        if (isPointerMouse(event)) {
            mouseDeviceSeen = true
            syncPointerCapture()
            if (hasPointerCapture()) {
                return true
            }
            val (nx, ny) = viewCoordsToNormalized(event.x, event.y)
            cursorX = nx
            cursorY = ny
            sendMouseAbs(nx, ny)
            uncapturedButtonMask = syncButtonMask(uncapturedButtonMask, event.buttonState)
            return true
        }

        return when (touchMode) {
            TouchInputMode.TRACKPAD -> handleTrackpadTouch(event)
            TouchInputMode.DIRECT -> handleDirectTouch(event)
        }
    }

    private fun handleTrackpadTouch(event: MotionEvent): Boolean {
        val now = SystemClock.uptimeMillis()
        when (event.actionMasked) {
            MotionEvent.ACTION_DOWN -> {
                activePointerId = event.getPointerId(0)
                gestureStartMs = now
                maxPointerCount = 1
                downX = event.x
                downY = event.y
                lastX = event.x
                lastY = event.y
                maxTravelPx = 0f
                scrollAccumX = 0f
                scrollAccumY = 0f

                // Double-tap-and-hold enters drag-lock until finger release.
                if (now - lastTapUpMs <= 280L &&
                    hypot(event.x - lastTapX, event.y - lastTapY) <= 56f * density
                ) {
                    trackpadDragLocked = true
                    sendMouseButton(0u, true)
                }
                return true
            }
            MotionEvent.ACTION_POINTER_DOWN -> {
                maxPointerCount = max(maxPointerCount, event.pointerCount)
                if (event.pointerCount == 2) {
                    twoFingerStartMs = now
                    val (fx, fy) = focalPoint(event)
                    twoFingerFocalX = fx
                    twoFingerFocalY = fy
                    twoFingerMaxTravelPx = 0f
                    scrollAccumX = 0f
                    scrollAccumY = 0f
                }
                return true
            }
            MotionEvent.ACTION_MOVE -> {
                if (event.pointerCount == 1 && maxPointerCount == 1) {
                    val idx = event.findPointerIndex(activePointerId)
                    if (idx >= 0) {
                        val x = event.getX(idx)
                        val y = event.getY(idx)
                        val dxPx = x - lastX
                        val dyPx = y - lastY
                        lastX = x
                        lastY = y
                        maxTravelPx = max(maxTravelPx, hypot(x - downX, y - downY))
                        emitTrackpadMotion(dxPx, dyPx)
                    }
                } else if (event.pointerCount >= 2) {
                    val (fx, fy) = focalPoint(event)
                    val dxPx = fx - twoFingerFocalX
                    val dyPx = fy - twoFingerFocalY
                    twoFingerFocalX = fx
                    twoFingerFocalY = fy
                    twoFingerMaxTravelPx += hypot(dxPx, dyPx)
                    emitTwoFingerScroll(dxPx, dyPx)
                }
                return true
            }
            MotionEvent.ACTION_POINTER_UP -> {
                if (event.pointerCount == 2 && maxPointerCount == 2) {
                    if (now - twoFingerStartMs <= 240L && twoFingerMaxTravelPx <= 28f * density) {
                        sendMouseButton(1u, true)
                        sendMouseButton(1u, false)
                        twoFingerStartMs = 0L // prevent double-firing on 2nd finger lift
                    }
                } else if (event.pointerCount == 3 && maxPointerCount == 3) {
                    if (now - gestureStartMs <= 260L && twoFingerMaxTravelPx <= 32f * density) {
                        sendMouseButton(2u, true)
                        sendMouseButton(2u, false)
                        gestureStartMs = 0L
                    }
                }
                // Rebase remaining pointer if lifting primary pointer.
                val upIndex = event.actionIndex
                if (event.getPointerId(upIndex) == activePointerId) {
                    val newIdx = if (upIndex == 0) 1 else 0
                    if (newIdx < event.pointerCount) {
                        activePointerId = event.getPointerId(newIdx)
                        lastX = event.getX(newIdx)
                        lastY = event.getY(newIdx)
                    }
                }
                return true
            }
            MotionEvent.ACTION_UP, MotionEvent.ACTION_CANCEL -> {
                val isCancel = event.actionMasked == MotionEvent.ACTION_CANCEL
                if (trackpadDragLocked) {
                    trackpadDragLocked = false
                    sendMouseButton(0u, false)
                } else if (!isCancel &&
                    maxPointerCount == 1 &&
                    now - gestureStartMs <= 220L &&
                    maxTravelPx <= touchSlopPx * 1.4f
                ) {
                    sendMouseButton(0u, true)
                    sendMouseButton(0u, false)
                    lastTapUpMs = now
                    lastTapX = event.x
                    lastTapY = event.y
                }
                activePointerId = MotionEvent.INVALID_POINTER_ID
                maxPointerCount = 0
                return true
            }
        }
        return true
    }

    private fun emitTrackpadMotion(dxPx: Float, dyPx: Float) {
        if (dxPx == 0f && dyPx == 0f) return
        val speedDp = hypot(dxPx, dyPx) / density
        val gain = 1.25f * (1f + (speedDp / 24f).coerceAtMost(1.35f))

        if (isRelativeTarget()) {
            val dxRel = (dxPx / density * gain * 1.4f).roundToInt()
            val dyRel = (dyPx / density * gain * 1.4f).roundToInt()
            if (dxRel != 0 || dyRel != 0) {
                sendMouseRel(dxRel, dyRel)
            }
            return
        }

        val (refW, refH) = trackpadRefSpan()
        cursorX = (cursorX + (dxPx / density * gain) / refW).coerceIn(0f, 1f)
        cursorY = (cursorY + (dyPx / density * gain) / refH).coerceIn(0f, 1f)
        sendMouseAbs(cursorX, cursorY)
    }

    private fun trackpadRefSpan(): Pair<Float, Float> {
        val minDim = max(width, height).coerceAtLeast(600).toFloat() / density
        val w = streamWidth.coerceAtLeast(1)
        val h = streamHeight.coerceAtLeast(1)
        val ratio = w.toFloat() / h.toFloat()
        return if (ratio >= 1f) {
            minDim to (minDim / ratio).coerceAtLeast(160f)
        } else {
            (minDim * ratio).coerceAtLeast(160f) to minDim
        }
    }

    private fun emitTwoFingerScroll(dxPx: Float, dyPx: Float) {
        // Two-finger drag-to-scroll in WHEEL_DELTA units (120 per detent).
        scrollAccumX += (dxPx / density) * 4.0f
        scrollAccumY += (dyPx / density) * 4.0f
        val sendX = if (kotlin.math.abs(scrollAccumX) >= 30f) scrollAccumX.roundToInt() else 0
        val sendY = if (kotlin.math.abs(scrollAccumY) >= 30f) scrollAccumY.roundToInt() else 0
        if (sendX != 0 || sendY != 0) {
            scrollAccumX -= sendX
            scrollAccumY -= sendY
            sendMouseScroll(sendX, sendY)
        }
    }

    private fun handleDirectTouch(event: MotionEvent): Boolean {
        val now = SystemClock.uptimeMillis()
        when (event.actionMasked) {
            MotionEvent.ACTION_DOWN -> {
                activePointerId = event.getPointerId(0)
                maxPointerCount = 1
                downX = event.x
                downY = event.y
                directDragging = false
                directRightClicked = false
                val (nx, ny) = viewCoordsToNormalized(event.x, event.y)
                cursorX = nx
                cursorY = ny
                sendMouseAbs(nx, ny)
                scheduleDirectLongPress()
                return true
            }
            MotionEvent.ACTION_POINTER_DOWN -> {
                maxPointerCount = max(maxPointerCount, event.pointerCount)
                cancelDirectLongPress()
                if (directDragging) {
                    directDragging = false
                    sendMouseButton(0u, false)
                }
                if (event.pointerCount == 2) {
                    val (fx, fy) = focalPoint(event)
                    twoFingerFocalX = fx
                    twoFingerFocalY = fy
                    scrollAccumX = 0f
                    scrollAccumY = 0f
                }
                return true
            }
            MotionEvent.ACTION_MOVE -> {
                if (event.pointerCount >= 2) {
                    val (fx, fy) = focalPoint(event)
                    val dxPx = fx - twoFingerFocalX
                    val dyPx = fy - twoFingerFocalY
                    twoFingerFocalX = fx
                    twoFingerFocalY = fy
                    emitTwoFingerScroll(dxPx, dyPx)
                    return true
                }
                val idx = event.findPointerIndex(activePointerId)
                if (idx >= 0 && !directRightClicked && maxPointerCount == 1) {
                    val x = event.getX(idx)
                    val y = event.getY(idx)
                    if (!directDragging && hypot(x - downX, y - downY) > touchSlopPx) {
                        cancelDirectLongPress()
                        directDragging = true
                        val (dxNorm, dyNorm) = viewCoordsToNormalized(downX, downY)
                        sendMouseAbs(dxNorm, dyNorm)
                        sendMouseButton(0u, true)
                    }
                    if (directDragging) {
                        val (nx, ny) = viewCoordsToNormalized(x, y)
                        cursorX = nx
                        cursorY = ny
                        sendMouseAbs(nx, ny)
                    }
                }
                return true
            }
            MotionEvent.ACTION_UP, MotionEvent.ACTION_CANCEL -> {
                cancelDirectLongPress()
                val isCancel = event.actionMasked == MotionEvent.ACTION_CANCEL
                if (directDragging) {
                    directDragging = false
                    sendMouseButton(0u, false)
                } else if (!isCancel && !directRightClicked && maxPointerCount == 1 && now >= 0L) {
                    val (nx, ny) = viewCoordsToNormalized(event.x, event.y)
                    cursorX = nx
                    cursorY = ny
                    sendMouseAbs(nx, ny)
                    sendMouseButton(0u, true)
                    sendMouseButton(0u, false)
                }
                activePointerId = MotionEvent.INVALID_POINTER_ID
                maxPointerCount = 0
                return true
            }
        }
        return true
    }

    private fun scheduleDirectLongPress() {
        cancelDirectLongPress()
        directLongPressScheduled = true
        mainHandler.postDelayed(directLongPressRunnable, 450L)
    }

    private fun cancelDirectLongPress() {
        if (directLongPressScheduled) {
            directLongPressScheduled = false
            mainHandler.removeCallbacks(directLongPressRunnable)
        }
    }

    private fun isRelativeTarget(): Boolean =
        mousePolicy == "force_relative" || (mousePolicy != "force_absolute" && hostMouseMode == "relative")

    private fun isPointerMouse(event: MotionEvent): Boolean {
        if (event.isFromSource(InputDevice.SOURCE_MOUSE)) return true
        return event.pointerCount > 0 && event.getToolType(0) == MotionEvent.TOOL_TYPE_MOUSE
    }

    private fun syncButtonMask(prevMask: Int, newMask: Int): Int {
        val map = listOf(
            MotionEvent.BUTTON_PRIMARY to 0u,
            MotionEvent.BUTTON_SECONDARY to 1u,
            MotionEvent.BUTTON_TERTIARY to 2u,
            MotionEvent.BUTTON_BACK to 3u,
            MotionEvent.BUTTON_FORWARD to 4u,
        )
        for ((androidBit, reachBtn) in map) {
            val wasDown = (prevMask and androidBit) != 0
            val isDown = (newMask and androidBit) != 0
            if (isDown != wasDown) {
                sendMouseButton(reachBtn, isDown)
            }
        }
        return newMask
    }

    private fun focalPoint(event: MotionEvent): Pair<Float, Float> {
        val n = event.pointerCount.coerceAtLeast(1)
        var sx = 0f
        var sy = 0f
        for (i in 0 until n) {
            sx += event.getX(i)
            sy += event.getY(i)
        }
        return (sx / n) to (sy / n)
    }

    private fun viewCoordsToNormalized(px: Float, py: Float): Pair<Float, Float> {
        val vw = width.toFloat().coerceAtLeast(1f)
        val vh = height.toFloat().coerceAtLeast(1f)
        if (streamWidth <= 0 || streamHeight <= 0) {
            return (px / vw).coerceIn(0f, 1f) to (py / vh).coerceIn(0f, 1f)
        }
        val viewRatio = vw / vh
        val videoRatio = streamWidth.toFloat() / streamHeight.toFloat()
        val rectW: Float
        val rectH: Float
        if (videoRatio > viewRatio) {
            rectW = vw
            rectH = vw / videoRatio
        } else {
            rectH = vh
            rectW = vh * videoRatio
        }
        val left = (vw - rectW) * 0.5f
        val top = (vh - rectH) * 0.5f
        return ((px - left) / rectW).coerceIn(0f, 1f) to ((py - top) / rectH).coerceIn(0f, 1f)
    }
}
