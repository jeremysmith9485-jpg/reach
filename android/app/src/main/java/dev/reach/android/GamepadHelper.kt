package dev.reach.android

import android.content.Context
import android.hardware.input.InputManager
import android.os.Build
import android.os.CombinedVibration
import android.os.Handler
import android.os.Looper
import android.os.VibrationEffect
import android.os.Vibrator
import android.os.VibratorManager
import android.view.InputDevice
import android.view.KeyEvent
import android.view.MotionEvent
import uniffi.reach_android.connectGamepad
import uniffi.reach_android.disconnectGamepad
import uniffi.reach_android.sendGamepadState
import kotlin.math.abs
import kotlin.math.max
import kotlin.math.roundToInt

/**
 * Multi-controller Android [InputDevice] gamepad capture and dual-motor rumble playback.
 *
 * Captures up to 4 connected Bluetooth/USB controllers, normalizes analog sticks/triggers/hat
 * axes to XInput ranges (inverting down-positive Y axes), intercepts gamepad buttons before
 * Android Back synthesis, and drives [InputDevice.getVibratorManager] / [InputDevice.getVibrator].
 */
class AndroidGamepadManager(
    context: Context,
    private val onCountChanged: (Int) -> Unit = {},
    private val onVirtualPadVisibleChanged: (Boolean) -> Unit = {},
) : InputManager.InputDeviceListener {

    companion object {
        private const val MAX_GAMEPADS = 4

        private const val BTN_DPAD_UP = 0x0001
        private const val BTN_DPAD_DOWN = 0x0002
        private const val BTN_DPAD_LEFT = 0x0004
        private const val BTN_DPAD_RIGHT = 0x0008
        private const val BTN_START = 0x0010
        private const val BTN_BACK = 0x0020
        private const val BTN_LEFT_THUMB = 0x0040
        private const val BTN_RIGHT_THUMB = 0x0080
        private const val BTN_LEFT_SHOULDER = 0x0100
        private const val BTN_RIGHT_SHOULDER = 0x0200
        private const val BTN_GUIDE = 0x0400
        private const val BTN_A = 0x1000
        private const val BTN_B = 0x2000
        private const val BTN_X = 0x4000
        private const val BTN_Y = 0x8000

        fun isGamepadDevice(dev: InputDevice?): Boolean {
            if (dev == null || dev.isVirtual) return false
            val src = dev.sources
            val hasGamepad = (src and InputDevice.SOURCE_GAMEPAD) == InputDevice.SOURCE_GAMEPAD
            val hasJoystick = (src and InputDevice.SOURCE_JOYSTICK) == InputDevice.SOURCE_JOYSTICK
            if (!hasGamepad && !hasJoystick) return false
            val hasStickAxis = dev.getMotionRange(MotionEvent.AXIS_X) != null &&
                dev.getMotionRange(MotionEvent.AXIS_Y) != null
            return hasGamepad || hasStickAxis
        }

        fun probeConnectedGamepads(context: Context): String {
            val im = context.getSystemService(Context.INPUT_SERVICE) as? InputManager
                ?: return "Gamepads: InputManager unavailable"
            val lines = mutableListOf<String>()
            for (id in im.inputDeviceIds) {
                val dev = im.getInputDevice(id) ?: continue
                if (!isGamepadDevice(dev)) continue
                val vibSummary = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
                    "motors=${dev.vibratorManager.vibratorIds.size}"
                } else {
                    @Suppress("DEPRECATION")
                    "vibrator=${dev.vibrator.hasVibrator()}"
                }
                lines.add("${dev.name} (vid=0x${"%04x".format(dev.vendorId)} pid=0x${"%04x".format(dev.productId)}, $vibSummary)")
            }
            return if (lines.isEmpty()) {
                "Gamepads: none connected"
            } else {
                "Gamepads (${lines.size}): ${lines.joinToString("; ")}"
            }
        }
    }

    private data class PadState(
        val padId: Int,
        val deviceId: Int,
        val name: String,
        val hasAnalogZ: Boolean,
        val hasAnalogTriggers: Boolean,
        var buttons: Int = 0,
        var dpadKeyMask: Int = 0,
        var dpadHatMask: Int = 0,
        var digitalLt: Boolean = false,
        var digitalRt: Boolean = false,
        var lt: Int = 0,
        var rt: Int = 0,
        var lx: Int = 0,
        var ly: Int = 0,
        var rx: Int = 0,
        var ry: Int = 0,
    )

    private val appContext = context.applicationContext
    private val inputManager = appContext.getSystemService(Context.INPUT_SERVICE) as? InputManager
    private val mainHandler = Handler(Looper.getMainLooper())
    private val slots = arrayOfNulls<PadState>(MAX_GAMEPADS)
    private var virtualPadSlot: Int? = null
    private var virtualPadRequested: Boolean = false
    private var autoHideVirtualOnPhysical: Boolean = true
    private var virtualPadHapticsEnabled: Boolean = true
    private var lastVirtualOutput: VirtualGamepadOutput? = null
    private var gyroStickRxDelta: Int = 0
    private var gyroStickRyDelta: Int = 0
    private var configuredStickDeadzone: Float = 0.08f
    private var started = false

    val isVirtualPadActive: Boolean
        get() = virtualPadSlot != null

    val physicalGamepadCount: Int
        get() = slots.count { it != null }

    fun setConfiguredStickDeadzone(deadzone: Float) {
        configuredStickDeadzone = deadzone.coerceIn(0.02f, 0.30f)
    }

    fun currentPrimaryLeftTrigger(): Int {
        val vOut = lastVirtualOutput
        if (virtualPadSlot != null && vOut != null) {
            return vOut.leftTrigger
        }
        return slots[0]?.lt ?: 0
    }

    fun updateGyroStickDelta(rxDelta: Int, ryDelta: Int) {
        if (gyroStickRxDelta == rxDelta && gyroStickRyDelta == ryDelta) return
        gyroStickRxDelta = rxDelta
        gyroStickRyDelta = ryDelta
        val vSlot = virtualPadSlot
        val vOut = lastVirtualOutput
        if (vSlot != null && vOut != null) {
            sendGamepadState(
                padId = vSlot.toUInt(),
                buttons = vOut.buttons.toUInt(),
                leftTrigger = vOut.leftTrigger.toUInt(),
                rightTrigger = vOut.rightTrigger.toUInt(),
                thumbLx = vOut.thumbLx,
                thumbLy = vOut.thumbLy,
                thumbRx = GyroAimMath.combineStickWithGyro(vOut.thumbRx, gyroStickRxDelta),
                thumbRy = GyroAimMath.combineStickWithGyro(vOut.thumbRy, gyroStickRyDelta),
            )
            return
        }
        val p0 = slots[0] ?: return
        emitState(p0)
    }

    fun configureVirtualPad(
        enabled: Boolean,
        autoHideOnPhysical: Boolean,
        hapticsEnabled: Boolean,
    ) {
        virtualPadRequested = enabled
        autoHideVirtualOnPhysical = autoHideOnPhysical
        virtualPadHapticsEnabled = hapticsEnabled
        reconcileVirtualPadSlot()
    }

    fun updateVirtualPadState(output: VirtualGamepadOutput) {
        val vSlot = virtualPadSlot ?: return
        if (output == lastVirtualOutput) return
        lastVirtualOutput = output
        sendGamepadState(
            padId = vSlot.toUInt(),
            buttons = output.buttons.toUInt(),
            leftTrigger = output.leftTrigger.toUInt(),
            rightTrigger = output.rightTrigger.toUInt(),
            thumbLx = output.thumbLx,
            thumbLy = output.thumbLy,
            thumbRx = GyroAimMath.combineStickWithGyro(output.thumbRx, gyroStickRxDelta),
            thumbRy = GyroAimMath.combineStickWithGyro(output.thumbRy, gyroStickRyDelta),
        )
    }

    private fun reconcileVirtualPadSlot() {
        val hasPhysical = slots.any { it != null }
        val shouldShow = started && virtualPadRequested && !(autoHideVirtualOnPhysical && hasPhysical)
        val cur = virtualPadSlot
        if (shouldShow && cur == null) {
            val freeIdx = (0 until MAX_GAMEPADS).firstOrNull { slots[it] == null } ?: return
            virtualPadSlot = freeIdx
            lastVirtualOutput = VirtualGamepadOutput()
            connectGamepad(freeIdx.toUInt(), VIRTUAL_PAD_NAME)
            onVirtualPadVisibleChanged(true)
        } else if (!shouldShow && cur != null) {
            detachVirtualPadSlot()
        }
    }

    private fun detachVirtualPadSlot() {
        val cur = virtualPadSlot ?: return
        virtualPadSlot = null
        cancelPhoneRumble()
        if (lastVirtualOutput?.isNeutral == false) {
            sendGamepadState(cur.toUInt(), 0u, 0u, 0u, 0, 0, 0, 0)
        }
        lastVirtualOutput = null
        disconnectGamepad(cur.toUInt())
        onVirtualPadVisibleChanged(false)
    }

    fun start() {
        if (started) return
        started = true
        inputManager?.registerInputDeviceListener(this, mainHandler)
        scanExistingDevices()
        reconcileVirtualPadSlot()
    }

    fun stop() {
        if (!started) return
        started = false
        inputManager?.unregisterInputDeviceListener(this)
        cancelAllRumble()
        detachVirtualPadSlot()
        for (i in 0 until MAX_GAMEPADS) {
            if (slots[i] != null) {
                slots[i] = null
                disconnectGamepad(i.toUInt())
            }
        }
        onCountChanged(0)
    }

    fun scanExistingDevices() {
        val ids = inputManager?.inputDeviceIds ?: return
        for (devId in ids) {
            val dev = inputManager.getInputDevice(devId) ?: continue
            if (isGamepadDevice(dev)) {
                attachDevice(dev)
            }
        }
    }

    override fun onInputDeviceAdded(deviceId: Int) {
        val dev = inputManager?.getInputDevice(deviceId) ?: return
        if (isGamepadDevice(dev)) {
            attachDevice(dev)
        }
    }

    override fun onInputDeviceRemoved(deviceId: Int) {
        for (i in 0 until MAX_GAMEPADS) {
            val st = slots[i]
            if (st != null && st.deviceId == deviceId) {
                cancelDeviceRumble(inputManager?.getInputDevice(deviceId))
                slots[i] = null
                disconnectGamepad(i.toUInt())
                onCountChanged(slots.count { it != null })
                reconcileVirtualPadSlot()
                break
            }
        }
    }

    override fun onInputDeviceChanged(deviceId: Int) {
        val dev = inputManager?.getInputDevice(deviceId)
        if (isGamepadDevice(dev)) {
            attachDevice(dev!!)
        }
    }

    private fun attachDevice(dev: InputDevice): PadState? {
        for (st in slots) {
            if (st != null && st.deviceId == dev.id) {
                return st
            }
        }
        // Hand Player 1 (slot 0) back to the physical controller seamlessly when auto-hide is enabled.
        if (autoHideVirtualOnPhysical && virtualPadSlot != null) {
            detachVirtualPadSlot()
        }
        val freeIdx = (0 until MAX_GAMEPADS).firstOrNull { slots[it] == null && it != virtualPadSlot }
            ?: return null
        val st = PadState(
            padId = freeIdx,
            deviceId = dev.id,
            name = dev.name.ifBlank { "Android Gamepad" },
            hasAnalogZ = dev.getMotionRange(MotionEvent.AXIS_Z) != null &&
                dev.getMotionRange(MotionEvent.AXIS_RZ) != null,
            hasAnalogTriggers = dev.getMotionRange(MotionEvent.AXIS_LTRIGGER) != null ||
                dev.getMotionRange(MotionEvent.AXIS_RTRIGGER) != null ||
                dev.getMotionRange(MotionEvent.AXIS_GAS) != null ||
                dev.getMotionRange(MotionEvent.AXIS_BRAKE) != null,
        )
        slots[freeIdx] = st
        connectGamepad(freeIdx.toUInt(), st.name)
        onCountChanged(slots.count { it != null })
        return st
    }

    private fun padForDevice(dev: InputDevice?): PadState? {
        if (dev == null) return null
        for (st in slots) {
            if (st != null && st.deviceId == dev.id) return st
        }
        return if (isGamepadDevice(dev)) attachDevice(dev) else null
    }

    fun handleKeyEvent(event: KeyEvent): Boolean {
        val dev = event.device
        val fromPadSource = event.isFromSource(InputDevice.SOURCE_GAMEPAD) ||
            event.isFromSource(InputDevice.SOURCE_JOYSTICK) ||
            slots.any { it?.deviceId == event.deviceId }
        if (!fromPadSource) return false
        val st = padForDevice(dev) ?: return false

        val down = when (event.action) {
            KeyEvent.ACTION_DOWN -> true
            KeyEvent.ACTION_UP -> false
            else -> return true
        }
        if (down && event.repeatCount > 0) return true

        var changed = false
        when (event.keyCode) {
            KeyEvent.KEYCODE_BUTTON_A -> changed = setButtonBit(st, BTN_A, down)
            KeyEvent.KEYCODE_BUTTON_B -> changed = setButtonBit(st, BTN_B, down)
            KeyEvent.KEYCODE_BUTTON_X -> changed = setButtonBit(st, BTN_X, down)
            KeyEvent.KEYCODE_BUTTON_Y -> changed = setButtonBit(st, BTN_Y, down)
            KeyEvent.KEYCODE_BUTTON_L1 -> changed = setButtonBit(st, BTN_LEFT_SHOULDER, down)
            KeyEvent.KEYCODE_BUTTON_R1 -> changed = setButtonBit(st, BTN_RIGHT_SHOULDER, down)
            KeyEvent.KEYCODE_BUTTON_THUMBL -> changed = setButtonBit(st, BTN_LEFT_THUMB, down)
            KeyEvent.KEYCODE_BUTTON_THUMBR -> changed = setButtonBit(st, BTN_RIGHT_THUMB, down)
            KeyEvent.KEYCODE_BUTTON_START -> changed = setButtonBit(st, BTN_START, down)
            KeyEvent.KEYCODE_BUTTON_SELECT -> changed = setButtonBit(st, BTN_BACK, down)
            KeyEvent.KEYCODE_BUTTON_MODE -> changed = setButtonBit(st, BTN_GUIDE, down)
            KeyEvent.KEYCODE_BUTTON_L2 -> {
                if (st.digitalLt != down) {
                    st.digitalLt = down
                    if (!st.hasAnalogTriggers) {
                        st.lt = if (down) 255 else 0
                    }
                    changed = true
                }
            }
            KeyEvent.KEYCODE_BUTTON_R2 -> {
                if (st.digitalRt != down) {
                    st.digitalRt = down
                    if (!st.hasAnalogTriggers) {
                        st.rt = if (down) 255 else 0
                    }
                    changed = true
                }
            }
            KeyEvent.KEYCODE_DPAD_UP -> changed = setDpadKeyBit(st, BTN_DPAD_UP, down)
            KeyEvent.KEYCODE_DPAD_DOWN -> changed = setDpadKeyBit(st, BTN_DPAD_DOWN, down)
            KeyEvent.KEYCODE_DPAD_LEFT -> changed = setDpadKeyBit(st, BTN_DPAD_LEFT, down)
            KeyEvent.KEYCODE_DPAD_RIGHT -> changed = setDpadKeyBit(st, BTN_DPAD_RIGHT, down)
            else -> return false
        }

        if (changed) {
            emitState(st)
        }
        return true
    }

    fun handleMotionEvent(event: MotionEvent): Boolean {
        val fromJoystick = (event.source and InputDevice.SOURCE_JOYSTICK) == InputDevice.SOURCE_JOYSTICK
        if (!fromJoystick || event.actionMasked != MotionEvent.ACTION_MOVE) {
            return false
        }
        val dev = event.device ?: return false
        val st = padForDevice(dev) ?: return false

        val lxF = centeredAxis(event, dev, MotionEvent.AXIS_X)
        val lyF = centeredAxis(event, dev, MotionEvent.AXIS_Y)
        val (rxAxis, ryAxis) = if (st.hasAnalogZ) {
            MotionEvent.AXIS_Z to MotionEvent.AXIS_RZ
        } else {
            MotionEvent.AXIS_RX to MotionEvent.AXIS_RY
        }
        val rxF = centeredAxis(event, dev, rxAxis)
        val ryF = centeredAxis(event, dev, ryAxis)

        val nextLx = floatToStick(lxF, invert = false)
        val nextLy = floatToStick(lyF, invert = true)
        val nextRx = floatToStick(rxF, invert = false)
        val nextRy = floatToStick(ryF, invert = true)

        val rawLt = max(
            event.getAxisValue(MotionEvent.AXIS_LTRIGGER),
            event.getAxisValue(MotionEvent.AXIS_BRAKE),
        ).coerceIn(0f, 1f)
        val rawRt = max(
            event.getAxisValue(MotionEvent.AXIS_RTRIGGER),
            event.getAxisValue(MotionEvent.AXIS_GAS),
        ).coerceIn(0f, 1f)

        val nextLt = if (rawLt > 0.01f) (rawLt * 255f).roundToInt().coerceIn(0, 255)
        else if (st.digitalLt) 255 else 0
        val nextRt = if (rawRt > 0.01f) (rawRt * 255f).roundToInt().coerceIn(0, 255)
        else if (st.digitalRt) 255 else 0

        val hatX = event.getAxisValue(MotionEvent.AXIS_HAT_X)
        val hatY = event.getAxisValue(MotionEvent.AXIS_HAT_Y)
        var hatMask = 0
        if (hatX < -0.5f) hatMask = hatMask or BTN_DPAD_LEFT
        else if (hatX > 0.5f) hatMask = hatMask or BTN_DPAD_RIGHT
        if (hatY < -0.5f) hatMask = hatMask or BTN_DPAD_UP
        else if (hatY > 0.5f) hatMask = hatMask or BTN_DPAD_DOWN

        val dpadBits = BTN_DPAD_UP or BTN_DPAD_DOWN or BTN_DPAD_LEFT or BTN_DPAD_RIGHT
        st.dpadHatMask = hatMask
        val nextButtons = (st.buttons and dpadBits.inv()) or (st.dpadKeyMask or st.dpadHatMask)

        if (nextLx != st.lx ||
            nextLy != st.ly ||
            nextRx != st.rx ||
            nextRy != st.ry ||
            nextLt != st.lt ||
            nextRt != st.rt ||
            nextButtons != st.buttons
        ) {
            st.lx = nextLx
            st.ly = nextLy
            st.rx = nextRx
            st.ry = nextRy
            st.lt = nextLt
            st.rt = nextRt
            st.buttons = nextButtons
            emitState(st)
        }
        return true
    }

    fun applyRumble(padId: Int, largeMotor: Int, smallMotor: Int) {
        if (padId == virtualPadSlot) {
            if (!virtualPadHapticsEnabled) return
            applyPhoneRumble(largeMotor, smallMotor)
            return
        }
        val st = slots.getOrNull(padId) ?: return
        val dev = inputManager?.getInputDevice(st.deviceId) ?: return
        val large = largeMotor.coerceIn(0, 255)
        val small = smallMotor.coerceIn(0, 255)

        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
            val vm = dev.vibratorManager
            val ids = vm.vibratorIds
            if (ids.isEmpty()) return
            if (large == 0 && small == 0) {
                vm.cancel()
                return
            }
            if (ids.size >= 2) {
                val builder = CombinedVibration.startParallel()
                var anyAdded = false
                if (large > 0) {
                    builder.addVibrator(ids[0], VibrationEffect.createOneShot(1500L, large))
                    anyAdded = true
                }
                if (small > 0) {
                    builder.addVibrator(ids[1], VibrationEffect.createOneShot(1500L, small))
                    anyAdded = true
                }
                if (anyAdded) {
                    vm.vibrate(builder.combine())
                }
            } else {
                val amp = max(large, small).coerceIn(1, 255)
                val v = vm.getVibrator(ids[0])
                v.vibrate(VibrationEffect.createOneShot(1500L, amp))
            }
        } else {
            @Suppress("DEPRECATION")
            val vib = dev.vibrator
            if (!vib.hasVibrator()) return
            if (large == 0 && small == 0) {
                vib.cancel()
            } else {
                val amp = max(large, small).coerceIn(1, 255)
                vib.vibrate(VibrationEffect.createOneShot(1500L, amp))
            }
        }
    }

    fun neutralizeAll() {
        for (st in slots) {
            if (st == null) continue
            if (st.buttons != 0 || st.lt != 0 || st.rt != 0 || st.lx != 0 || st.ly != 0 || st.rx != 0 || st.ry != 0) {
                st.buttons = 0
                st.dpadKeyMask = 0
                st.dpadHatMask = 0
                st.digitalLt = false
                st.digitalRt = false
                st.lt = 0
                st.rt = 0
                st.lx = 0
                st.ly = 0
                st.rx = 0
                st.ry = 0
                emitState(st)
            }
        }
    }

    fun cancelAllRumble() {
        cancelPhoneRumble()
        for (st in slots) {
            if (st != null) {
                cancelDeviceRumble(inputManager?.getInputDevice(st.deviceId))
            }
        }
    }

    private fun applyPhoneRumble(largeMotor: Int, smallMotor: Int) {
        val large = largeMotor.coerceIn(0, 255)
        val small = smallMotor.coerceIn(0, 255)
        if (large == 0 && small == 0) {
            cancelPhoneRumble()
            return
        }
        val amp = max(large, small).coerceIn(1, 200)
        runCatching {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
                val vm = appContext.getSystemService(Context.VIBRATOR_MANAGER_SERVICE) as? VibratorManager
                val vib = vm?.defaultVibrator ?: return
                if (vib.hasVibrator()) {
                    vib.vibrate(VibrationEffect.createOneShot(180L, amp))
                }
            } else {
                @Suppress("DEPRECATION")
                val vib = appContext.getSystemService(Context.VIBRATOR_SERVICE) as? Vibrator ?: return
                if (vib.hasVibrator()) {
                    vib.vibrate(VibrationEffect.createOneShot(180L, amp))
                }
            }
        }
    }

    private fun cancelPhoneRumble() {
        runCatching {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
                val vm = appContext.getSystemService(Context.VIBRATOR_MANAGER_SERVICE) as? VibratorManager
                vm?.cancel()
            } else {
                @Suppress("DEPRECATION")
                val vib = appContext.getSystemService(Context.VIBRATOR_SERVICE) as? Vibrator
                vib?.cancel()
            }
        }
    }

    private fun cancelDeviceRumble(dev: InputDevice?) {
        if (dev == null) return
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
            runCatching { dev.vibratorManager.cancel() }
        } else {
            @Suppress("DEPRECATION")
            runCatching { if (dev.vibrator.hasVibrator()) dev.vibrator.cancel() }
        }
    }

    private fun emitState(st: PadState) {
        val rxOut = if (st.padId == 0) GyroAimMath.combineStickWithGyro(st.rx, gyroStickRxDelta) else st.rx
        val ryOut = if (st.padId == 0) GyroAimMath.combineStickWithGyro(st.ry, gyroStickRyDelta) else st.ry
        sendGamepadState(
            padId = st.padId.toUInt(),
            buttons = st.buttons.toUInt(),
            leftTrigger = st.lt.toUInt(),
            rightTrigger = st.rt.toUInt(),
            thumbLx = st.lx,
            thumbLy = st.ly,
            thumbRx = rxOut,
            thumbRy = ryOut,
        )
    }

    private fun setButtonBit(st: PadState, mask: Int, down: Boolean): Boolean {
        val before = st.buttons
        st.buttons = if (down) st.buttons or mask else st.buttons and mask.inv()
        return st.buttons != before
    }

    private fun setDpadKeyBit(st: PadState, mask: Int, down: Boolean): Boolean {
        st.dpadKeyMask = if (down) st.dpadKeyMask or mask else st.dpadKeyMask and mask.inv()
        val dpadBits = BTN_DPAD_UP or BTN_DPAD_DOWN or BTN_DPAD_LEFT or BTN_DPAD_RIGHT
        val next = (st.buttons and dpadBits.inv()) or (st.dpadKeyMask or st.dpadHatMask)
        val changed = next != st.buttons
        st.buttons = next
        return changed
    }

    private fun centeredAxis(event: MotionEvent, dev: InputDevice, axis: Int): Float {
        val range = dev.getMotionRange(axis, event.source) ?: return 0f
        val v = event.getAxisValue(axis)
        val dead = max(range.flat, configuredStickDeadzone)
        return if (abs(v) > dead) v.coerceIn(-1f, 1f) else 0f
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
