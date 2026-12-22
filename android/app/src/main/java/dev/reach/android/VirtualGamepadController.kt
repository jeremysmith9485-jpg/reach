package dev.reach.android

import kotlin.math.abs
import kotlin.math.atan2
import kotlin.math.hypot
import kotlin.math.max
import kotlin.math.min
import kotlin.math.roundToInt

// XInput / ViGEmBus button bitmask constants (shared with GamepadHelper.kt & Rust core).
const val XINPUT_DPAD_UP = 0x0001
const val XINPUT_DPAD_DOWN = 0x0002
const val XINPUT_DPAD_LEFT = 0x0004
const val XINPUT_DPAD_RIGHT = 0x0008
const val XINPUT_START = 0x0010
const val XINPUT_BACK = 0x0020
const val XINPUT_LEFT_THUMB = 0x0040
const val XINPUT_RIGHT_THUMB = 0x0080
const val XINPUT_LEFT_SHOULDER = 0x0100
const val XINPUT_RIGHT_SHOULDER = 0x0200
const val XINPUT_GUIDE = 0x0400
const val XINPUT_A = 0x1000
const val XINPUT_B = 0x2000
const val XINPUT_X = 0x4000
const val XINPUT_Y = 0x8000

const val VIRTUAL_PAD_NAME = "Reach Virtual Xbox 360 Controller"

data class VirtualGamepadOutput(
    val buttons: Int = 0,
    val leftTrigger: Int = 0,
    val rightTrigger: Int = 0,
    val thumbLx: Int = 0,
    val thumbLy: Int = 0,
    val thumbRx: Int = 0,
    val thumbRy: Int = 0,
) {
    val isNeutral: Boolean
        get() = buttons == 0 &&
            leftTrigger == 0 &&
            rightTrigger == 0 &&
            thumbLx == 0 &&
            thumbLy == 0 &&
            thumbRx == 0 &&
            thumbRy == 0
}

enum class VirtualControlId {
    LEFT_STICK,
    RIGHT_STICK,
    DPAD,
    BTN_A,
    BTN_B,
    BTN_X,
    BTN_Y,
    BTN_LB,
    BTN_RB,
    BTN_LT,
    BTN_RT,
    BTN_L3,
    BTN_R3,
    BTN_BACK,
    BTN_GUIDE,
    BTN_START,
}

data class CircleHit(
    val id: VirtualControlId,
    val cx: Float,
    val cy: Float,
    val radius: Float,
) {
    fun contains(x: Float, y: Float, slop: Float = 0f): Boolean =
        hypot(x - cx, y - cy) <= radius + slop
}

data class PillHit(
    val id: VirtualControlId,
    val left: Float,
    val top: Float,
    val right: Float,
    val bottom: Float,
) {
    val width: Float get() = right - left
    val height: Float get() = bottom - top
    val cx: Float get() = (left + right) * 0.5f
    val cy: Float get() = (top + bottom) * 0.5f

    fun contains(x: Float, y: Float, slop: Float = 0f): Boolean =
        x >= left - slop && x <= right + slop && y >= top - slop && y <= bottom + slop
}

data class StickHit(
    val id: VirtualControlId,
    val cx: Float,
    val cy: Float,
    val outerRadius: Float,
    val knobRadius: Float,
) {
    fun contains(x: Float, y: Float, slop: Float = 0f): Boolean =
        hypot(x - cx, y - cy) <= outerRadius + slop
}

data class VirtualGamepadLayout(
    val width: Float,
    val height: Float,
    val scale: Float,
    val leftStick: StickHit,
    val rightStick: StickHit,
    val dpad: CircleHit,
    val btnA: CircleHit,
    val btnB: CircleHit,
    val btnX: CircleHit,
    val btnY: CircleHit,
    val btnL3: CircleHit,
    val btnR3: CircleHit,
    val btnLt: PillHit,
    val btnLb: PillHit,
    val btnRt: PillHit,
    val btnRb: PillHit,
    val btnBack: PillHit,
    val btnGuide: PillHit,
    val btnStart: PillHit,
) {
    fun allButtons(): List<CircleHit> = listOf(btnA, btnB, btnX, btnY, btnL3, btnR3)
    fun allPills(): List<PillHit> = listOf(btnLt, btnLb, btnRt, btnRb, btnBack, btnGuide, btnStart)
}

/**
 * Pure-Kotlin responsive layout calculator for the Xbox-style touch overlay.
 *
 * Keeps shoulder buttons clear of the floating top toolbar in landscape, reserves the top half of
 * the viewport in portrait, and guarantees non-overlapping hitboxes across phone and tablet
 * aspect ratios for scales `0.70f..1.40f`.
 */
fun computeVirtualGamepadLayout(
    width: Float,
    height: Float,
    density: Float,
    scale: Float,
): VirtualGamepadLayout {
    val w = max(width, 320f)
    val h = max(height, 320f)
    val d = max(density, 1f)
    val s = scale.coerceIn(0.70f, 1.40f)
    val isLandscape = w >= h

    if (isLandscape) {
        val marginX = max(14f * d, w * 0.022f)
        val marginBottom = max(14f * d, h * 0.032f)
        val topMinY = max(64f * d, h * 0.14f)

        val maxUByWidth = (w - 2f * marginX) / 24.6f
        val maxUByHeight = (h - topMinY - marginBottom) / (2f * 0.90f + 0.34f + 0.30f + 2f * 2.28f + 0.28f + 2f * 0.62f)
        val baseU = min(w * 0.032f, h * 0.068f)
        val u = (baseU * s).coerceIn(10f, min(maxUByWidth, maxUByHeight))

        val outerR = 1.95f * u
        val knobR = 0.84f * u
        val dpadR = 1.75f * u
        val btnR = 0.72f * u
        val diamondOffset = 1.56f * u
        val faceOuterR = diamondOffset + btnR
        val clickR = 0.62f * u

        val pillW = 3.20f * u
        val pillH = 0.90f * u
        val pillGap = 0.34f * u

        // Shoulders sit below the floating top toolbar.
        val ltTop = topMinY
        val lbTop = ltTop + pillH + pillGap

        val btnLt = PillHit(
            id = VirtualControlId.BTN_LT,
            left = marginX,
            top = ltTop,
            right = marginX + pillW,
            bottom = ltTop + pillH,
        )
        val btnLb = PillHit(
            id = VirtualControlId.BTN_LB,
            left = marginX,
            top = lbTop,
            right = marginX + pillW,
            bottom = lbTop + pillH,
        )
        val btnRt = PillHit(
            id = VirtualControlId.BTN_RT,
            left = w - marginX - pillW,
            top = ltTop,
            right = w - marginX,
            bottom = ltTop + pillH,
        )
        val btnRb = PillHit(
            id = VirtualControlId.BTN_RB,
            left = w - marginX - pillW,
            top = lbTop,
            right = w - marginX,
            bottom = lbTop + pillH,
        )

        // Left cluster: Left Stick (outer mid-left), D-Pad (inner lower-left), L3 below Left Stick.
        val stickLeftX = marginX + outerR + 0.10f * u
        val l3Cy = h - marginBottom - clickR
        val stickMidY = l3Cy - clickR - 0.28f * u - max(outerR, faceOuterR)
        val dpadCx = stickLeftX + outerR + dpadR + 0.48f * u
        val dpadCy = h - marginBottom - dpadR - 0.10f * u

        val leftStick = StickHit(
            id = VirtualControlId.LEFT_STICK,
            cx = stickLeftX,
            cy = stickMidY,
            outerRadius = outerR,
            knobRadius = knobR,
        )
        val dpad = CircleHit(
            id = VirtualControlId.DPAD,
            cx = dpadCx,
            cy = dpadCy,
            radius = dpadR,
        )
        val btnL3 = CircleHit(
            id = VirtualControlId.BTN_L3,
            cx = stickLeftX,
            cy = l3Cy,
            radius = clickR,
        )

        // Right cluster: ABXY diamond (outer mid-right), Right Stick (inner lower-right), R3 below ABXY.
        val faceCx = w - marginX - faceOuterR - 0.10f * u
        val faceCy = stickMidY
        val rightStickCx = faceCx - faceOuterR - outerR - 0.48f * u
        val rightStickCy = h - marginBottom - outerR - 0.10f * u

        val btnY = CircleHit(VirtualControlId.BTN_Y, faceCx, faceCy - diamondOffset, btnR)
        val btnA = CircleHit(VirtualControlId.BTN_A, faceCx, faceCy + diamondOffset, btnR)
        val btnX = CircleHit(VirtualControlId.BTN_X, faceCx - diamondOffset, faceCy, btnR)
        val btnB = CircleHit(VirtualControlId.BTN_B, faceCx + diamondOffset, faceCy, btnR)

        val rightStick = StickHit(
            id = VirtualControlId.RIGHT_STICK,
            cx = rightStickCx,
            cy = rightStickCy,
            outerRadius = outerR,
            knobRadius = knobR,
        )
        val btnR3 = CircleHit(
            id = VirtualControlId.BTN_R3,
            cx = faceCx,
            cy = l3Cy,
            radius = clickR,
        )

        // Center bottom menu pills (View / Xbox Guide / Menu).
        val menuH = 0.78f * u
        val menuW = 1.65f * u
        val guideW = 1.25f * u
        val menuGap = 0.36f * u
        val menuTop = h - marginBottom - menuH
        val centerX = w * 0.5f

        val btnGuide = PillHit(
            id = VirtualControlId.BTN_GUIDE,
            left = centerX - guideW * 0.5f,
            top = menuTop,
            right = centerX + guideW * 0.5f,
            bottom = menuTop + menuH,
        )
        val btnBack = PillHit(
            id = VirtualControlId.BTN_BACK,
            left = btnGuide.left - menuGap - menuW,
            top = menuTop,
            right = btnGuide.left - menuGap,
            bottom = menuTop + menuH,
        )
        val btnStart = PillHit(
            id = VirtualControlId.BTN_START,
            left = btnGuide.right + menuGap,
            top = menuTop,
            right = btnGuide.right + menuGap + menuW,
            bottom = menuTop + menuH,
        )

        return VirtualGamepadLayout(
            width = w,
            height = h,
            scale = s,
            leftStick = leftStick,
            rightStick = rightStick,
            dpad = dpad,
            btnA = btnA,
            btnB = btnB,
            btnX = btnX,
            btnY = btnY,
            btnL3 = btnL3,
            btnR3 = btnR3,
            btnLt = btnLt,
            btnLb = btnLb,
            btnRt = btnRt,
            btnRb = btnRb,
            btnBack = btnBack,
            btnGuide = btnGuide,
            btnStart = btnStart,
        )
    }

    // Portrait layout: keep all touch controls inside the lower ~50% so the stream stays clear above.
    val marginX = max(12f * d, w * 0.03f)
    val marginBottom = max(14f * d, h * 0.025f)
    val regionTop = h * 0.50f
    val regionH = h - regionTop - marginBottom

    val maxUByWidth = (w - 2f * marginX) / 13.5f
    val maxUByHeight = regionH / 11.4f
    val baseU = min(w * 0.068f, regionH * 0.072f)
    val u = (baseU * s).coerceIn(10f, min(maxUByWidth, maxUByHeight))

    val outerR = 1.85f * u
    val knobR = 0.80f * u
    val dpadR = 1.68f * u
    val btnR = 0.68f * u
    val diamondOffset = 1.48f * u
    val faceOuterR = diamondOffset + btnR
    val clickR = 0.58f * u

    val pillW = 2.45f * u
    val pillH = 0.88f * u
    val pillGap = 0.28f * u

    val shoulderTop = regionTop + 0.20f * u
    val btnLt = PillHit(VirtualControlId.BTN_LT, marginX, shoulderTop, marginX + pillW, shoulderTop + pillH)
    val btnLb = PillHit(VirtualControlId.BTN_LB, btnLt.right + pillGap, shoulderTop, btnLt.right + pillGap + pillW, shoulderTop + pillH)
    val btnRt = PillHit(VirtualControlId.BTN_RT, w - marginX - pillW, shoulderTop, w - marginX, shoulderTop + pillH)
    val btnRb = PillHit(VirtualControlId.BTN_RB, btnRt.left - pillGap - pillW, shoulderTop, btnRt.left - pillGap, shoulderTop + pillH)

    val row1Y = shoulderTop + pillH + 0.55f * u + max(outerR, faceOuterR)
    val menuH = 0.82f * u
    val menuTop = h - marginBottom - menuH
    val row2Y = min(menuTop - 0.55f * u - max(outerR, dpadR), row1Y + max(outerR, faceOuterR) + max(outerR, dpadR) + 0.55f * u)

    val leftColCx = marginX + max(outerR, dpadR) + 0.08f * u
    val rightColCx = w - marginX - max(faceOuterR, outerR) - 0.08f * u

    val leftStick = StickHit(VirtualControlId.LEFT_STICK, leftColCx, row1Y, outerR, knobR)
    val dpad = CircleHit(VirtualControlId.DPAD, leftColCx, row2Y, dpadR)

    val btnY = CircleHit(VirtualControlId.BTN_Y, rightColCx, row1Y - diamondOffset, btnR)
    val btnA = CircleHit(VirtualControlId.BTN_A, rightColCx, row1Y + diamondOffset, btnR)
    val btnX = CircleHit(VirtualControlId.BTN_X, rightColCx - diamondOffset, row1Y, btnR)
    val btnB = CircleHit(VirtualControlId.BTN_B, rightColCx + diamondOffset, row1Y, btnR)
    val rightStick = StickHit(VirtualControlId.RIGHT_STICK, rightColCx, row2Y, outerR, knobR)

    val centerX = w * 0.5f
    val btnL3 = CircleHit(VirtualControlId.BTN_L3, centerX - clickR - 0.35f * u, row2Y - clickR - 0.25f * u, clickR)
    val btnR3 = CircleHit(VirtualControlId.BTN_R3, centerX + clickR + 0.35f * u, row2Y - clickR - 0.25f * u, clickR)

    val menuW = 2.0f * u
    val guideW = 1.4f * u
    val menuGap = 0.42f * u
    val btnGuide = PillHit(VirtualControlId.BTN_GUIDE, centerX - guideW * 0.5f, menuTop, centerX + guideW * 0.5f, menuTop + menuH)
    val btnBack = PillHit(VirtualControlId.BTN_BACK, btnGuide.left - menuGap - menuW, menuTop, btnGuide.left - menuGap, menuTop + menuH)
    val btnStart = PillHit(VirtualControlId.BTN_START, btnGuide.right + menuGap, menuTop, btnGuide.right + menuGap + menuW, menuTop + menuH)

    return VirtualGamepadLayout(
        width = w,
        height = h,
        scale = s,
        leftStick = leftStick,
        rightStick = rightStick,
        dpad = dpad,
        btnA = btnA,
        btnB = btnB,
        btnX = btnX,
        btnY = btnY,
        btnL3 = btnL3,
        btnR3 = btnR3,
        btnLt = btnLt,
        btnLb = btnLb,
        btnRt = btnRt,
        btnRb = btnRb,
        btnBack = btnBack,
        btnGuide = btnGuide,
        btnStart = btnStart,
    )
}

private fun shiftCircle(c: CircleHit, dx: Float, dy: Float, w: Float, h: Float): CircleHit {
    val nx = (c.cx + dx).coerceIn(c.radius, max(c.radius, w - c.radius))
    val ny = (c.cy + dy).coerceIn(c.radius, max(c.radius, h - c.radius))
    return c.copy(cx = nx, cy = ny)
}

private fun shiftStick(s: StickHit, dx: Float, dy: Float, w: Float, h: Float): StickHit {
    val nx = (s.cx + dx).coerceIn(s.outerRadius, max(s.outerRadius, w - s.outerRadius))
    val ny = (s.cy + dy).coerceIn(s.outerRadius, max(s.outerRadius, h - s.outerRadius))
    return s.copy(cx = nx, cy = ny)
}

private fun shiftPill(p: PillHit, dx: Float, dy: Float, w: Float, h: Float): PillHit {
    val pw = p.width
    val ph = p.height
    val nl = (p.left + dx).coerceIn(0f, max(0f, w - pw))
    val nt = (p.top + dy).coerceIn(0f, max(0f, h - ph))
    return p.copy(left = nl, top = nt, right = nl + pw, bottom = nt + ph)
}

/**
 * Applies a [TouchControllerProfile]'s cluster swaps and per-control normalized offsets on top
 * of a responsive base layout while keeping every hitbox strictly inside viewport bounds.
 */
fun applyProfileToLayout(
    base: VirtualGamepadLayout,
    profile: TouchControllerProfile,
): VirtualGamepadLayout {
    val w = base.width
    val h = base.height
    var leftStick = base.leftStick
    var dpad = base.dpad
    if (profile.swapLeftStickAndDpad) {
        leftStick = shiftStick(base.leftStick, base.dpad.cx - base.leftStick.cx, base.dpad.cy - base.leftStick.cy, w, h)
        dpad = shiftCircle(base.dpad, base.leftStick.cx - base.dpad.cx, base.leftStick.cy - base.dpad.cy, w, h)
    }

    var rightStick = base.rightStick
    var btnA = base.btnA
    var btnB = base.btnB
    var btnX = base.btnX
    var btnY = base.btnY
    val faceCenterX = (base.btnA.cx + base.btnB.cx + base.btnX.cx + base.btnY.cx) * 0.25f
    val faceCenterY = (base.btnA.cy + base.btnB.cy + base.btnX.cy + base.btnY.cy) * 0.25f
    if (profile.swapRightStickAndFaceButtons) {
        val toFaceDx = faceCenterX - base.rightStick.cx
        val toFaceDy = faceCenterY - base.rightStick.cy
        rightStick = shiftStick(base.rightStick, toFaceDx, toFaceDy, w, h)
        val toStickDx = base.rightStick.cx - faceCenterX
        val toStickDy = base.rightStick.cy - faceCenterY
        btnA = shiftCircle(base.btnA, toStickDx, toStickDy, w, h)
        btnB = shiftCircle(base.btnB, toStickDx, toStickDy, w, h)
        btnX = shiftCircle(base.btnX, toStickDx, toStickDy, w, h)
        btnY = shiftCircle(base.btnY, toStickDx, toStickDy, w, h)
    }

    fun offPx(id: VirtualControlId): Pair<Float, Float> {
        val off = profile.controlOffsets[id]?.clamped() ?: return 0f to 0f
        return (off.dxNorm * w) to (off.dyNorm * h)
    }

    val (lsDx, lsDy) = offPx(VirtualControlId.LEFT_STICK)
    leftStick = shiftStick(leftStick, lsDx, lsDy, w, h)

    val (rsDx, rsDy) = offPx(VirtualControlId.RIGHT_STICK)
    rightStick = shiftStick(rightStick, rsDx, rsDy, w, h)

    val (dpDx, dpDy) = offPx(VirtualControlId.DPAD)
    dpad = shiftCircle(dpad, dpDx, dpDy, w, h)

    // Move the ABXY diamond as a single cohesive cluster when any face button offset is set.
    val faceOff = profile.controlOffsets[VirtualControlId.BTN_A]
        ?: profile.controlOffsets[VirtualControlId.BTN_B]
        ?: profile.controlOffsets[VirtualControlId.BTN_X]
        ?: profile.controlOffsets[VirtualControlId.BTN_Y]
    if (faceOff != null && !faceOff.isZero) {
        val fDx = faceOff.clamped().dxNorm * w
        val fDy = faceOff.clamped().dyNorm * h
        btnA = shiftCircle(btnA, fDx, fDy, w, h)
        btnB = shiftCircle(btnB, fDx, fDy, w, h)
        btnX = shiftCircle(btnX, fDx, fDy, w, h)
        btnY = shiftCircle(btnY, fDx, fDy, w, h)
    }

    val (l3Dx, l3Dy) = offPx(VirtualControlId.BTN_L3)
    val btnL3 = shiftCircle(base.btnL3, l3Dx, l3Dy, w, h)
    val (r3Dx, r3Dy) = offPx(VirtualControlId.BTN_R3)
    val btnR3 = shiftCircle(base.btnR3, r3Dx, r3Dy, w, h)

    val (ltDx, ltDy) = offPx(VirtualControlId.BTN_LT)
    val btnLt = shiftPill(base.btnLt, ltDx, ltDy, w, h)
    val (lbDx, lbDy) = offPx(VirtualControlId.BTN_LB)
    val btnLb = shiftPill(base.btnLb, lbDx, lbDy, w, h)
    val (rtDx, rtDy) = offPx(VirtualControlId.BTN_RT)
    val btnRt = shiftPill(base.btnRt, rtDx, rtDy, w, h)
    val (rbDx, rbDy) = offPx(VirtualControlId.BTN_RB)
    val btnRb = shiftPill(base.btnRb, rbDx, rbDy, w, h)
    val (bkDx, bkDy) = offPx(VirtualControlId.BTN_BACK)
    val btnBack = shiftPill(base.btnBack, bkDx, bkDy, w, h)
    val (gdDx, gdDy) = offPx(VirtualControlId.BTN_GUIDE)
    val btnGuide = shiftPill(base.btnGuide, gdDx, gdDy, w, h)
    val (stDx, stDy) = offPx(VirtualControlId.BTN_START)
    val btnStart = shiftPill(base.btnStart, stDx, stDy, w, h)

    return base.copy(
        leftStick = leftStick,
        rightStick = rightStick,
        dpad = dpad,
        btnA = btnA,
        btnB = btnB,
        btnX = btnX,
        btnY = btnY,
        btnL3 = btnL3,
        btnR3 = btnR3,
        btnLt = btnLt,
        btnLb = btnLb,
        btnRt = btnRt,
        btnRb = btnRb,
        btnBack = btnBack,
        btnGuide = btnGuide,
        btnStart = btnStart,
    )
}

/**
 * Pure-Kotlin multi-touch state machine backing [VirtualGamepadOverlayView].
 *
 * Tracks concurrent pointers independently (e.g. moving both sticks while holding RT and tapping A),
 * supports smooth thumb-rolling between ABXY face buttons, 8-way D-pad directions, circular stick
 * clamping with deadzone rescaling, and XInput Y-axis inversion (up = +32767).
 */
class VirtualGamepadEngine {
    companion object {
        const val STICK_DEADZONE = 0.08f
        const val DPAD_DEADZONE_RATIO = 0.22f
    }

    private data class ActiveTouch(
        var controlId: VirtualControlId,
        var x: Float,
        var y: Float,
    )

    var layout: VirtualGamepadLayout? = null
        private set

    var stickDeadzone: Float = STICK_DEADZONE
        set(value) {
            field = value.coerceIn(0.02f, 0.30f)
        }

    var triggerLockLt: Boolean = false
        set(value) {
            if (field != value) {
                field = value
                if (!value) isLtLatched = false
                layout?.let { recomputeOutput(it) }
            }
        }

    var triggerLockRt: Boolean = false
        set(value) {
            if (field != value) {
                field = value
                if (!value) isRtLatched = false
                layout?.let { recomputeOutput(it) }
            }
        }

    var isLtLatched: Boolean = false
        private set
    var isRtLatched: Boolean = false
        private set

    private val activeTouches = LinkedHashMap<Int, ActiveTouch>()

    var leftStickNormX: Float = 0f
        private set
    var leftStickNormY: Float = 0f
        private set
    var rightStickNormX: Float = 0f
        private set
    var rightStickNormY: Float = 0f
        private set
    var dpadMask: Int = 0
        private set
    var output: VirtualGamepadOutput = VirtualGamepadOutput()
        private set

    /** True when the last touch event transitioned a digital button or trigger from up to down. */
    var lastEventTriggeredPress: Boolean = false
        private set

    fun updateLayout(newLayout: VirtualGamepadLayout) {
        layout = newLayout
    }

    fun isButtonPressed(mask: Int): Boolean = (output.buttons and mask) != 0

    fun isControlPressed(id: VirtualControlId): Boolean =
        activeTouches.values.any { it.controlId == id }

    fun onPointerDown(pointerId: Int, x: Float, y: Float): Boolean {
        lastEventTriggeredPress = false
        val l = layout ?: return false
        val hit = hitTest(l, x, y) ?: return false
        val prevButtons = output.buttons
        val prevLt = output.leftTrigger
        val prevRt = output.rightTrigger
        if (hit == VirtualControlId.BTN_LT && triggerLockLt) {
            isLtLatched = !isLtLatched
        } else if (hit == VirtualControlId.BTN_RT && triggerLockRt) {
            isRtLatched = !isRtLatched
        }
        activeTouches[pointerId] = ActiveTouch(hit, x, y)
        recomputeOutput(l)
        lastEventTriggeredPress = hasNewDigitalPress(prevButtons, prevLt, prevRt, output)
        return true
    }

    fun onPointerMove(pointerId: Int, x: Float, y: Float): Boolean {
        lastEventTriggeredPress = false
        val l = layout ?: return false
        val touch = activeTouches[pointerId] ?: return false
        val prevButtons = output.buttons
        val prevLt = output.leftTrigger
        val prevRt = output.rightTrigger

        touch.x = x
        touch.y = y

        // Smooth thumb-roll across face buttons (A/B/X/Y).
        if (touch.controlId.isFaceButton()) {
            val rolled = hitTestFaceButton(l, x, y, slopFactor = 1.15f)
            if (rolled != null) {
                touch.controlId = rolled
            }
        }

        recomputeOutput(l)
        lastEventTriggeredPress = hasNewDigitalPress(prevButtons, prevLt, prevRt, output)
        return true
    }

    fun onPointerUp(pointerId: Int): Boolean {
        lastEventTriggeredPress = false
        val l = layout
        val removed = activeTouches.remove(pointerId) != null
        if (!removed) return false
        if (l != null) {
            recomputeOutput(l)
        } else {
            resetAll()
        }
        return true
    }

    fun resetAll(): VirtualGamepadOutput {
        lastEventTriggeredPress = false
        activeTouches.clear()
        isLtLatched = false
        isRtLatched = false
        leftStickNormX = 0f
        leftStickNormY = 0f
        rightStickNormX = 0f
        rightStickNormY = 0f
        dpadMask = 0
        output = VirtualGamepadOutput()
        return output
    }

    private fun recomputeOutput(l: VirtualGamepadLayout) {
        var buttons = 0
        var lt = if (triggerLockLt && isLtLatched) 255 else 0
        var rt = if (triggerLockRt && isRtLatched) 255 else 0
        var lsX = 0f
        var lsY = 0f
        var rsX = 0f
        var rsY = 0f
        var nextDpad = 0

        for (t in activeTouches.values) {
            when (t.controlId) {
                VirtualControlId.LEFT_STICK -> {
                    val (nx, ny) = computeStickVector(l.leftStick, t.x, t.y)
                    lsX = nx
                    lsY = ny
                }
                VirtualControlId.RIGHT_STICK -> {
                    val (nx, ny) = computeStickVector(l.rightStick, t.x, t.y)
                    rsX = nx
                    rsY = ny
                }
                VirtualControlId.DPAD -> {
                    nextDpad = nextDpad or computeDpadMask(l.dpad, t.x, t.y)
                }
                VirtualControlId.BTN_A -> buttons = buttons or XINPUT_A
                VirtualControlId.BTN_B -> buttons = buttons or XINPUT_B
                VirtualControlId.BTN_X -> buttons = buttons or XINPUT_X
                VirtualControlId.BTN_Y -> buttons = buttons or XINPUT_Y
                VirtualControlId.BTN_LB -> buttons = buttons or XINPUT_LEFT_SHOULDER
                VirtualControlId.BTN_RB -> buttons = buttons or XINPUT_RIGHT_SHOULDER
                VirtualControlId.BTN_LT -> if (!triggerLockLt) lt = 255
                VirtualControlId.BTN_RT -> if (!triggerLockRt) rt = 255
                VirtualControlId.BTN_L3 -> buttons = buttons or XINPUT_LEFT_THUMB
                VirtualControlId.BTN_R3 -> buttons = buttons or XINPUT_RIGHT_THUMB
                VirtualControlId.BTN_BACK -> buttons = buttons or XINPUT_BACK
                VirtualControlId.BTN_GUIDE -> buttons = buttons or XINPUT_GUIDE
                VirtualControlId.BTN_START -> buttons = buttons or XINPUT_START
            }
        }

        buttons = buttons or nextDpad
        leftStickNormX = lsX
        leftStickNormY = lsY
        rightStickNormX = rsX
        rightStickNormY = rsY
        dpadMask = nextDpad

        output = VirtualGamepadOutput(
            buttons = buttons,
            leftTrigger = lt,
            rightTrigger = rt,
            thumbLx = floatToStick(lsX, invert = false),
            thumbLy = floatToStick(lsY, invert = true),
            thumbRx = floatToStick(rsX, invert = false),
            thumbRy = floatToStick(rsY, invert = true),
        )
    }

    private fun computeStickVector(stick: StickHit, x: Float, y: Float): Pair<Float, Float> {
        val maxDist = max(stick.outerRadius, 1f)
        val dx = x - stick.cx
        val dy = y - stick.cy
        val dist = hypot(dx, dy)
        if (dist <= 0.001f) return 0f to 0f
        val rawMag = (dist / maxDist).coerceIn(0f, 1f)
        val dz = stickDeadzone.coerceIn(0.02f, 0.30f)
        if (rawMag < dz) return 0f to 0f
        val rescaled = ((rawMag - dz) / (1f - dz)).coerceIn(0f, 1f)
        val nx = (dx / dist) * rescaled
        val ny = (dy / dist) * rescaled
        return nx to ny
    }

    private fun computeDpadMask(dpad: CircleHit, x: Float, y: Float): Int {
        val dx = x - dpad.cx
        val dy = y - dpad.cy
        val dist = hypot(dx, dy)
        if (dist < dpad.radius * DPAD_DEADZONE_RATIO) {
            return 0
        }
        // atan2: 0 = right, +pi/2 = down, -pi/2 = up, +-pi = left.
        val deg = Math.toDegrees(atan2(dy.toDouble(), dx.toDouble()))
        return when {
            deg in -22.5..22.5 -> XINPUT_DPAD_RIGHT
            deg > 22.5 && deg <= 67.5 -> XINPUT_DPAD_RIGHT or XINPUT_DPAD_DOWN
            deg > 67.5 && deg <= 112.5 -> XINPUT_DPAD_DOWN
            deg > 112.5 && deg <= 157.5 -> XINPUT_DPAD_LEFT or XINPUT_DPAD_DOWN
            deg < -22.5 && deg >= -67.5 -> XINPUT_DPAD_RIGHT or XINPUT_DPAD_UP
            deg < -67.5 && deg >= -112.5 -> XINPUT_DPAD_UP
            deg < -112.5 && deg >= -157.5 -> XINPUT_DPAD_LEFT or XINPUT_DPAD_UP
            else -> XINPUT_DPAD_LEFT
        }
    }

    fun hitTestControl(x: Float, y: Float): VirtualControlId? {
        val l = layout ?: return null
        return hitTest(l, x, y)
    }

    private fun hitTest(l: VirtualGamepadLayout, x: Float, y: Float): VirtualControlId? {
        // Face buttons first (tight hitboxes with modest slop so ABXY feels crisp).
        hitTestFaceButton(l, x, y, slopFactor = 1.12f)?.let { return it }

        // Menu & shoulder pills.
        for (pill in l.allPills()) {
            val slop = pill.height * 0.14f
            if (pill.contains(x, y, slop)) return pill.id
        }

        // L3 / R3 thumb-click circles.
        if (l.btnL3.contains(x, y, l.btnL3.radius * 0.18f)) return l.btnL3.id
        if (l.btnR3.contains(x, y, l.btnR3.radius * 0.18f)) return l.btnR3.id

        // Analog sticks and D-pad.
        if (l.leftStick.contains(x, y, l.leftStick.outerRadius * 0.12f)) return l.leftStick.id
        if (l.rightStick.contains(x, y, l.rightStick.outerRadius * 0.12f)) return l.rightStick.id
        if (l.dpad.contains(x, y, l.dpad.radius * 0.14f)) return l.dpad.id

        return null
    }

    private fun hitTestFaceButton(
        l: VirtualGamepadLayout,
        x: Float,
        y: Float,
        slopFactor: Float,
    ): VirtualControlId? {
        var best: CircleHit? = null
        var bestDist = Float.MAX_VALUE
        for (btn in listOf(l.btnA, l.btnB, l.btnX, l.btnY)) {
            val dist = hypot(x - btn.cx, y - btn.cy)
            if (dist <= btn.radius * slopFactor && dist < bestDist) {
                bestDist = dist
                best = btn
            }
        }
        return best?.id
    }

    private fun VirtualControlId.isFaceButton(): Boolean =
        this == VirtualControlId.BTN_A ||
            this == VirtualControlId.BTN_B ||
            this == VirtualControlId.BTN_X ||
            this == VirtualControlId.BTN_Y

    private fun hasNewDigitalPress(
        prevButtons: Int,
        prevLt: Int,
        prevRt: Int,
        next: VirtualGamepadOutput,
    ): Boolean {
        val newlyPressedBits = next.buttons and prevButtons.inv()
        val newLt = next.leftTrigger > 0 && prevLt == 0
        val newRt = next.rightTrigger > 0 && prevRt == 0
        return newlyPressedBits != 0 || newLt || newRt
    }

    private fun floatToStick(v: Float, invert: Boolean): Int {
        val signed = (if (invert) -v else v).coerceIn(-1f, 1f)
        return if (signed >= 0f) {
            (signed * 32767f).roundToInt().coerceIn(0, 32767)
        } else {
            (signed * 32768f).roundToInt().coerceIn(-32768, 0)
        }
    }
}
