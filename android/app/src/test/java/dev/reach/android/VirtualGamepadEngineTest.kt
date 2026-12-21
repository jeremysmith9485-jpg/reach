package dev.reach.android

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import kotlin.math.hypot

class VirtualGamepadEngineTest {
    private data class ScreenSpec(val name: String, val w: Float, val h: Float, val density: Float)

    private val screens = listOf(
        ScreenSpec("phone_landscape", 2400f, 1080f, 2.75f),
        ScreenSpec("tablet_landscape", 2560f, 1600f, 2.0f),
        ScreenSpec("phone_portrait", 1080f, 2400f, 2.75f),
    )

    private fun rectsOverlap(a: PillHit, b: PillHit): Boolean =
        a.left < b.right && a.right > b.left && a.top < b.bottom && a.bottom > b.top

    private fun circleOverlapsCircle(
        x1: Float,
        y1: Float,
        r1: Float,
        x2: Float,
        y2: Float,
        r2: Float,
    ): Boolean = hypot(x1 - x2, y1 - y2) < (r1 + r2) - 0.5f

    private fun circleOverlapsPill(cx: Float, cy: Float, r: Float, p: PillHit): Boolean {
        val closestX = cx.coerceIn(p.left, p.right)
        val closestY = cy.coerceIn(p.top, p.bottom)
        return hypot(cx - closestX, cy - closestY) < r - 0.5f
    }

    @Test
    fun responsiveLayoutsStayInBoundsAndNeverOverlap() {
        for (spec in screens) {
            for (scale in listOf(0.70f, 1.00f, 1.40f)) {
                val l = computeVirtualGamepadLayout(spec.w, spec.h, spec.density, scale)
                val label = "${spec.name}@scale=$scale"

                val circles = listOf(
                    Triple(l.leftStick.cx, l.leftStick.cy, l.leftStick.outerRadius),
                    Triple(l.rightStick.cx, l.rightStick.cy, l.rightStick.outerRadius),
                    Triple(l.dpad.cx, l.dpad.cy, l.dpad.radius),
                    Triple(l.btnA.cx, l.btnA.cy, l.btnA.radius),
                    Triple(l.btnB.cx, l.btnB.cy, l.btnB.radius),
                    Triple(l.btnX.cx, l.btnX.cy, l.btnX.radius),
                    Triple(l.btnY.cx, l.btnY.cy, l.btnY.radius),
                    Triple(l.btnL3.cx, l.btnL3.cy, l.btnL3.radius),
                    Triple(l.btnR3.cx, l.btnR3.cy, l.btnR3.radius),
                )
                val pills = l.allPills()

                // Every control stays fully inside the viewport bounds.
                for ((cx, cy, r) in circles) {
                    assertTrue("$label circle left out of bounds", cx - r >= -1f)
                    assertTrue("$label circle right out of bounds", cx + r <= spec.w + 1f)
                    assertTrue("$label circle top out of bounds", cy - r >= -1f)
                    assertTrue("$label circle bottom out of bounds", cy + r <= spec.h + 1f)
                }
                for (p in pills) {
                    assertTrue("$label pill left out of bounds", p.left >= -1f)
                    assertTrue("$label pill right out of bounds", p.right <= spec.w + 1f)
                    assertTrue("$label pill top out of bounds", p.top >= -1f)
                    assertTrue("$label pill bottom out of bounds", p.bottom <= spec.h + 1f)
                }

                // Landscape shoulders sit clear of the floating top toolbar.
                if (spec.w >= spec.h) {
                    assertTrue("$label LT overlaps top bar", l.btnLt.top >= 60f * spec.density)
                    assertTrue("$label RT overlaps top bar", l.btnRt.top >= 60f * spec.density)
                } else {
                    // Portrait controls stay inside the bottom half of the screen.
                    assertTrue("$label portrait LT above mid", l.btnLt.top >= spec.h * 0.49f)
                }

                // Zero hitbox overlaps across circles and pills.
                for (i in circles.indices) {
                    for (j in i + 1 until circles.size) {
                        val a = circles[i]
                        val b = circles[j]
                        assertFalse(
                            "$label circle[$i] overlaps circle[$j]",
                            circleOverlapsCircle(a.first, a.second, a.third, b.first, b.second, b.third),
                        )
                    }
                }
                for (i in pills.indices) {
                    for (j in i + 1 until pills.size) {
                        assertFalse(
                            "$label pill[${pills[i].id}] overlaps pill[${pills[j].id}]",
                            rectsOverlap(pills[i], pills[j]),
                        )
                    }
                }
                for (i in circles.indices) {
                    val c = circles[i]
                    for (p in pills) {
                        assertFalse(
                            "$label circle[$i] overlaps pill[${p.id}]",
                            circleOverlapsPill(c.first, c.second, c.third, p),
                        )
                    }
                }
            }
        }
    }

    @Test
    fun emptyCenterSpacePassesTouchThrough() {
        val l = computeVirtualGamepadLayout(2400f, 1080f, 2.75f, 1.0f)
        val engine = VirtualGamepadEngine()
        engine.updateLayout(l)
        assertFalse(engine.onPointerDown(0, 1200f, 540f))
        assertTrue(engine.output.isNeutral)
    }

    @Test
    fun allDigitalButtonsAndTriggersEmitAndRelease() {
        val l = computeVirtualGamepadLayout(2400f, 1080f, 2.75f, 1.0f)
        val engine = VirtualGamepadEngine()
        engine.updateLayout(l)

        val circleExpect = listOf(
            l.btnA to XINPUT_A,
            l.btnB to XINPUT_B,
            l.btnX to XINPUT_X,
            l.btnY to XINPUT_Y,
            l.btnL3 to XINPUT_LEFT_THUMB,
            l.btnR3 to XINPUT_RIGHT_THUMB,
        )
        for ((btn, mask) in circleExpect) {
            assertTrue(engine.onPointerDown(1, btn.cx, btn.cy))
            assertTrue(engine.lastEventTriggeredPress)
            assertEquals(mask, engine.output.buttons)
            assertTrue(engine.onPointerUp(1))
            assertTrue(engine.output.isNeutral)
        }

        val pillButtonExpect = listOf(
            l.btnLb to XINPUT_LEFT_SHOULDER,
            l.btnRb to XINPUT_RIGHT_SHOULDER,
            l.btnBack to XINPUT_BACK,
            l.btnGuide to XINPUT_GUIDE,
            l.btnStart to XINPUT_START,
        )
        for ((pill, mask) in pillButtonExpect) {
            assertTrue(engine.onPointerDown(2, pill.cx, pill.cy))
            assertEquals(mask, engine.output.buttons)
            assertTrue(engine.onPointerUp(2))
            assertTrue(engine.output.isNeutral)
        }

        assertTrue(engine.onPointerDown(3, l.btnLt.cx, l.btnLt.cy))
        assertEquals(255, engine.output.leftTrigger)
        assertTrue(engine.onPointerUp(3))
        assertEquals(0, engine.output.leftTrigger)

        assertTrue(engine.onPointerDown(4, l.btnRt.cx, l.btnRt.cy))
        assertEquals(255, engine.output.rightTrigger)
        assertTrue(engine.onPointerUp(4))
        assertEquals(0, engine.output.rightTrigger)
    }

    @Test
    fun analogSticksInvertYClampAndRespectDeadzone() {
        val l = computeVirtualGamepadLayout(2400f, 1080f, 2.75f, 1.0f)
        val engine = VirtualGamepadEngine()
        engine.updateLayout(l)

        val ls = l.leftStick
        assertTrue(engine.onPointerDown(10, ls.cx, ls.cy))
        // Inside 8% deadzone -> exactly 0.
        engine.onPointerMove(10, ls.cx + ls.outerRadius * 0.04f, ls.cy)
        assertEquals(0, engine.output.thumbLx)
        assertEquals(0, engine.output.thumbLy)

        // Drag far UP -> positive Y (+32767), clamped cleanly.
        engine.onPointerMove(10, ls.cx, ls.cy - ls.outerRadius * 2.0f)
        assertEquals(0, engine.output.thumbLx)
        assertEquals(32767, engine.output.thumbLy)

        // Drag far DOWN -> negative Y (-32768), clamped cleanly.
        engine.onPointerMove(10, ls.cx, ls.cy + ls.outerRadius * 2.0f)
        assertEquals(0, engine.output.thumbLx)
        assertEquals(-32768, engine.output.thumbLy)

        // Drag far RIGHT -> positive X (+32767).
        engine.onPointerMove(10, ls.cx + ls.outerRadius * 2.0f, ls.cy)
        assertEquals(32767, engine.output.thumbLx)
        assertEquals(0, engine.output.thumbLy)

        // Four-finger multi-touch: LS right + RS up + RT + A simultaneously.
        val rs = l.rightStick
        assertTrue(engine.onPointerDown(11, rs.cx, rs.cy))
        engine.onPointerMove(11, rs.cx, rs.cy - rs.outerRadius * 1.5f)
        assertTrue(engine.onPointerDown(12, l.btnRt.cx, l.btnRt.cy))
        assertTrue(engine.onPointerDown(13, l.btnA.cx, l.btnA.cy))

        assertEquals(32767, engine.output.thumbLx)
        assertEquals(32767, engine.output.thumbRy)
        assertEquals(255, engine.output.rightTrigger)
        assertEquals(XINPUT_A, engine.output.buttons)

        assertTrue(engine.resetAll().isNeutral)
    }

    @Test
    fun dpadSupportsEightDirectionsAndCenterNeutral() {
        val l = computeVirtualGamepadLayout(2400f, 1080f, 2.75f, 1.0f)
        val engine = VirtualGamepadEngine()
        engine.updateLayout(l)
        val d = l.dpad
        val r = d.radius * 0.75f

        assertTrue(engine.onPointerDown(20, d.cx, d.cy))
        assertEquals(0, engine.output.buttons)

        engine.onPointerMove(20, d.cx, d.cy - r)
        assertEquals(XINPUT_DPAD_UP, engine.output.buttons)

        engine.onPointerMove(20, d.cx + r, d.cy - r)
        assertEquals(XINPUT_DPAD_UP or XINPUT_DPAD_RIGHT, engine.output.buttons)

        engine.onPointerMove(20, d.cx + r, d.cy)
        assertEquals(XINPUT_DPAD_RIGHT, engine.output.buttons)

        engine.onPointerMove(20, d.cx + r, d.cy + r)
        assertEquals(XINPUT_DPAD_DOWN or XINPUT_DPAD_RIGHT, engine.output.buttons)

        engine.onPointerMove(20, d.cx, d.cy + r)
        assertEquals(XINPUT_DPAD_DOWN, engine.output.buttons)

        engine.onPointerMove(20, d.cx - r, d.cy + r)
        assertEquals(XINPUT_DPAD_DOWN or XINPUT_DPAD_LEFT, engine.output.buttons)

        engine.onPointerMove(20, d.cx - r, d.cy)
        assertEquals(XINPUT_DPAD_LEFT, engine.output.buttons)

        engine.onPointerMove(20, d.cx - r, d.cy - r)
        assertEquals(XINPUT_DPAD_UP or XINPUT_DPAD_LEFT, engine.output.buttons)

        engine.onPointerUp(20)
        assertTrue(engine.output.isNeutral)
    }

    @Test
    fun faceButtonThumbRollTransitionsCleanlyFromAToB() {
        val l = computeVirtualGamepadLayout(2400f, 1080f, 2.75f, 1.0f)
        val engine = VirtualGamepadEngine()
        engine.updateLayout(l)

        assertTrue(engine.onPointerDown(30, l.btnA.cx, l.btnA.cy))
        assertEquals(XINPUT_A, engine.output.buttons)

        assertTrue(engine.onPointerMove(30, l.btnB.cx, l.btnB.cy))
        assertTrue(engine.lastEventTriggeredPress)
        assertEquals(XINPUT_B, engine.output.buttons)

        assertTrue(engine.onPointerUp(30))
        assertTrue(engine.output.isNeutral)
    }
}
