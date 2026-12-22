package dev.reach.android

import android.content.Context
import android.hardware.Sensor
import android.hardware.SensorEvent
import android.hardware.SensorEventListener
import android.hardware.SensorManager
import kotlin.math.abs
import kotlin.math.roundToInt

enum class GyroAimMode(val id: String, val label: String, val subtitle: String) {
    OFF("off", "Off", "Gyroscope disabled (zero battery impact)"),
    WHILE_HOLDING_LT("lt", "While Holding LT", "Aim smoothly while holding aim-down-sights (LT)"),
    ALWAYS("always", "Always", "Continuously add subtle motion aiming");

    companion object {
        fun fromId(id: String?): GyroAimMode =
            entries.firstOrNull { it.id == id } ?: OFF
    }
}

enum class GyroAimTarget(val id: String, val label: String, val subtitle: String) {
    RIGHT_STICK("right_stick", "Right Stick", "Blends cleanly into Player 1 Right Stick (XInput)"),
    MOUSE_REL("mouse_rel", "Mouse Look", "Sends low-latency relative mouse deltas for shooters");

    companion object {
        fun fromId(id: String?): GyroAimTarget =
            entries.firstOrNull { it.id == id } ?: RIGHT_STICK
    }
}

data class GyroAimOutput(
    val stickRxDelta: Int = 0,
    val stickRyDelta: Int = 0,
    val mouseDx: Int = 0,
    val mouseDy: Int = 0,
)

/**
 * Pure-Kotlin gyro math using rotation integers matching `android.view.Surface.ROTATION_*`.
 */
object GyroAimMath {
    const val ROT_0 = 0
    const val ROT_90 = 1
    const val ROT_180 = 2
    const val ROT_270 = 3

    const val NOISE_DEADZONE_RAD_S = 0.015f
    const val LT_GATE_THRESHOLD = 60
    const val FULL_DEFLECTION_RAD_S = 2.2f
    const val MOUSE_COUNTS_PER_RAD = 260f

    fun isGateActive(mode: GyroAimMode, leftTrigger: Int): Boolean = when (mode) {
        GyroAimMode.OFF -> false
        GyroAimMode.ALWAYS -> true
        GyroAimMode.WHILE_HOLDING_LT -> leftTrigger >= LT_GATE_THRESHOLD
    }

    /**
     * Projects device angular velocity `(wx, wy, wz)` (rad/s) onto screen `(right, up)` rates
     * using `v = ω × (0, 0, -1) = (-wy, +wx)` rotated for the active display orientation.
     */
    fun projectAngularVelocityToScreen(
        wx: Float,
        wy: Float,
        @Suppress("UNUSED_PARAMETER") wz: Float,
        displayRotation: Int,
    ): Pair<Float, Float> {
        return when (displayRotation) {
            ROT_90 -> (-wx) to (-wy)
            ROT_180 -> wy to (-wx)
            ROT_270 -> wx to wy
            else -> (-wy) to wx
        }
    }

    fun applyNoiseDeadzone(rate: Float): Float =
        if (abs(rate) < NOISE_DEADZONE_RAD_S) 0f else rate

    fun combineStickWithGyro(base: Int, delta: Int): Int =
        (base + delta).coerceIn(-32768, 32767)
}

/**
 * Pure-Kotlin stateful processor converting gyroscope samples into either XInput right-stick
 * deltas or sub-pixel accumulated relative mouse counts.
 */
class GyroAimProcessor {
    private var lastTimestampNs: Long = 0L
    private var mouseAccumX: Float = 0f
    private var mouseAccumY: Float = 0f

    fun reset() {
        lastTimestampNs = 0L
        mouseAccumX = 0f
        mouseAccumY = 0f
    }

    fun processSample(
        wx: Float,
        wy: Float,
        wz: Float,
        timestampNs: Long,
        displayRotation: Int,
        mode: GyroAimMode,
        target: GyroAimTarget,
        sensitivity: Float,
        invertY: Boolean,
        leftTrigger: Int,
    ): GyroAimOutput {
        val dtSec = if (lastTimestampNs == 0L || timestampNs <= lastTimestampNs) {
            0.016f
        } else {
            ((timestampNs - lastTimestampNs) / 1_000_000_000f).coerceIn(0.001f, 0.050f)
        }
        lastTimestampNs = timestampNs

        if (!GyroAimMath.isGateActive(mode, leftTrigger)) {
            mouseAccumX = 0f
            mouseAccumY = 0f
            return GyroAimOutput()
        }

        val (rawRight, rawUp) = GyroAimMath.projectAngularVelocityToScreen(wx, wy, wz, displayRotation)
        val rightRate = GyroAimMath.applyNoiseDeadzone(rawRight)
        val upRate = GyroAimMath.applyNoiseDeadzone(rawUp) * if (invertY) -1f else 1f
        val sens = sensitivity.coerceIn(0.25f, 3.00f)

        return when (target) {
            GyroAimTarget.RIGHT_STICK -> {
                val rxNorm = (rightRate / GyroAimMath.FULL_DEFLECTION_RAD_S * sens).coerceIn(-1f, 1f)
                val ryNorm = (upRate / GyroAimMath.FULL_DEFLECTION_RAD_S * sens).coerceIn(-1f, 1f)
                val rxDelta = (abs(rxNorm) * 32767f).roundToInt() * if (rxNorm < 0f) -1 else 1
                val ryDelta = (abs(ryNorm) * 32767f).roundToInt() * if (ryNorm < 0f) -1 else 1
                GyroAimOutput(
                    stickRxDelta = rxDelta,
                    stickRyDelta = ryDelta,
                )
            }
            GyroAimTarget.MOUSE_REL -> {
                mouseAccumX += rightRate * dtSec * GyroAimMath.MOUSE_COUNTS_PER_RAD * sens
                mouseAccumY += (-upRate) * dtSec * GyroAimMath.MOUSE_COUNTS_PER_RAD * sens
                val dx = mouseAccumX.toInt()
                val dy = mouseAccumY.toInt()
                mouseAccumX -= dx
                mouseAccumY -= dy
                GyroAimOutput(mouseDx = dx, mouseDy = dy)
            }
        }
    }
}

/**
 * Lifecycle-aware Android `Sensor.TYPE_GYROSCOPE` bridge. Registers the hardware sensor only when
 * gyro aiming is enabled, actively streaming, and not in PiP mode.
 */
class AndroidGyroSensorBridge(
    context: Context,
    private val getDisplayRotation: () -> Int,
    private val getLeftTrigger: () -> Int,
    private val onStickDelta: (Int, Int) -> Unit,
    private val onMouseDelta: (Int, Int) -> Unit,
) : SensorEventListener {
    private val sensorManager = context.applicationContext.getSystemService(Context.SENSOR_SERVICE) as? SensorManager
    private val gyroSensor: Sensor? = sensorManager?.getDefaultSensor(Sensor.TYPE_GYROSCOPE)
    private val processor = GyroAimProcessor()

    private var registered = false
    private var mode: GyroAimMode = GyroAimMode.OFF
    private var target: GyroAimTarget = GyroAimTarget.RIGHT_STICK
    private var sensitivity: Float = 1.0f
    private var invertY: Boolean = false
    private var lastStickEmitted: Pair<Int, Int> = 0 to 0

    val isSensorAvailable: Boolean
        get() = gyroSensor != null

    fun configure(
        active: Boolean,
        mode: GyroAimMode,
        target: GyroAimTarget,
        sensitivity: Float,
        invertY: Boolean,
    ) {
        val prevTarget = this.target
        this.mode = mode
        this.target = target
        this.sensitivity = sensitivity.coerceIn(0.25f, 3.00f)
        this.invertY = invertY

        val shouldRun = active && mode != GyroAimMode.OFF && gyroSensor != null
        if (shouldRun && !registered) {
            processor.reset()
            registered = sensorManager?.registerListener(
                this,
                gyroSensor,
                SensorManager.SENSOR_DELAY_GAME,
            ) == true
        } else if (!shouldRun && registered) {
            stop()
        } else if (prevTarget != target && lastStickEmitted != (0 to 0)) {
            lastStickEmitted = 0 to 0
            onStickDelta(0, 0)
        }
    }

    fun stop() {
        if (registered) {
            runCatching { sensorManager?.unregisterListener(this) }
            registered = false
        }
        processor.reset()
        if (lastStickEmitted != (0 to 0)) {
            lastStickEmitted = 0 to 0
            onStickDelta(0, 0)
        }
    }

    override fun onSensorChanged(event: SensorEvent) {
        if (event.values.size < 3) return
        val out = processor.processSample(
            wx = event.values[0],
            wy = event.values[1],
            wz = event.values[2],
            timestampNs = event.timestamp,
            displayRotation = getDisplayRotation(),
            mode = mode,
            target = target,
            sensitivity = sensitivity,
            invertY = invertY,
            leftTrigger = getLeftTrigger(),
        )
        if (target == GyroAimTarget.RIGHT_STICK) {
            val pair = out.stickRxDelta to out.stickRyDelta
            if (pair != lastStickEmitted) {
                lastStickEmitted = pair
                onStickDelta(pair.first, pair.second)
            }
        } else {
            if (lastStickEmitted != (0 to 0)) {
                lastStickEmitted = 0 to 0
                onStickDelta(0, 0)
            }
            if (out.mouseDx != 0 || out.mouseDy != 0) {
                onMouseDelta(out.mouseDx, out.mouseDy)
            }
        }
    }

    override fun onAccuracyChanged(sensor: Sensor?, accuracy: Int) = Unit
}
