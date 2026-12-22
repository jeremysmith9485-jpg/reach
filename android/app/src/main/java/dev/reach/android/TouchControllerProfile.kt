package dev.reach.android

/**
 * Normalized screen offset (`-0.45 .. +0.45` of viewport width/height) applied to a control
 * cluster on top of the responsive base layout.
 */
data class ControlOffset(
    val dxNorm: Float = 0f,
    val dyNorm: Float = 0f,
) {
    fun clamped(): ControlOffset = ControlOffset(
        dxNorm = dxNorm.coerceIn(-0.45f, 0.45f),
        dyNorm = dyNorm.coerceIn(-0.45f, 0.45f),
    )

    val isZero: Boolean
        get() = dxNorm == 0f && dyNorm == 0f
}

/**
 * Saved per-game touch controller profile supporting custom layouts, stick deadzones,
 * trigger locks, cluster swaps, and optional gyroscope aiming.
 */
data class TouchControllerProfile(
    val id: String,
    val name: String,
    val linkedAppId: String = "",
    val stickDeadzone: Float = 0.08f,
    val triggerLockLt: Boolean = false,
    val triggerLockRt: Boolean = false,
    val swapLeftStickAndDpad: Boolean = false,
    val swapRightStickAndFaceButtons: Boolean = false,
    val gyroMode: GyroAimMode = GyroAimMode.OFF,
    val gyroTarget: GyroAimTarget = GyroAimTarget.RIGHT_STICK,
    val gyroSensitivity: Float = 1.0f,
    val gyroInvertY: Boolean = false,
    val controlOffsets: Map<VirtualControlId, ControlOffset> = emptyMap(),
)

fun defaultControllerProfiles(): List<TouchControllerProfile> = listOf(
    TouchControllerProfile(
        id = "default",
        name = "Standard Xbox",
        stickDeadzone = 0.08f,
        gyroMode = GyroAimMode.OFF,
    ),
    TouchControllerProfile(
        id = "fps",
        name = "FPS & Precision",
        stickDeadzone = 0.05f,
        triggerLockLt = true,
        gyroMode = GyroAimMode.WHILE_HOLDING_LT,
        gyroTarget = GyroAimTarget.RIGHT_STICK,
        gyroSensitivity = 1.15f,
    ),
    TouchControllerProfile(
        id = "driving",
        name = "Driving & Cruise",
        stickDeadzone = 0.06f,
        triggerLockRt = true,
        gyroMode = GyroAimMode.OFF,
    ),
)

/**
 * Returns the first profile linked to [appQuery] (case-insensitive match against `linkedAppId`),
 * or falls back to [currentId], then the first profile in [profiles].
 */
fun resolveProfileForApp(
    profiles: List<TouchControllerProfile>,
    currentId: String,
    appQuery: String,
): TouchControllerProfile {
    val safeList = profiles.ifEmpty { defaultControllerProfiles() }
    val needle = appQuery.trim()
    if (needle.isNotEmpty()) {
        val linked = safeList.firstOrNull { p ->
            p.linkedAppId.isNotBlank() && (
                p.linkedAppId.equals(needle, ignoreCase = true) ||
                    needle.contains(p.linkedAppId, ignoreCase = true)
                )
        }
        if (linked != null) return linked
    }
    return safeList.firstOrNull { it.id == currentId } ?: safeList.first()
}

/**
 * Dependency-free pure-Kotlin codec for persisting [TouchControllerProfile] lists safely
 * (never touches `org.json`, so plain JVM unit tests run without Android framework stubs).
 */
object TouchControllerProfileCodec {
    private const val HEADER = "REACH_PAD_PROFILES_V1"

    private fun enc(raw: String): String =
        raw.replace("\\", "\\\\")
            .replace("\t", "\\t")
            .replace("\n", "\\n")
            .replace("\r", "\\r")
            .replace("=", "\\e")
            .replace(",", "\\c")
            .replace(";", "\\s")

    private fun dec(raw: String): String {
        val out = StringBuilder(raw.length)
        var i = 0
        while (i < raw.length) {
            val ch = raw[i]
            if (ch == '\\' && i + 1 < raw.length) {
                val next = raw[i + 1]
                when (next) {
                    '\\' -> out.append('\\')
                    't' -> out.append('\t')
                    'n' -> out.append('\n')
                    'r' -> out.append('\r')
                    'e' -> out.append('=')
                    'c' -> out.append(',')
                    's' -> out.append(';')
                    else -> out.append(next)
                }
                i += 2
            } else {
                out.append(ch)
                i += 1
            }
        }
        return out.toString()
    }

    fun encodeProfiles(profiles: List<TouchControllerProfile>): String {
        val sb = StringBuilder()
        sb.append(HEADER).append('\n')
        for (p in profiles) {
            val offsetsEncoded = p.controlOffsets.entries
                .filter { !it.value.isZero }
                .joinToString(";") { (id, off) ->
                    val c = off.clamped()
                    "${id.name}=${c.dxNorm},${c.dyNorm}"
                }
            sb.append(
                listOf(
                    enc(p.id),
                    enc(p.name),
                    enc(p.linkedAppId),
                    p.stickDeadzone.coerceIn(0.02f, 0.30f).toString(),
                    if (p.triggerLockLt) "1" else "0",
                    if (p.triggerLockRt) "1" else "0",
                    if (p.swapLeftStickAndDpad) "1" else "0",
                    if (p.swapRightStickAndFaceButtons) "1" else "0",
                    p.gyroMode.id,
                    p.gyroTarget.id,
                    p.gyroSensitivity.coerceIn(0.25f, 3.00f).toString(),
                    if (p.gyroInvertY) "1" else "0",
                    offsetsEncoded,
                ).joinToString("\t"),
            ).append('\n')
        }
        return sb.toString()
    }

    fun decodeProfiles(raw: String?): List<TouchControllerProfile> {
        if (raw.isNullOrBlank()) return defaultControllerProfiles()
        val lines = raw.lineSequence().map { it.trimEnd('\r') }.toList()
        if (lines.firstOrNull() != HEADER) return defaultControllerProfiles()

        val parsed = mutableListOf<TouchControllerProfile>()
        for (line in lines.drop(1)) {
            if (line.isBlank()) continue
            val cols = line.split('\t')
            if (cols.size < 12) continue
            val id = dec(cols[0]).trim()
            val name = dec(cols[1]).trim()
            if (id.isEmpty() || name.isEmpty()) continue
            val linkedAppId = dec(cols[2])
            val deadzone = cols[3].toFloatOrNull()?.coerceIn(0.02f, 0.30f) ?: 0.08f
            val lockLt = cols[4] == "1"
            val lockRt = cols[5] == "1"
            val swapLeft = cols[6] == "1"
            val swapRight = cols[7] == "1"
            val gyroMode = GyroAimMode.fromId(cols[8])
            val gyroTarget = GyroAimTarget.fromId(cols[9])
            val gyroSens = cols[10].toFloatOrNull()?.coerceIn(0.25f, 3.00f) ?: 1.0f
            val gyroInvertY = cols[11] == "1"
            val offsets = LinkedHashMap<VirtualControlId, ControlOffset>()
            if (cols.size >= 13 && cols[12].isNotBlank()) {
                for (entry in cols[12].split(';')) {
                    val eq = entry.indexOf('=')
                    if (eq <= 0) continue
                    val idName = entry.substring(0, eq)
                    val pairStr = entry.substring(eq + 1)
                    val comma = pairStr.indexOf(',')
                    if (comma <= 0) continue
                    val ctrlId = runCatching { VirtualControlId.valueOf(idName) }.getOrNull() ?: continue
                    val dx = pairStr.substring(0, comma).toFloatOrNull() ?: continue
                    val dy = pairStr.substring(comma + 1).toFloatOrNull() ?: continue
                    val off = ControlOffset(dx, dy).clamped()
                    if (!off.isZero) {
                        offsets[ctrlId] = off
                    }
                }
            }
            parsed.add(
                TouchControllerProfile(
                    id = id,
                    name = name,
                    linkedAppId = linkedAppId,
                    stickDeadzone = deadzone,
                    triggerLockLt = lockLt,
                    triggerLockRt = lockRt,
                    swapLeftStickAndDpad = swapLeft,
                    swapRightStickAndFaceButtons = swapRight,
                    gyroMode = gyroMode,
                    gyroTarget = gyroTarget,
                    gyroSensitivity = gyroSens,
                    gyroInvertY = gyroInvertY,
                    controlOffsets = offsets,
                ),
            )
        }
        return if (parsed.isEmpty()) defaultControllerProfiles() else parsed
    }
}
