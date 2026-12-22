package dev.reach.android

import android.content.Context
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.Paint
import android.graphics.RectF
import android.view.HapticFeedbackConstants
import android.view.MotionEvent
import android.view.View
import kotlin.math.roundToInt

/**
 * Hardware-accelerated multi-touch Xbox 360 virtual gamepad overlay.
 *
 * Returns `false` from [onTouchEvent] when a touch lands in empty space so gestures pass directly
 * through to [ReachInputOverlayView] underneath.
 */
class VirtualGamepadOverlayView(context: Context) : View(context) {
    private val engine = VirtualGamepadEngine()
    private val density = context.resources.displayMetrics.density.coerceAtLeast(1f)

    var overlayOpacity: Float = 0.65f
        set(value) {
            val clamped = value.coerceIn(0.20f, 1.00f)
            if (field != clamped) {
                field = clamped
                invalidate()
            }
        }

    var overlayScale: Float = 1.00f
        set(value) {
            val clamped = value.coerceIn(0.70f, 1.40f)
            if (field != clamped) {
                field = clamped
                rebuildLayout()
                invalidate()
            }
        }

    var hapticsEnabled: Boolean = true
    var profile: TouchControllerProfile = defaultControllerProfiles().first()
        set(value) {
            if (field != value) {
                field = value
                engine.stickDeadzone = value.stickDeadzone
                engine.triggerLockLt = value.triggerLockLt
                engine.triggerLockRt = value.triggerLockRt
                rebuildLayout()
                invalidate()
            }
        }
    var editLayoutMode: Boolean = false
        set(value) {
            if (field != value) {
                field = value
                draggingControl = null
                if (value) {
                    resetAndEmit()
                }
                invalidate()
            }
        }
    var onStateChanged: (VirtualGamepadOutput) -> Unit = {}
    var onProfileControlMoved: (VirtualControlId, ControlOffset) -> Unit = { _, _ -> }
    var onResetLayoutOffsets: () -> Unit = {}
    var onExitEditLayout: () -> Unit = {}

    private var draggingControl: VirtualControlId? = null
    private var dragLastX: Float = 0f
    private var dragLastY: Float = 0f
    private val editResetBtnRect = RectF()
    private val editDoneBtnRect = RectF()

    // Pre-allocated drawing objects (zero allocations inside onDraw).
    private val fillPaint = Paint(Paint.ANTI_ALIAS_FLAG).apply { style = Paint.Style.FILL }
    private val strokePaint = Paint(Paint.ANTI_ALIAS_FLAG).apply { style = Paint.Style.STROKE }
    private val textPaint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        textAlign = Paint.Align.CENTER
        isFakeBoldText = true
    }
    private val rectF = RectF()
    private val tempRectF = RectF()

    private val colA = Color.rgb(34, 197, 94)
    private val colB = Color.rgb(239, 68, 68)
    private val colX = Color.rgb(59, 130, 246)
    private val colY = Color.rgb(234, 179, 8)
    private val colAccent = Color.rgb(96, 165, 250)
    private val colDeckBg = Color.rgb(12, 16, 24)
    private val colDeckBezel = Color.rgb(36, 48, 68)

    init {
        isFocusable = false
        isClickable = false
        isHapticFeedbackEnabled = true
    }

    override fun onSizeChanged(w: Int, h: Int, oldw: Int, oldh: Int) {
        super.onSizeChanged(w, h, oldw, oldh)
        rebuildLayout()
    }

    override fun onVisibilityChanged(changedView: View, visibility: Int) {
        super.onVisibilityChanged(changedView, visibility)
        if (visibility != VISIBLE) {
            resetAndEmit()
        }
    }

    override fun onDetachedFromWindow() {
        resetAndEmit()
        super.onDetachedFromWindow()
    }

    private fun rebuildLayout() {
        if (width <= 0 || height <= 0) return
        val base = computeVirtualGamepadLayout(
            width = width.toFloat(),
            height = height.toFloat(),
            density = density,
            scale = overlayScale,
        )
        engine.stickDeadzone = profile.stickDeadzone
        engine.triggerLockLt = profile.triggerLockLt
        engine.triggerLockRt = profile.triggerLockRt
        engine.updateLayout(applyProfileToLayout(base, profile))
    }

    private fun resetAndEmit() {
        val out = engine.resetAll()
        onStateChanged(out)
        invalidate()
    }

    override fun onTouchEvent(event: MotionEvent): Boolean {
        if (editLayoutMode) {
            return handleEditLayoutTouch(event)
        }
        val prev = engine.output
        var handled = false
        when (event.actionMasked) {
            MotionEvent.ACTION_DOWN -> {
                val id = event.getPointerId(0)
                handled = engine.onPointerDown(id, event.x, event.y)
                if (!handled) {
                    return false
                }
            }
            MotionEvent.ACTION_POINTER_DOWN -> {
                val idx = event.actionIndex
                val id = event.getPointerId(idx)
                handled = engine.onPointerDown(id, event.getX(idx), event.getY(idx))
            }
            MotionEvent.ACTION_MOVE -> {
                for (i in 0 until event.pointerCount) {
                    val id = event.getPointerId(i)
                    if (engine.onPointerMove(id, event.getX(i), event.getY(i))) {
                        handled = true
                    }
                }
            }
            MotionEvent.ACTION_POINTER_UP -> {
                val idx = event.actionIndex
                val id = event.getPointerId(idx)
                handled = engine.onPointerUp(id)
            }
            MotionEvent.ACTION_UP -> {
                val id = event.getPointerId(0)
                handled = engine.onPointerUp(id)
            }
            MotionEvent.ACTION_CANCEL -> {
                engine.resetAll()
                handled = true
            }
        }

        if (hapticsEnabled && engine.lastEventTriggeredPress) {
            performHapticFeedback(HapticFeedbackConstants.KEYBOARD_TAP)
        }
        val next = engine.output
        if (next != prev) {
            onStateChanged(next)
        }
        if (handled) {
            invalidate()
        }
        return handled
    }

    private fun canonicalClusterId(id: VirtualControlId): VirtualControlId = when (id) {
        VirtualControlId.BTN_B, VirtualControlId.BTN_X, VirtualControlId.BTN_Y -> VirtualControlId.BTN_A
        else -> id
    }

    private fun handleEditLayoutTouch(event: MotionEvent): Boolean {
        when (event.actionMasked) {
            MotionEvent.ACTION_DOWN -> {
                if (editResetBtnRect.contains(event.x, event.y)) {
                    onResetLayoutOffsets()
                    return true
                }
                if (editDoneBtnRect.contains(event.x, event.y)) {
                    onExitEditLayout()
                    return true
                }
                val hit = engine.hitTestControl(event.x, event.y)
                draggingControl = hit?.let { canonicalClusterId(it) }
                dragLastX = event.x
                dragLastY = event.y
                invalidate()
                return true
            }
            MotionEvent.ACTION_MOVE -> {
                val ctrl = draggingControl ?: return true
                if (width > 0 && height > 0) {
                    val dxNorm = (event.x - dragLastX) / width.toFloat()
                    val dyNorm = (event.y - dragLastY) / height.toFloat()
                    dragLastX = event.x
                    dragLastY = event.y
                    val prev = profile.controlOffsets[ctrl] ?: ControlOffset()
                    val next = ControlOffset(prev.dxNorm + dxNorm, prev.dyNorm + dyNorm).clamped()
                    onProfileControlMoved(ctrl, next)
                }
                return true
            }
            MotionEvent.ACTION_UP, MotionEvent.ACTION_CANCEL -> {
                draggingControl = null
                invalidate()
                return true
            }
        }
        return true
    }

    override fun onDraw(canvas: Canvas) {
        super.onDraw(canvas)
        val l = engine.layout ?: return
        val op = if (editLayoutMode) 0.90f else overlayOpacity.coerceIn(0.20f, 1.00f)

        // Portrait handheld console deck framing underneath controls (clips zoomed video cleanly).
        if (height > width) {
            val deckTop = height * PORTRAIT_HANDHELD_TOP_FRACTION
            fillPaint.color = colDeckBg
            canvas.drawRect(0f, deckTop, width.toFloat(), height.toFloat(), fillPaint)
            strokePaint.strokeWidth = 1.5f * density
            strokePaint.color = colDeckBezel
            canvas.drawLine(0f, deckTop, width.toFloat(), deckTop, strokePaint)
        }

        // Shoulder pills (LT/LB/RT/RB).
        val ltLabel = if (profile.triggerLockLt) "LT • LOCK" else "LT"
        val rtLabel = if (profile.triggerLockRt) "RT • LOCK" else "RT"
        val ltAccent = if (engine.isLtLatched) Color.rgb(251, 191, 36) else colAccent
        val rtAccent = if (engine.isRtLatched) Color.rgb(251, 191, 36) else colAccent
        drawPill(canvas, l.btnLt, ltLabel, engine.output.leftTrigger > 0, op, ltAccent)
        drawPill(canvas, l.btnLb, "LB", engine.isButtonPressed(XINPUT_LEFT_SHOULDER), op, colAccent)
        drawPill(canvas, l.btnRt, rtLabel, engine.output.rightTrigger > 0, op, rtAccent)
        drawPill(canvas, l.btnRb, "RB", engine.isButtonPressed(XINPUT_RIGHT_SHOULDER), op, colAccent)

        // Analog thumbsticks.
        drawStick(canvas, l.leftStick, engine.leftStickNormX, engine.leftStickNormY, engine.isControlPressed(VirtualControlId.LEFT_STICK), "L", op)
        drawStick(canvas, l.rightStick, engine.rightStickNormX, engine.rightStickNormY, engine.isControlPressed(VirtualControlId.RIGHT_STICK), "R", op)

        // 8-way D-pad.
        drawDpad(canvas, l.dpad, engine.dpadMask, op)

        // L3 / R3 stick-click buttons.
        drawCircleButton(canvas, l.btnL3, "L3", engine.isButtonPressed(XINPUT_LEFT_THUMB), op, colAccent)
        drawCircleButton(canvas, l.btnR3, "R3", engine.isButtonPressed(XINPUT_RIGHT_THUMB), op, colAccent)

        // Color-coded Xbox ABXY face buttons.
        drawCircleButton(canvas, l.btnY, "Y", engine.isButtonPressed(XINPUT_Y), op, colY)
        drawCircleButton(canvas, l.btnX, "X", engine.isButtonPressed(XINPUT_X), op, colX)
        drawCircleButton(canvas, l.btnB, "B", engine.isButtonPressed(XINPUT_B), op, colB)
        drawCircleButton(canvas, l.btnA, "A", engine.isButtonPressed(XINPUT_A), op, colA)

        // Center View / Xbox / Menu pills.
        drawPill(canvas, l.btnBack, "VIEW", engine.isButtonPressed(XINPUT_BACK), op, colAccent)
        drawPill(canvas, l.btnGuide, "X", engine.isButtonPressed(XINPUT_GUIDE), op, colA)
        drawPill(canvas, l.btnStart, "MENU", engine.isButtonPressed(XINPUT_START), op, colAccent)

        if (editLayoutMode) {
            drawEditBanner(canvas)
        }
    }

    private fun drawEditBanner(canvas: Canvas) {
        val bannerW = (340f * density).coerceAtMost(width * 0.92f)
        val bannerH = 50f * density
        val left = (width - bannerW) * 0.5f
        val top = 16f * density
        rectF.set(left, top, left + bannerW, top + bannerH)
        fillPaint.color = Color.argb(232, 12, 18, 28)
        canvas.drawRoundRect(rectF, 14f * density, 14f * density, fillPaint)
        strokePaint.strokeWidth = 1.6f * density
        strokePaint.color = Color.argb(220, 96, 165, 250)
        canvas.drawRoundRect(rectF, 14f * density, 14f * density, strokePaint)

        textPaint.textSize = 12f * density
        textPaint.color = Color.WHITE
        textPaint.textAlign = Paint.Align.LEFT
        val ty = top + bannerH * 0.5f - (textPaint.descent() + textPaint.ascent()) * 0.5f
        val label = if (draggingControl != null) "Dragging..." else "Drag controls"
        canvas.drawText(label, left + 14f * density, ty, textPaint)
        textPaint.textAlign = Paint.Align.CENTER

        val btnH = 34f * density
        val btnTop = top + (bannerH - btnH) * 0.5f
        val doneW = 72f * density
        val resetW = 100f * density
        editDoneBtnRect.set(left + bannerW - 10f * density - doneW, btnTop, left + bannerW - 10f * density, btnTop + btnH)
        editResetBtnRect.set(editDoneBtnRect.left - 8f * density - resetW, btnTop, editDoneBtnRect.left - 8f * density, btnTop + btnH)

        fillPaint.color = Color.argb(220, 51, 65, 85)
        canvas.drawRoundRect(editResetBtnRect, 9f * density, 9f * density, fillPaint)
        textPaint.textSize = 11f * density
        textPaint.color = Color.WHITE
        canvas.drawText("Reset", editResetBtnRect.centerX(), ty, textPaint)

        fillPaint.color = Color.rgb(59, 130, 246)
        canvas.drawRoundRect(editDoneBtnRect, 9f * density, 9f * density, fillPaint)
        canvas.drawText("Done", editDoneBtnRect.centerX(), ty, textPaint)
    }

    private fun alpha(base: Int, op: Float): Int =
        (base * op).roundToInt().coerceIn(0, 255)

    private fun withAlpha(rgb: Int, a: Int): Int =
        Color.argb(a, Color.red(rgb), Color.green(rgb), Color.blue(rgb))

    private fun drawStick(
        canvas: Canvas,
        stick: StickHit,
        normX: Float,
        normY: Float,
        pressed: Boolean,
        label: String,
        op: Float,
    ) {
        fillPaint.color = Color.argb(alpha(if (pressed) 135 else 95, op), 14, 20, 32)
        canvas.drawCircle(stick.cx, stick.cy, stick.outerRadius, fillPaint)

        strokePaint.strokeWidth = 2.0f * density
        strokePaint.color = if (pressed) withAlpha(colAccent, alpha(235, op)) else Color.argb(alpha(145, op), 226, 232, 240)
        canvas.drawCircle(stick.cx, stick.cy, stick.outerRadius, strokePaint)

        // Subtle crosshair ticks inside outer ring.
        strokePaint.strokeWidth = 1.2f * density
        strokePaint.color = Color.argb(alpha(65, op), 226, 232, 240)
        val inner = stick.outerRadius * 0.72f
        val outer = stick.outerRadius * 0.90f
        canvas.drawLine(stick.cx - outer, stick.cy, stick.cx - inner, stick.cy, strokePaint)
        canvas.drawLine(stick.cx + inner, stick.cy, stick.cx + outer, stick.cy, strokePaint)
        canvas.drawLine(stick.cx, stick.cy - outer, stick.cx, stick.cy - inner, strokePaint)
        canvas.drawLine(stick.cx, stick.cy + inner, stick.cx, stick.cy + outer, strokePaint)

        val knobX = stick.cx + normX * (stick.outerRadius - stick.knobRadius * 0.45f)
        val knobY = stick.cy + normY * (stick.outerRadius - stick.knobRadius * 0.45f)

        fillPaint.color = if (pressed) {
            withAlpha(colAccent, alpha(165, op))
        } else {
            Color.argb(alpha(150, op), 51, 65, 85)
        }
        canvas.drawCircle(knobX, knobY, stick.knobRadius, fillPaint)

        strokePaint.strokeWidth = 1.8f * density
        strokePaint.color = Color.argb(alpha(220, op), 248, 250, 252)
        canvas.drawCircle(knobX, knobY, stick.knobRadius, strokePaint)

        textPaint.textSize = stick.knobRadius * 0.72f
        textPaint.color = Color.argb(alpha(200, op), 226, 232, 240)
        val ty = knobY - (textPaint.descent() + textPaint.ascent()) * 0.5f
        canvas.drawText(label, knobX, ty, textPaint)
    }

    private fun drawDpad(canvas: Canvas, dpad: CircleHit, mask: Int, op: Float) {
        val r = dpad.radius
        val armW = r * 0.36f
        val armCorner = armW * 0.28f

        // Backing halo disc.
        fillPaint.color = Color.argb(alpha(78, op), 14, 20, 32)
        canvas.drawCircle(dpad.cx, dpad.cy, r, fillPaint)

        strokePaint.strokeWidth = 1.5f * density
        strokePaint.color = Color.argb(alpha(115, op), 226, 232, 240)
        canvas.drawCircle(dpad.cx, dpad.cy, r, strokePaint)

        // Base cross shape.
        fillPaint.color = Color.argb(alpha(155, op), 30, 41, 59)
        rectF.set(dpad.cx - armW, dpad.cy - r * 0.90f, dpad.cx + armW, dpad.cy + r * 0.90f)
        canvas.drawRoundRect(rectF, armCorner, armCorner, fillPaint)
        tempRectF.set(dpad.cx - r * 0.90f, dpad.cy - armW, dpad.cx + r * 0.90f, dpad.cy + armW)
        canvas.drawRoundRect(tempRectF, armCorner, armCorner, fillPaint)

        // Directional active highlights.
        fillPaint.color = withAlpha(colAccent, alpha(225, op))
        if ((mask and XINPUT_DPAD_UP) != 0) {
            tempRectF.set(dpad.cx - armW * 0.88f, dpad.cy - r * 0.86f, dpad.cx + armW * 0.88f, dpad.cy - r * 0.24f)
            canvas.drawRoundRect(tempRectF, armCorner, armCorner, fillPaint)
        }
        if ((mask and XINPUT_DPAD_DOWN) != 0) {
            tempRectF.set(dpad.cx - armW * 0.88f, dpad.cy + r * 0.24f, dpad.cx + armW * 0.88f, dpad.cy + r * 0.86f)
            canvas.drawRoundRect(tempRectF, armCorner, armCorner, fillPaint)
        }
        if ((mask and XINPUT_DPAD_LEFT) != 0) {
            tempRectF.set(dpad.cx - r * 0.86f, dpad.cy - armW * 0.88f, dpad.cx - r * 0.24f, dpad.cy + armW * 0.88f)
            canvas.drawRoundRect(tempRectF, armCorner, armCorner, fillPaint)
        }
        if ((mask and XINPUT_DPAD_RIGHT) != 0) {
            tempRectF.set(dpad.cx + r * 0.24f, dpad.cy - armW * 0.88f, dpad.cx + r * 0.86f, dpad.cy + armW * 0.88f)
            canvas.drawRoundRect(tempRectF, armCorner, armCorner, fillPaint)
        }

        // Direction glyphs.
        textPaint.textSize = r * 0.30f
        textPaint.color = Color.argb(alpha(225, op), 248, 250, 252)
        val halfFont = (textPaint.descent() + textPaint.ascent()) * 0.5f
        canvas.drawText("▲", dpad.cx, dpad.cy - r * 0.58f - halfFont, textPaint)
        canvas.drawText("▼", dpad.cx, dpad.cy + r * 0.58f - halfFont, textPaint)
        canvas.drawText("◀", dpad.cx - r * 0.58f, dpad.cy - halfFont, textPaint)
        canvas.drawText("▶", dpad.cx + r * 0.58f, dpad.cy - halfFont, textPaint)
    }

    private fun drawCircleButton(
        canvas: Canvas,
        btn: CircleHit,
        label: String,
        pressed: Boolean,
        op: Float,
        accentRgb: Int,
    ) {
        if (pressed) {
            fillPaint.color = withAlpha(accentRgb, alpha(95, op))
            canvas.drawCircle(btn.cx, btn.cy, btn.radius * 1.18f, fillPaint)
        }
        fillPaint.color = if (pressed) {
            withAlpha(accentRgb, alpha(225, op))
        } else {
            Color.argb(alpha(130, op), 14, 20, 32)
        }
        canvas.drawCircle(btn.cx, btn.cy, btn.radius, fillPaint)

        strokePaint.strokeWidth = 2.0f * density
        strokePaint.color = withAlpha(accentRgb, alpha(if (pressed) 255 else 210, op))
        canvas.drawCircle(btn.cx, btn.cy, btn.radius, strokePaint)

        textPaint.textSize = btn.radius * if (label.length >= 2) 0.72f else 0.92f
        textPaint.color = if (pressed) {
            Color.argb(alpha(255, op), 255, 255, 255)
        } else {
            withAlpha(accentRgb, alpha(245, op))
        }
        val ty = btn.cy - (textPaint.descent() + textPaint.ascent()) * 0.5f
        canvas.drawText(label, btn.cx, ty, textPaint)
    }

    private fun drawPill(
        canvas: Canvas,
        pill: PillHit,
        label: String,
        pressed: Boolean,
        op: Float,
        accentRgb: Int,
    ) {
        val corner = pill.height * 0.45f
        rectF.set(pill.left, pill.top, pill.right, pill.bottom)
        fillPaint.color = if (pressed) {
            withAlpha(accentRgb, alpha(210, op))
        } else {
            Color.argb(alpha(122, op), 14, 20, 32)
        }
        canvas.drawRoundRect(rectF, corner, corner, fillPaint)

        strokePaint.strokeWidth = 1.6f * density
        strokePaint.color = if (pressed) {
            withAlpha(accentRgb, alpha(255, op))
        } else {
            Color.argb(alpha(150, op), 226, 232, 240)
        }
        canvas.drawRoundRect(rectF, corner, corner, strokePaint)

        textPaint.textSize = pill.height * 0.44f
        textPaint.color = Color.argb(alpha(240, op), 248, 250, 252)
        val ty = pill.cy - (textPaint.descent() + textPaint.ascent()) * 0.5f
        canvas.drawText(label, pill.cx, ty, textPaint)
    }
}
