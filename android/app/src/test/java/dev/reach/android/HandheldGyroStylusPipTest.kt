package dev.reach.android

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class HandheldGyroStylusPipTest {
    @Test
    fun pipAspectRatioClampsExtremeStreamsAndGuardsAutoEnter() {
        val (uw, uh) = computeSafePipAspectRatio(5120, 1440) // 32:9 ~ 3.55 -> clamped <= 2.39
        val ultraRatio = uw.toFloat() / uh.toFloat()
        assertTrue("ratio $ultraRatio must be <= 2.39", ultraRatio <= 2.39f + 0.001f)
        assertTrue("ratio $ultraRatio must be >= 0.418", ultraRatio >= 100f / 239f - 0.001f)

        val (tw, th) = computeSafePipAspectRatio(720, 2800) // tall portrait -> clamped >= 0.418
        val tallRatio = tw.toFloat() / th.toFloat()
        assertTrue("ratio $tallRatio must be >= 0.418", tallRatio >= 100f / 239f - 0.001f)

        val (fw, fh) = computeSafePipAspectRatio(0, 0)
        assertEquals(16f / 9f, fw.toFloat() / fh.toFloat(), 0.01f)

        assertTrue(shouldAutoEnterPip(hasActiveStreamingSession = true, pipPrefEnabled = true, isLaunchingChildActivity = false))
        assertFalse(shouldAutoEnterPip(hasActiveStreamingSession = false, pipPrefEnabled = true, isLaunchingChildActivity = false))
        assertFalse(shouldAutoEnterPip(hasActiveStreamingSession = true, pipPrefEnabled = false, isLaunchingChildActivity = false))
        assertFalse(shouldAutoEnterPip(hasActiveStreamingSession = true, pipPrefEnabled = true, isLaunchingChildActivity = true))
    }

    @Test
    fun gyroMathHandlesAllFourRotationsDeadzoneGateAndAccumulation() {
        val (r0, u0) = GyroAimMath.projectAngularVelocityToScreen(1f, 2f, 3f, GyroAimMath.ROT_0)
        assertEquals(-2f, r0, 0.001f)
        assertEquals(1f, u0, 0.001f)

        val (r90, u90) = GyroAimMath.projectAngularVelocityToScreen(1f, 2f, 3f, GyroAimMath.ROT_90)
        assertEquals(-1f, r90, 0.001f)
        assertEquals(-2f, u90, 0.001f)

        val (r180, u180) = GyroAimMath.projectAngularVelocityToScreen(1f, 2f, 3f, GyroAimMath.ROT_180)
        assertEquals(2f, r180, 0.001f)
        assertEquals(-1f, u180, 0.001f)

        val (r270, u270) = GyroAimMath.projectAngularVelocityToScreen(1f, 2f, 3f, GyroAimMath.ROT_270)
        assertEquals(1f, r270, 0.001f)
        assertEquals(2f, u270, 0.001f)

        assertEquals(0f, GyroAimMath.applyNoiseDeadzone(0.01f), 0.0001f)
        assertEquals(0.05f, GyroAimMath.applyNoiseDeadzone(0.05f), 0.0001f)

        assertFalse(GyroAimMath.isGateActive(GyroAimMode.OFF, 255))
        assertFalse(GyroAimMath.isGateActive(GyroAimMode.WHILE_HOLDING_LT, 0))
        assertTrue(GyroAimMath.isGateActive(GyroAimMode.WHILE_HOLDING_LT, 255))
        assertTrue(GyroAimMath.isGateActive(GyroAimMode.ALWAYS, 0))

        assertEquals(32767, GyroAimMath.combineStickWithGyro(30000, 10000))
        assertEquals(-32768, GyroAimMath.combineStickWithGyro(-30000, -10000))

        val proc = GyroAimProcessor()
        // Tiny sub-pixel mouse motions accumulate until crossing 1 count.
        var totalDx = 0
        for (i in 1..6) {
            val out = proc.processSample(
                wx = 0f,
                wy = -0.1f,
                wz = 0f,
                timestampNs = i * 16_000_000L,
                displayRotation = GyroAimMath.ROT_0,
                mode = GyroAimMode.ALWAYS,
                target = GyroAimTarget.MOUSE_REL,
                sensitivity = 1.0f,
                invertY = false,
                leftTrigger = 0,
            )
            totalDx += out.mouseDx
        }
        assertTrue("expected accumulated positive mouseDx, got $totalDx", totalDx > 0)

        // Right stick invertY flips sign.
        val upNormal = proc.processSample(1.1f, 0f, 0f, 100_000_000L, GyroAimMath.ROT_0, GyroAimMode.ALWAYS, GyroAimTarget.RIGHT_STICK, 1.0f, false, 0)
        val upInvert = proc.processSample(1.1f, 0f, 0f, 116_000_000L, GyroAimMath.ROT_0, GyroAimMode.ALWAYS, GyroAimTarget.RIGHT_STICK, 1.0f, true, 0)
        assertTrue(upNormal.stickRyDelta > 0)
        assertEquals(-upNormal.stickRyDelta, upInvert.stickRyDelta)
    }

    @Test
    fun touchControllerProfileCodecRoundTripAppMatchAndLayoutSafety() {
        val original = listOf(
            TouchControllerProfile(
                id = "custom_halo",
                name = "Halo, Infinite; Test=1",
                linkedAppId = "halo-infinite",
                stickDeadzone = 0.14f,
                triggerLockLt = true,
                triggerLockRt = false,
                swapLeftStickAndDpad = true,
                swapRightStickAndFaceButtons = true,
                gyroMode = GyroAimMode.WHILE_HOLDING_LT,
                gyroTarget = GyroAimTarget.MOUSE_REL,
                gyroSensitivity = 1.65f,
                gyroInvertY = true,
                controlOffsets = mapOf(
                    VirtualControlId.LEFT_STICK to ControlOffset(0.05f, -0.04f),
                    VirtualControlId.BTN_A to ControlOffset(-0.08f, 0.03f),
                ),
            ),
        )
        val encoded = TouchControllerProfileCodec.encodeProfiles(original)
        val decoded = TouchControllerProfileCodec.decodeProfiles(encoded)
        assertEquals(1, decoded.size)
        val p = decoded.first()
        assertEquals("custom_halo", p.id)
        assertEquals("Halo, Infinite; Test=1", p.name)
        assertEquals("halo-infinite", p.linkedAppId)
        assertEquals(0.14f, p.stickDeadzone, 0.001f)
        assertTrue(p.triggerLockLt)
        assertFalse(p.triggerLockRt)
        assertTrue(p.swapLeftStickAndDpad)
        assertTrue(p.swapRightStickAndFaceButtons)
        assertEquals(GyroAimMode.WHILE_HOLDING_LT, p.gyroMode)
        assertEquals(GyroAimTarget.MOUSE_REL, p.gyroTarget)
        assertEquals(1.65f, p.gyroSensitivity, 0.001f)
        assertTrue(p.gyroInvertY)
        assertEquals(0.05f, p.controlOffsets[VirtualControlId.LEFT_STICK]!!.dxNorm, 0.001f)
        assertEquals(-0.08f, p.controlOffsets[VirtualControlId.BTN_A]!!.dxNorm, 0.001f)

        val matched = resolveProfileForApp(decoded, "other", "Halo-Infinite")
        assertEquals("custom_halo", matched.id)

        val base = computeVirtualGamepadLayout(2400f, 1080f, 2.75f, 1.0f)
        val applied = applyProfileToLayout(base, p)
        assertTrue(applied.leftStick.cx - applied.leftStick.outerRadius >= -0.5f)
        assertTrue(applied.leftStick.cx + applied.leftStick.outerRadius <= base.width + 0.5f)

        // Trigger lock toggles LT on tap and holds across finger release.
        val engine = VirtualGamepadEngine()
        engine.updateLayout(base)
        engine.triggerLockLt = true
        engine.stickDeadzone = 0.20f

        assertTrue(engine.onPointerDown(1, base.btnLt.cx, base.btnLt.cy))
        assertTrue(engine.isLtLatched)
        assertEquals(255, engine.output.leftTrigger)
        assertTrue(engine.onPointerUp(1))
        assertEquals(255, engine.output.leftTrigger)

        assertTrue(engine.onPointerDown(2, base.btnLt.cx, base.btnLt.cy))
        assertFalse(engine.isLtLatched)
        assertEquals(0, engine.output.leftTrigger)
        assertTrue(engine.onPointerUp(2))

        // Deadzone 0.20 suppresses 0.12 stick deflection.
        assertTrue(engine.onPointerDown(3, base.leftStick.cx, base.leftStick.cy))
        engine.onPointerMove(3, base.leftStick.cx + base.leftStick.outerRadius * 0.12f, base.leftStick.cy)
        assertEquals(0, engine.output.thumbLx)
    }

    @Test
    fun stylusHoverBarrelRightClickEraserAndPalmRejectionWork() {
        val sc = StylusInputController()

        // Hover moves cursor without clicking and activates palm rejection.
        val h1 = sc.onHoverEnter(0.3f, 0.4f, 1000L)
        assertTrue(sc.isHovering)
        assertTrue(h1.contains(StylusAction.CancelFingerGesture))
        assertTrue(h1.contains(StylusAction.MoveAbs(0.3f, 0.4f)))
        assertFalse(h1.any { it is StylusAction.MouseButton })
        assertTrue(sc.shouldRejectFingerTouch(palmRejectionEnabled = true, nowMs = 1000L))
        assertFalse(sc.shouldRejectFingerTouch(palmRejectionEnabled = false, nowMs = 1000L))

        // Quick mid-air barrel press+release sends one right-click.
        sc.onHoverMove(0.32f, 0.42f, StylusInputController.BTN_STYLUS_PRIMARY, 1050L)
        val midAirUp = sc.onHoverMove(0.32f, 0.42f, 0, 1200L)
        assertEquals(
            listOf(StylusAction.MouseButton(1u, true), StylusAction.MouseButton(1u, false)),
            midAirUp.filterIsInstance<StylusAction.MouseButton>(),
        )

        // Hold barrel + touch tip down -> right-click down, release barrel -> NO extra double-click.
        sc.onHoverMove(0.5f, 0.5f, StylusInputController.BTN_STYLUS_PRIMARY, 1300L)
        val down = sc.onTouchDown(0.5f, 0.5f, StylusInputController.TOOL_STYLUS, StylusInputController.BTN_STYLUS_PRIMARY, 1350L)
        assertEquals(listOf(StylusAction.MouseButton(1u, true)), down.filterIsInstance<StylusAction.MouseButton>())
        val up = sc.onTouchUp(1400L)
        assertEquals(listOf(StylusAction.MouseButton(1u, false)), up.filterIsInstance<StylusAction.MouseButton>())

        // Palm rejection stays active within 450 ms grace window, then clears cleanly.
        assertTrue(sc.shouldRejectFingerTouch(true, 1700L))
        assertFalse(sc.shouldRejectFingerTouch(true, 1900L))

        // Eraser tip also maps to right-click.
        val eDown = sc.onTouchDown(0.2f, 0.2f, StylusInputController.TOOL_ERASER, 0, 2000L)
        assertEquals(listOf(StylusAction.MouseButton(1u, true)), eDown.filterIsInstance<StylusAction.MouseButton>())
        val eUp = sc.onTouchUp(2050L)
        assertEquals(listOf(StylusAction.MouseButton(1u, false)), eUp.filterIsInstance<StylusAction.MouseButton>())
    }
}
