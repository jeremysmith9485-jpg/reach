package dev.reach.android

import android.content.Context
import android.graphics.Bitmap
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.Paint
import android.graphics.Path
import android.graphics.RectF
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.text.InputType
import android.text.TextUtils
import android.view.HapticFeedbackConstants
import android.view.InputDevice
import android.view.KeyEvent
import android.view.MotionEvent
import android.view.View
import android.view.ViewConfiguration
import android.view.WindowInsets
import android.view.inputmethod.BaseInputConnection
import android.view.inputmethod.CompletionInfo
import android.view.inputmethod.CorrectionInfo
import android.view.inputmethod.EditorInfo
import android.view.inputmethod.ExtractedText
import android.view.inputmethod.ExtractedTextRequest
import android.view.inputmethod.InputConnection
import android.view.inputmethod.InputMethodManager
import android.view.inputmethod.SurroundingText
import android.view.inputmethod.TextAttribute
import androidx.annotation.RequiresApi
import androidx.core.view.inputmethod.EditorInfoCompat
import kotlin.math.abs
import kotlin.math.hypot
import kotlin.math.max
import kotlin.math.roundToInt
import uniffi.reach_android.CursorUpdateEvent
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
        set(value) {
            if (field != value) {
                field = value
                syncViewportCursorMode()
            }
        }
    var cursorMode: TrackpadCursorMode = TrackpadCursorMode.CENTERED_PAN
        set(value) {
            if (field != value) {
                field = value
                syncViewportCursorMode()
            }
        }
    var sessionUsesCursorForwarding: Boolean = true
        set(value) {
            if (field != value) {
                field = value
                if (value) {
                    hostCursorVisible = true
                }
                invalidate()
            }
        }
    var trackpadSensitivity: Float = 1.0f
    var naturalScroll: Boolean = true
    var hostMouseMode: String = "absolute"
        set(value) {
            if (field != value) {
                field = value
                syncPointerCapture()
                syncViewportCursorMode()
            }
        }
    var mousePolicy: String = "auto"
        set(value) {
            if (field != value) {
                field = value
                syncPointerCapture()
                syncViewportCursorMode()
            }
        }
    var streamWidth: Int = 0
        set(value) {
            if (field != value) {
                field = value
                invalidate()
            }
        }
    var streamHeight: Int = 0
        set(value) {
            if (field != value) {
                field = value
                invalidate()
            }
        }
    var resizeFrozen: Boolean = false
    var virtualGamepadActive: Boolean = false
        set(value) {
            if (field != value) {
                field = value
                syncViewportCursorMode()
            }
        }
    var transformController: ViewportTransformController? = null
    var hasLatchedModifiers: () -> Boolean = { false }
    var onConsumeLatchedModifiers: () -> Unit = {}
    var onPointerCaptureChangedCallback: (Boolean) -> Unit = {}
    var gamepadManager: AndroidGamepadManager? = null
    var stylusPalmRejection: Boolean = true
    private val stylusController = StylusInputController()
    private val imeBridge = RemoteImeTextBridge()
    private var activeStylusPointerId: Int = MotionEvent.INVALID_POINTER_ID

    private enum class TwoFingerMode {
        UNDECIDED,
        PINCH_ZOOM,
        SCROLL,
        ZOOM_PAN,
    }

    private data class CachedCursorBitmap(
        val bitmap: Bitmap,
        val width: Int,
        val height: Int,
        val hotspotX: Int,
        val hotspotY: Int,
    )

    private val touchSlopPx = ViewConfiguration.get(context).scaledTouchSlop.toFloat().coerceAtLeast(12f)
    private val density = context.resources.displayMetrics.density.coerceAtLeast(1f)
    private val mainHandler = Handler(Looper.getMainLooper())

    // Trackpad virtual normalized cursor & sprite cache
    private var cursorX = 0.5f
    private var cursorY = 0.5f
    private val cursorBitmaps = object : LinkedHashMap<ULong, CachedCursorBitmap>(32, 0.75f, true) {
        override fun removeEldestEntry(eldest: MutableMap.MutableEntry<ULong, CachedCursorBitmap>?): Boolean {
            if (size > 64) {
                eldest?.value?.bitmap?.let { if (!it.isRecycled) it.recycle() }
                return true
            }
            return false
        }
    }
    private var activeCursorId: ULong? = null
    private var hostCursorVisible: Boolean = true
    private var clickPulseActive: Boolean = false
    private val clickPulseClearRunnable = Runnable {
        clickPulseActive = false
        invalidate()
    }
    private val cursorBitmapPaint = Paint(Paint.FILTER_BITMAP_FLAG or Paint.ANTI_ALIAS_FLAG)
    private val cursorStrokePaint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        style = Paint.Style.STROKE
        strokeJoin = Paint.Join.ROUND
        strokeCap = Paint.Cap.ROUND
    }
    private val cursorFillPaint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        style = Paint.Style.FILL
    }
    private val cursorRingPaint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        style = Paint.Style.STROKE
        strokeWidth = 2f * density
    }
    private val fallbackArrowPath = Path()
    private val cursorDstRect = RectF()

    // Shared gesture tracking
    private var activePointerId = MotionEvent.INVALID_POINTER_ID
    private var gestureStartMs = 0L
    private var maxPointerCount = 0
    private var downX = 0f
    private var downY = 0f
    private var lastX = 0f
    private var lastY = 0f
    private var maxTravelPx = 0f

    // Trackpad & direct multi-touch tap / drag-lock / scroll / pinch-zoom state
    private var lastTapUpMs = 0L
    private var lastTapX = 0f
    private var lastTapY = 0f
    private var trackpadDragLocked = false
    private var twoFingerStartMs = 0L
    private var twoFingerMode = TwoFingerMode.UNDECIDED
    private var twoFingerStartSpan = 0f
    private var twoFingerPrevSpan = 0f
    private var twoFingerStartFocalX = 0f
    private var twoFingerStartFocalY = 0f
    private var twoFingerPrevFocalX = 0f
    private var twoFingerPrevFocalY = 0f
    private var twoFingerMaxFocalTravelPx = 0f
    private var twoFingerMaxSpanDeltaPx = 0f
    private var threeFingerPrevFocalX = 0f
    private var threeFingerPrevFocalY = 0f
    private var threeFingerPanning = false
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
        setWillNotDraw(false)
        isFocusable = true
        isFocusableInTouchMode = true
        isClickable = true
    }

    override fun onSizeChanged(w: Int, h: Int, oldw: Int, oldh: Int) {
        super.onSizeChanged(w, h, oldw, oldh)
        transformController?.updateViewSize(w, h)
        syncViewportCursorMode()
    }

    fun isCenteredPanActive(): Boolean =
        !virtualGamepadActive &&
            touchMode == TouchInputMode.TRACKPAD &&
            cursorMode == TrackpadCursorMode.CENTERED_PAN &&
            !isRelativeTarget() &&
            !hasPointerCapture()

    fun syncAfterViewportBoundsChange() {
        if (isCenteredPanActive()) {
            transformController?.centerOnCursor(cursorX, cursorY)
        } else if (transformController?.transform?.isZoomed == true) {
            transformController?.ensureCursorVisible(cursorX, cursorY, 44f * density)
        }
        invalidate()
    }

    private fun activeVideoRect(): VideoRect {
        transformController?.currentVideoRect()?.let { return it }
        return ViewportGeometry.computeVideoRect(
            viewW = width.toFloat().coerceAtLeast(1f),
            viewH = height.toFloat().coerceAtLeast(1f),
            streamW = streamWidth,
            streamH = streamHeight,
            transform = transformController?.transform ?: ViewportTransform(),
            allowOverscroll = false,
            topLockFraction = transformController?.topLockFraction,
        )
    }

    fun resetImeSession() {
        imeBridge.reset()
        val imm = context.getSystemService(Context.INPUT_METHOD_SERVICE) as? InputMethodManager
        if (imm?.isActive(this) == true) {
            imm.restartInput(this)
        }
    }

    fun syncViewportCursorMode() {
        val centered = isCenteredPanActive()
        transformController?.allowOverscroll = false
        if (centered) {
            transformController?.centerOnCursor(cursorX, cursorY)
        }
        invalidate()
    }

    fun zoomAroundCurrentCursor(factor: Float) {
        if (isCenteredPanActive()) {
            transformController?.zoomCenteredOnCursor(factor, cursorX, cursorY)
        } else {
            transformController?.zoomBy(factor)
        }
        invalidate()
    }

    fun resetZoomKeepingCenter() {
        transformController?.resetKeepingCenter(cursorX, cursorY)
        invalidate()
    }

    fun applyCursorUpdates(updates: List<CursorUpdateEvent>) {
        if (updates.isEmpty()) return
        var dirty = false
        for (ev in updates) {
            when (ev.kind) {
                "shape" -> {
                    val w = ev.width.toInt()
                    val h = ev.height.toInt()
                    if (w > 0 && h > 0 && ev.rgba.size >= w * h * 4) {
                        val pixels = IntArray(w * h)
                        val bytes = ev.rgba
                        for (i in 0 until w * h) {
                            val o = i * 4
                            val r = bytes[o].toInt() and 0xFF
                            val g = bytes[o + 1].toInt() and 0xFF
                            val b = bytes[o + 2].toInt() and 0xFF
                            val a = bytes[o + 3].toInt() and 0xFF
                            pixels[i] = (a shl 24) or (r shl 16) or (g shl 8) or b
                        }
                        val bmp = Bitmap.createBitmap(pixels, w, h, Bitmap.Config.ARGB_8888)
                        val old = cursorBitmaps.put(
                            ev.cursorId,
                            CachedCursorBitmap(
                                bitmap = bmp,
                                width = w,
                                height = h,
                                hotspotX = ev.hotspotX.toInt(),
                                hotspotY = ev.hotspotY.toInt(),
                            ),
                        )
                        if (old != null && !old.bitmap.isRecycled) {
                            old.bitmap.recycle()
                        }
                        dirty = true
                    }
                }
                "set" -> {
                    hostCursorVisible = ev.visible
                    activeCursorId = if (ev.visible) ev.cursorId else null
                    dirty = true
                }
            }
        }
        if (dirty) {
            invalidate()
        }
    }

    private fun triggerClickPulse() {
        mainHandler.removeCallbacks(clickPulseClearRunnable)
        clickPulseActive = true
        invalidate()
        mainHandler.postDelayed(clickPulseClearRunnable, 130L)
    }

    override fun onDraw(canvas: Canvas) {
        super.onDraw(canvas)
        if (width <= 0 || height <= 0 || streamWidth <= 0 || streamHeight <= 0) return
        val stylusHover = stylusController.isHovering
        if (!stylusHover) {
            if (touchMode != TouchInputMode.TRACKPAD) return
            if (cursorMode == TrackpadCursorMode.HOST_VIDEO && !sessionUsesCursorForwarding) return
            if (isRelativeTarget() || hasPointerCapture() || !hostCursorVisible) return
        }

        val rect = activeVideoRect()
        val (nx, ny) = if (stylusHover) {
            stylusController.lastCursorX to stylusController.lastCursorY
        } else {
            cursorX to cursorY
        }
        val sx = rect.left + nx * rect.width
        val sy = rect.top + ny * rect.height

        if (stylusHover) {
            cursorRingPaint.color = Color.argb(215, 56, 189, 248)
            cursorRingPaint.strokeWidth = 2.0f * density
            canvas.drawCircle(sx, sy, 10f * density, cursorRingPaint)
        } else if (trackpadDragLocked) {
            cursorRingPaint.color = Color.argb(215, 52, 211, 153)
            cursorRingPaint.strokeWidth = 2.2f * density
            canvas.drawCircle(sx, sy, 13f * density, cursorRingPaint)
        } else if (clickPulseActive) {
            cursorRingPaint.color = Color.argb(190, 96, 165, 250)
            cursorRingPaint.strokeWidth = 2f * density
            canvas.drawCircle(sx, sy, 11f * density, cursorRingPaint)
        }

        val cached = activeCursorId?.let { cursorBitmaps[it] }
        if (cached != null && !cached.bitmap.isRecycled) {
            val baseMax = max(cached.width, cached.height).coerceAtLeast(16).toFloat()
            val scale = (density * 0.9f * (32f / baseMax)).coerceIn(0.85f, 2.4f)
            val left = sx - cached.hotspotX * scale
            val top = sy - cached.hotspotY * scale
            cursorDstRect.set(left, top, left + cached.width * scale, top + cached.height * scale)
            canvas.drawBitmap(cached.bitmap, null, cursorDstRect, cursorBitmapPaint)
        } else {
            // Crisp built-in vector arrow with exact hotspot at (sx, sy)
            val s = density.coerceIn(1f, 3.5f) * 1.15f
            fallbackArrowPath.reset()
            fallbackArrowPath.moveTo(sx, sy)
            fallbackArrowPath.lineTo(sx, sy + 18f * s)
            fallbackArrowPath.lineTo(sx + 4.8f * s, sy + 13.8f * s)
            fallbackArrowPath.lineTo(sx + 8.4f * s, sy + 20.8f * s)
            fallbackArrowPath.lineTo(sx + 11.1f * s, sy + 19.4f * s)
            fallbackArrowPath.lineTo(sx + 7.5f * s, sy + 12.6f * s)
            fallbackArrowPath.lineTo(sx + 13.2f * s, sy + 12.4f * s)
            fallbackArrowPath.close()

            cursorStrokePaint.color = Color.argb(235, 10, 14, 22)
            cursorStrokePaint.strokeWidth = 2.6f * s
            canvas.drawPath(fallbackArrowPath, cursorStrokePaint)
            cursorFillPaint.color = Color.WHITE
            canvas.drawPath(fallbackArrowPath, cursorFillPaint)
        }
    }

    override fun onCheckIsTextEditor(): Boolean = true

    override fun onCreateInputConnection(outAttrs: EditorInfo): InputConnection {
        outAttrs.inputType = InputType.TYPE_CLASS_TEXT or
            InputType.TYPE_TEXT_FLAG_AUTO_CORRECT or
            InputType.TYPE_TEXT_FLAG_CAP_SENTENCES or
            InputType.TYPE_TEXT_FLAG_MULTI_LINE
        outAttrs.imeOptions = EditorInfo.IME_FLAG_NO_EXTRACT_UI or
            EditorInfo.IME_FLAG_NO_FULLSCREEN or
            EditorInfo.IME_ACTION_NONE
        val snapshotText = imeBridge.fullText()
        outAttrs.initialSelStart = imeBridge.selectionStart()
        outAttrs.initialSelEnd = imeBridge.selectionEnd()
        outAttrs.initialCapsMode = TextUtils.getCapsMode(
            snapshotText,
            imeBridge.selectionEnd(),
            TextUtils.CAP_MODE_SENTENCES,
        )
        EditorInfoCompat.setInitialSurroundingText(outAttrs, snapshotText)
        return if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
            ReachInputConnectionApi34()
        } else {
            ReachInputConnection()
        }
    }

    private open inner class ReachInputConnection : BaseInputConnection(this@ReachInputOverlayView, true) {
        private var batchEditDepth = 0
        private var selectionDirtyInBatch = false

        protected fun notifySelectionChanged() {
            if (batchEditDepth > 0) {
                selectionDirtyInBatch = true
                return
            }
            val imm = context.getSystemService(Context.INPUT_METHOD_SERVICE) as? InputMethodManager ?: return
            imm.updateSelection(
                this@ReachInputOverlayView,
                imeBridge.selectionStart(),
                imeBridge.selectionEnd(),
                imeBridge.composingStart(),
                imeBridge.composingEnd(),
            )
        }

        protected fun dispatchOps(ops: List<ImeRemoteOp>, allowModifierTap: Boolean): Boolean {
            var didReset = false
            for (op in ops) {
                when (op) {
                    is ImeRemoteOp.Backspace -> repeat(op.count) {
                        sendKeyHid(0x2Au, true)
                        sendKeyHid(0x2Au, false)
                    }
                    is ImeRemoteOp.ForwardDelete -> repeat(op.count) {
                        sendKeyHid(0x4Cu, true)
                        sendKeyHid(0x4Cu, false)
                    }
                    is ImeRemoteOp.Text -> {
                        if (allowModifierTap && hasLatchedModifiers() && op.value.length == 1 && sendAsciiKeyTap(op.value)) {
                            onConsumeLatchedModifiers()
                            resetImeSession()
                            didReset = true
                        } else {
                            sendTextInput(op.value)
                            if (allowModifierTap && hasLatchedModifiers()) {
                                onConsumeLatchedModifiers()
                            }
                        }
                    }
                }
            }
            return didReset
        }

        override fun beginBatchEdit(): Boolean {
            batchEditDepth++
            return true
        }

        override fun endBatchEdit(): Boolean {
            if (batchEditDepth > 0) {
                batchEditDepth--
            }
            if (batchEditDepth == 0 && selectionDirtyInBatch) {
                selectionDirtyInBatch = false
                notifySelectionChanged()
            }
            return batchEditDepth > 0
        }

        override fun closeConnection() {
            batchEditDepth = 0
            selectionDirtyInBatch = false
            super.closeConnection()
        }

        override fun commitText(text: CharSequence?, newCursorPosition: Int): Boolean {
            val str = text?.toString().orEmpty()
            val hadComposingOrSelection = imeBridge.hasComposing() || imeBridge.hasSelection()
            val ops = imeBridge.onCommitText(str)
            val didReset = dispatchOps(ops, allowModifierTap = !hadComposingOrSelection)
            if (!didReset) {
                notifySelectionChanged()
            }
            return true
        }

        override fun commitCompletion(text: CompletionInfo?): Boolean {
            val str = text?.text?.toString() ?: return false
            return commitText(str, 1)
        }

        override fun setComposingText(text: CharSequence?, newCursorPosition: Int): Boolean {
            val str = text?.toString().orEmpty()
            val ops = imeBridge.onSetComposingText(str)
            dispatchOps(ops, allowModifierTap = false)
            notifySelectionChanged()
            return true
        }

        override fun setComposingRegion(start: Int, end: Int): Boolean {
            imeBridge.onSetComposingRegion(start, end)
            notifySelectionChanged()
            return true
        }

        override fun finishComposingText(): Boolean {
            imeBridge.onFinishComposingText()
            notifySelectionChanged()
            return true
        }

        override fun setSelection(start: Int, end: Int): Boolean {
            imeBridge.onSetSelection(start, end)
            notifySelectionChanged()
            return true
        }

        override fun commitCorrection(correctionInfo: CorrectionInfo?): Boolean = true

        override fun deleteSurroundingText(beforeLength: Int, afterLength: Int): Boolean {
            val ops = imeBridge.onDeleteSurroundingText(beforeLength, afterLength)
            dispatchOps(ops, allowModifierTap = false)
            notifySelectionChanged()
            return true
        }

        override fun deleteSurroundingTextInCodePoints(beforeLength: Int, afterLength: Int): Boolean {
            val ops = imeBridge.onDeleteSurroundingCodePoints(beforeLength, afterLength)
            dispatchOps(ops, allowModifierTap = false)
            notifySelectionChanged()
            return true
        }

        override fun getTextBeforeCursor(n: Int, flags: Int): CharSequence =
            imeBridge.getTextBeforeCursor(n)

        override fun getTextAfterCursor(n: Int, flags: Int): CharSequence =
            imeBridge.getTextAfterCursor(n)

        override fun getSelectedText(flags: Int): CharSequence? =
            imeBridge.getSelectedText().takeIf { it.isNotEmpty() }

        override fun getCursorCapsMode(reqModes: Int): Int =
            TextUtils.getCapsMode(imeBridge.fullText(), imeBridge.selectionEnd(), reqModes)

        override fun getExtractedText(request: ExtractedTextRequest?, flags: Int): ExtractedText {
            return ExtractedText().apply {
                text = imeBridge.fullText()
                startOffset = 0
                selectionStart = imeBridge.selectionStart()
                selectionEnd = imeBridge.selectionEnd()
            }
        }

        override fun getSurroundingText(
            beforeLength: Int,
            afterLength: Int,
            flags: Int,
        ): SurroundingText? {
            if (Build.VERSION.SDK_INT < Build.VERSION_CODES.S) return null
            val slice = imeBridge.getSurroundingSlice(beforeLength, afterLength)
            return SurroundingText(slice.text, slice.selectionStart, slice.selectionEnd, slice.offset)
        }

        override fun performEditorAction(editorAction: Int): Boolean {
            sendKeyHid(0x28u, true)
            sendKeyHid(0x28u, false)
            resetImeSession()
            return true
        }

        override fun performContextMenuAction(id: Int): Boolean {
            val (keyUsage, shouldReset) = when (id) {
                android.R.id.selectAll -> 0x04u to true
                android.R.id.copy -> 0x06u to false
                android.R.id.cut -> 0x1Bu to true
                android.R.id.paste -> 0x19u to true
                else -> return false
            }
            sendKeyHid(0xE0u, true)
            sendKeyHid(keyUsage, true)
            sendKeyHid(keyUsage, false)
            sendKeyHid(0xE0u, false)
            if (shouldReset) {
                resetImeSession()
            }
            return true
        }

        override fun requestCursorUpdates(cursorUpdateMode: Int): Boolean = false

        override fun reportFullscreenMode(enabled: Boolean): Boolean = false

        override fun sendKeyEvent(event: KeyEvent): Boolean {
            if (event.action == KeyEvent.ACTION_DOWN) {
                when (event.keyCode) {
                    KeyEvent.KEYCODE_DEL -> {
                        if (imeBridge.hasSelection()) {
                            val ops = imeBridge.onDeleteSelection()
                            dispatchOps(ops, allowModifierTap = false)
                            notifySelectionChanged()
                            return true
                        }
                        imeBridge.onBackspaceKey()
                        val handled = handleKeyEvent(event) || super.sendKeyEvent(event)
                        notifySelectionChanged()
                        return handled
                    }
                    KeyEvent.KEYCODE_FORWARD_DEL -> {
                        imeBridge.onFinishComposingText()
                        val handled = handleKeyEvent(event) || super.sendKeyEvent(event)
                        notifySelectionChanged()
                        return handled
                    }
                    KeyEvent.KEYCODE_ENTER,
                    KeyEvent.KEYCODE_NUMPAD_ENTER,
                    KeyEvent.KEYCODE_TAB,
                    KeyEvent.KEYCODE_ESCAPE,
                    KeyEvent.KEYCODE_DPAD_LEFT,
                    KeyEvent.KEYCODE_DPAD_RIGHT,
                    KeyEvent.KEYCODE_DPAD_UP,
                    KeyEvent.KEYCODE_DPAD_DOWN,
                    KeyEvent.KEYCODE_MOVE_HOME,
                    KeyEvent.KEYCODE_MOVE_END,
                    -> resetImeSession()
                    else -> {
                        if (!KeyEvent.isModifierKey(event.keyCode)) {
                            val hasMod = event.isCtrlPressed ||
                                event.isAltPressed ||
                                event.isMetaPressed ||
                                hasLatchedModifiers()
                            if (hasMod) {
                                resetImeSession()
                            } else {
                                val unicode = event.unicodeChar
                                if (unicode >= 0x20 && unicode != 0x7F) {
                                    val ch = String(Character.toChars(unicode))
                                    val handled = handleKeyEvent(event) || super.sendKeyEvent(event)
                                    if (handled) {
                                        imeBridge.onExternalCommittedText(ch)
                                        notifySelectionChanged()
                                    }
                                    return handled
                                }
                            }
                        }
                    }
                }
            }
            return handleKeyEvent(event) || super.sendKeyEvent(event)
        }
    }

    @RequiresApi(Build.VERSION_CODES.UPSIDE_DOWN_CAKE)
    private inner class ReachInputConnectionApi34 : ReachInputConnection() {
        override fun replaceText(
            start: Int,
            end: Int,
            text: CharSequence,
            newCursorPosition: Int,
            textAttribute: TextAttribute?,
        ): Boolean {
            val ops = imeBridge.onReplaceText(start, end, text.toString())
            dispatchOps(ops, allowModifierTap = false)
            notifySelectionChanged()
            return true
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
        syncViewportCursorMode()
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
        mainHandler.removeCallbacks(clickPulseClearRunnable)
        cancelDirectLongPress()
        sendReleaseAll()
        gamepadManager?.neutralizeAll()
        gamepadManager?.cancelAllRumble()
        if (hasPointerCapture()) {
            releasePointerCapture()
        }
        cursorBitmaps.values.forEach { if (!it.bitmap.isRecycled) it.bitmap.recycle() }
        cursorBitmaps.clear()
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

    private fun cancelActiveFingerGesture() {
        cancelDirectLongPress()
        if (trackpadDragLocked || directDragging) {
            trackpadDragLocked = false
            directDragging = false
            sendMouseButton(0u, false)
        }
        activePointerId = MotionEvent.INVALID_POINTER_ID
        maxPointerCount = 0
        twoFingerMode = TwoFingerMode.UNDECIDED
        threeFingerPanning = false
    }

    private fun dispatchStylusActions(actions: List<StylusAction>) {
        for (a in actions) {
            when (a) {
                is StylusAction.CancelFingerGesture -> cancelActiveFingerGesture()
                is StylusAction.MoveAbs -> {
                    cursorX = a.nx
                    cursorY = a.ny
                    sendMouseAbs(a.nx, a.ny)
                }
                is StylusAction.MouseButton -> sendMouseButton(a.button, a.down)
                is StylusAction.HapticFeedback -> performHapticFeedback(HapticFeedbackConstants.KEYBOARD_TAP)
            }
        }
        invalidate()
    }

    private fun findStylusPointerIndex(event: MotionEvent): Int {
        for (i in 0 until event.pointerCount) {
            if (activeStylusPointerId != MotionEvent.INVALID_POINTER_ID &&
                event.getPointerId(i) == activeStylusPointerId
            ) {
                return i
            }
            if (StylusInputController.isStylusToolType(event.getToolType(i))) {
                return i
            }
        }
        return -1
    }

    override fun onHoverEvent(event: MotionEvent): Boolean {
        val stylusIdx = findStylusPointerIndex(event)
        val isStylus = stylusIdx >= 0 || event.isFromSource(InputDevice.SOURCE_STYLUS)
        if (isStylus) {
            val idx = if (stylusIdx >= 0) stylusIdx else 0
            val (nx, ny) = viewCoordsToNormalized(event.getX(idx), event.getY(idx))
            val nowMs = SystemClock.uptimeMillis()
            val actions = when (event.actionMasked) {
                MotionEvent.ACTION_HOVER_ENTER -> stylusController.onHoverEnter(nx, ny, nowMs)
                MotionEvent.ACTION_HOVER_MOVE -> stylusController.onHoverMove(nx, ny, event.buttonState, nowMs)
                MotionEvent.ACTION_HOVER_EXIT -> stylusController.onHoverExit(nowMs)
                else -> emptyList()
            }
            dispatchStylusActions(actions)
            return true
        }
        if (isPointerMouse(event)) {
            mouseDeviceSeen = true
            syncPointerCapture()
            if (hasPointerCapture()) {
                return true
            }
            if (event.actionMasked == MotionEvent.ACTION_HOVER_MOVE ||
                event.actionMasked == MotionEvent.ACTION_HOVER_ENTER
            ) {
                val (nx, ny) = viewCoordsToNormalized(event.x, event.y)
                cursorX = nx
                cursorY = ny
                sendMouseAbs(nx, ny)
                return true
            }
        }
        return super.onHoverEvent(event)
    }

    override fun onTouchEvent(event: MotionEvent): Boolean {
        if (!hasFocus()) {
            requestFocus()
        }
        val stylusIdx = findStylusPointerIndex(event)
        if (stylusIdx >= 0) {
            val nowMs = SystemClock.uptimeMillis()
            val actionIdx = event.actionIndex
            val actionPointerId = event.getPointerId(actionIdx)
            val actionTool = event.getToolType(actionIdx)
            val (nx, ny) = viewCoordsToNormalized(event.getX(stylusIdx), event.getY(stylusIdx))
            val actions = when (event.actionMasked) {
                MotionEvent.ACTION_DOWN -> {
                    activeStylusPointerId = event.getPointerId(stylusIdx)
                    stylusController.onTouchDown(nx, ny, event.getToolType(stylusIdx), event.buttonState, nowMs)
                }
                MotionEvent.ACTION_POINTER_DOWN -> {
                    if (StylusInputController.isStylusToolType(actionTool)) {
                        activeStylusPointerId = actionPointerId
                        val (snx, sny) = viewCoordsToNormalized(event.getX(actionIdx), event.getY(actionIdx))
                        stylusController.onTouchDown(snx, sny, actionTool, event.buttonState, nowMs)
                    } else {
                        stylusController.onTouchMove(nx, ny, nowMs)
                    }
                }
                MotionEvent.ACTION_MOVE -> stylusController.onTouchMove(nx, ny, nowMs)
                MotionEvent.ACTION_POINTER_UP -> {
                    if (actionPointerId == activeStylusPointerId) {
                        activeStylusPointerId = MotionEvent.INVALID_POINTER_ID
                        stylusController.onTouchUp(nowMs)
                    } else {
                        emptyList()
                    }
                }
                MotionEvent.ACTION_UP -> {
                    activeStylusPointerId = MotionEvent.INVALID_POINTER_ID
                    stylusController.onTouchUp(nowMs)
                }
                MotionEvent.ACTION_CANCEL -> {
                    activeStylusPointerId = MotionEvent.INVALID_POINTER_ID
                    stylusController.onTouchCancel(nowMs)
                }
                else -> emptyList()
            }
            dispatchStylusActions(actions)
            return true
        }
        if (activeStylusPointerId != MotionEvent.INVALID_POINTER_ID &&
            (event.actionMasked == MotionEvent.ACTION_UP || event.actionMasked == MotionEvent.ACTION_CANCEL)
        ) {
            activeStylusPointerId = MotionEvent.INVALID_POINTER_ID
            dispatchStylusActions(stylusController.onTouchCancel(SystemClock.uptimeMillis()))
            return true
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
        if (stylusController.shouldRejectFingerTouch(stylusPalmRejection, SystemClock.uptimeMillis())) {
            return true
        }

        return when (touchMode) {
            TouchInputMode.TRACKPAD -> handleTrackpadTouch(event)
            TouchInputMode.DIRECT -> handleDirectTouch(event)
        }
    }

    private fun initTwoFingerTracking(event: MotionEvent, now: Long) {
        twoFingerStartMs = now
        twoFingerMode = TwoFingerMode.UNDECIDED
        twoFingerStartSpan = pointerSpan(event)
        twoFingerPrevSpan = twoFingerStartSpan
        val (fx, fy) = focalPoint(event)
        twoFingerStartFocalX = fx
        twoFingerStartFocalY = fy
        twoFingerPrevFocalX = fx
        twoFingerPrevFocalY = fy
        twoFingerMaxFocalTravelPx = 0f
        twoFingerMaxSpanDeltaPx = 0f
        scrollAccumX = 0f
        scrollAccumY = 0f
    }

    private fun handleTwoFingerMove(event: MotionEvent, panWhenZoomed: Boolean) {
        val curSpan = pointerSpan(event)
        val (fx, fy) = focalPoint(event)
        val spanDeltaFromStart = abs(curSpan - twoFingerStartSpan)
        val focalTravelFromStart = hypot(fx - twoFingerStartFocalX, fy - twoFingerStartFocalY)
        val spanRatio = if (twoFingerStartSpan > 1f) curSpan / twoFingerStartSpan else 1f
        twoFingerMaxFocalTravelPx = max(twoFingerMaxFocalTravelPx, focalTravelFromStart)
        twoFingerMaxSpanDeltaPx = max(twoFingerMaxSpanDeltaPx, spanDeltaFromStart)

        if (twoFingerMode == TwoFingerMode.UNDECIDED) {
            val isPinch = (spanDeltaFromStart >= 10f * density && spanDeltaFromStart >= focalTravelFromStart * 0.42f) ||
                (abs(spanRatio - 1f) >= 0.08f && spanDeltaFromStart >= 8f * density)
            if (isPinch && transformController != null) {
                twoFingerMode = TwoFingerMode.PINCH_ZOOM
                twoFingerPrevSpan = curSpan
                twoFingerPrevFocalX = fx
                twoFingerPrevFocalY = fy
            } else if (focalTravelFromStart >= 14f * density) {
                val isZoomed = transformController?.transform?.isZoomed == true
                twoFingerMode = if (panWhenZoomed && isZoomed) TwoFingerMode.ZOOM_PAN else TwoFingerMode.SCROLL
                twoFingerPrevFocalX = fx
                twoFingerPrevFocalY = fy
            }
        } else if ((twoFingerMode == TwoFingerMode.SCROLL || twoFingerMode == TwoFingerMode.ZOOM_PAN) &&
            transformController != null &&
            spanDeltaFromStart >= 22f * density &&
            abs(spanRatio - 1f) >= 0.15f
        ) {
            // Upgrade to pinch-zoom even after one finger starts moving before the second diverges.
            twoFingerMode = TwoFingerMode.PINCH_ZOOM
            twoFingerPrevSpan = curSpan
            twoFingerPrevFocalX = fx
            twoFingerPrevFocalY = fy
        }

        val dxPx = fx - twoFingerPrevFocalX
        val dyPx = fy - twoFingerPrevFocalY

        when (twoFingerMode) {
            TwoFingerMode.PINCH_ZOOM -> {
                val scaleFactor = (curSpan / twoFingerPrevSpan.coerceAtLeast(1f)).coerceIn(0.75f, 1.35f)
                if (isCenteredPanActive()) {
                    transformController?.zoomCenteredOnCursor(scaleFactor, cursorX, cursorY)
                } else {
                    transformController?.applyPinch(
                        oldFocalX = twoFingerPrevFocalX,
                        oldFocalY = twoFingerPrevFocalY,
                        newFocalX = fx,
                        newFocalY = fy,
                        scaleFactor = scaleFactor,
                    )
                }
                twoFingerPrevSpan = curSpan
                twoFingerPrevFocalX = fx
                twoFingerPrevFocalY = fy
            }
            TwoFingerMode.ZOOM_PAN -> {
                transformController?.panBy(dxPx, dyPx)
                twoFingerPrevFocalX = fx
                twoFingerPrevFocalY = fy
            }
            TwoFingerMode.SCROLL -> {
                emitTwoFingerScroll(dxPx, dyPx)
                twoFingerPrevFocalX = fx
                twoFingerPrevFocalY = fy
            }
            TwoFingerMode.UNDECIDED -> Unit
        }
    }

    private fun handleTrackpadTouch(event: MotionEvent): Boolean {
        val now = SystemClock.uptimeMillis()
        when (event.actionMasked) {
            MotionEvent.ACTION_DOWN -> {
                activePointerId = event.getPointerId(0)
                gestureStartMs = now
                maxPointerCount = 1
                twoFingerMode = TwoFingerMode.UNDECIDED
                threeFingerPanning = false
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
                    invalidate()
                }
                return true
            }
            MotionEvent.ACTION_POINTER_DOWN -> {
                maxPointerCount = max(maxPointerCount, event.pointerCount)
                if (trackpadDragLocked) {
                    trackpadDragLocked = false
                    sendMouseButton(0u, false)
                }
                if (event.pointerCount == 2) {
                    initTwoFingerTracking(event, now)
                } else if (event.pointerCount == 3) {
                    val (fx, fy) = focalPoint(event)
                    threeFingerPrevFocalX = fx
                    threeFingerPrevFocalY = fy
                    threeFingerPanning = false
                    twoFingerMaxFocalTravelPx = 0f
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
                } else if (event.pointerCount == 2) {
                    handleTwoFingerMove(event, panWhenZoomed = false)
                } else if (event.pointerCount >= 3) {
                    val (fx, fy) = focalPoint(event)
                    val dxPx = fx - threeFingerPrevFocalX
                    val dyPx = fy - threeFingerPrevFocalY
                    threeFingerPrevFocalX = fx
                    threeFingerPrevFocalY = fy
                    twoFingerMaxFocalTravelPx += hypot(dxPx, dyPx)
                    if (transformController?.transform?.isZoomed == true) {
                        if (threeFingerPanning || twoFingerMaxFocalTravelPx >= 10f * density) {
                            threeFingerPanning = true
                            if (isCenteredPanActive()) {
                                val tc = transformController
                                if (tc != null && width > 0 && height > 0) {
                                    val rect = activeVideoRect()
                                    cursorX = (cursorX - dxPx / rect.width.coerceAtLeast(1f)).coerceIn(0f, 1f)
                                    cursorY = (cursorY - dyPx / rect.height.coerceAtLeast(1f)).coerceIn(0f, 1f)
                                    sendMouseAbs(cursorX, cursorY)
                                    tc.centerOnCursor(cursorX, cursorY)
                                    invalidate()
                                }
                            } else {
                                transformController?.panBy(dxPx, dyPx)
                            }
                        }
                    }
                }
                return true
            }
            MotionEvent.ACTION_POINTER_UP -> {
                if (event.pointerCount == 2 && twoFingerMode == TwoFingerMode.PINCH_ZOOM) {
                    transformController?.snapIfNearReset(if (isCenteredPanActive()) cursorX to cursorY else null)
                }
                if (event.pointerCount == 2 && maxPointerCount == 2) {
                    if (twoFingerMode == TwoFingerMode.UNDECIDED &&
                        now - twoFingerStartMs <= 240L &&
                        twoFingerMaxFocalTravelPx <= 28f * density &&
                        twoFingerMaxSpanDeltaPx <= 20f * density
                    ) {
                        sendMouseButton(1u, true)
                        sendMouseButton(1u, false)
                        triggerClickPulse()
                        twoFingerStartMs = 0L // prevent double-firing on 2nd finger lift
                    }
                } else if (event.pointerCount == 3 && maxPointerCount == 3) {
                    if (!threeFingerPanning && now - gestureStartMs <= 260L && twoFingerMaxFocalTravelPx <= 32f * density) {
                        sendMouseButton(2u, true)
                        sendMouseButton(2u, false)
                        triggerClickPulse()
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
                if (twoFingerMode == TwoFingerMode.PINCH_ZOOM) {
                    transformController?.snapIfNearReset(if (isCenteredPanActive()) cursorX to cursorY else null)
                }
                if (trackpadDragLocked) {
                    trackpadDragLocked = false
                    sendMouseButton(0u, false)
                    invalidate()
                } else if (!isCancel &&
                    maxPointerCount == 1 &&
                    now - gestureStartMs <= 220L &&
                    maxTravelPx <= touchSlopPx * 1.4f
                ) {
                    sendMouseButton(0u, true)
                    sendMouseButton(0u, false)
                    resetImeSession()
                    triggerClickPulse()
                    lastTapUpMs = now
                    lastTapX = event.x
                    lastTapY = event.y
                }
                activePointerId = MotionEvent.INVALID_POINTER_ID
                maxPointerCount = 0
                twoFingerMode = TwoFingerMode.UNDECIDED
                threeFingerPanning = false
                return true
            }
        }
        return true
    }

    private fun emitTrackpadMotion(dxPx: Float, dyPx: Float) {
        if (dxPx == 0f && dyPx == 0f) return
        val speedDp = hypot(dxPx, dyPx) / density
        val userSens = trackpadSensitivity.coerceIn(0.5f, 2.5f)
        val gain = 1.25f * userSens * (1f + (speedDp / 24f).coerceAtMost(1.35f))

        if (isRelativeTarget()) {
            val dxRel = (dxPx / density * gain * 1.4f).roundToInt()
            val dyRel = (dyPx / density * gain * 1.4f).roundToInt()
            if (dxRel != 0 || dyRel != 0) {
                sendMouseRel(dxRel, dyRel)
            }
            return
        }

        val zoom = transformController?.transform?.zoom?.coerceAtLeast(1f) ?: 1f
        val (refW, refH) = trackpadRefSpan()
        cursorX = (cursorX + (dxPx / density * gain) / (refW * zoom)).coerceIn(0f, 1f)
        cursorY = (cursorY + (dyPx / density * gain) / (refH * zoom)).coerceIn(0f, 1f)
        sendMouseAbs(cursorX, cursorY)
        if (isCenteredPanActive()) {
            transformController?.centerOnCursor(cursorX, cursorY)
            invalidate()
        } else {
            if (zoom > ViewportTransform.ZOOM_ACTIVE_EPSILON) {
                transformController?.ensureCursorVisible(cursorX, cursorY, 44f * density)
            }
            invalidate()
        }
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
        val scrollSign = if (naturalScroll) 1f else -1f
        scrollAccumX += (dxPx / density) * 4.0f * scrollSign
        scrollAccumY += (dyPx / density) * 4.0f * scrollSign
        val sendX = if (abs(scrollAccumX) >= 30f) scrollAccumX.roundToInt() else 0
        val sendY = if (abs(scrollAccumY) >= 30f) scrollAccumY.roundToInt() else 0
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
                twoFingerMode = TwoFingerMode.UNDECIDED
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
                    initTwoFingerTracking(event, now)
                }
                return true
            }
            MotionEvent.ACTION_MOVE -> {
                if (event.pointerCount == 2) {
                    handleTwoFingerMove(event, panWhenZoomed = true)
                    return true
                }
                if (event.pointerCount > 2) {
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
            MotionEvent.ACTION_POINTER_UP -> {
                if (event.pointerCount == 2 && twoFingerMode == TwoFingerMode.PINCH_ZOOM) {
                    transformController?.snapIfNearReset()
                }
                return true
            }
            MotionEvent.ACTION_UP, MotionEvent.ACTION_CANCEL -> {
                cancelDirectLongPress()
                if (twoFingerMode == TwoFingerMode.PINCH_ZOOM) {
                    transformController?.snapIfNearReset()
                }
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
                    resetImeSession()
                }
                activePointerId = MotionEvent.INVALID_POINTER_ID
                maxPointerCount = 0
                twoFingerMode = TwoFingerMode.UNDECIDED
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

    private fun pointerSpan(event: MotionEvent): Float {
        if (event.pointerCount < 2) return 0f
        return hypot(event.getX(1) - event.getX(0), event.getY(1) - event.getY(0))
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
        val rect = activeVideoRect()
        val nx = ((px - rect.left) / rect.width.coerceAtLeast(1f)).coerceIn(0f, 1f)
        val ny = ((py - rect.top) / rect.height.coerceAtLeast(1f)).coerceIn(0f, 1f)
        return nx to ny
    }
}
