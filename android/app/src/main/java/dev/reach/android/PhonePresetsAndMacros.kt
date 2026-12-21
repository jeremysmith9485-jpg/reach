package dev.reach.android

import kotlin.math.roundToInt

enum class OrientationLockMode(
    val id: String,
    val label: String,
    val subtitle: String,
) {
    AUTO("auto", "Auto", "Follow phone or tablet rotation"),
    LANDSCAPE("landscape", "Landscape", "Lock stream to widescreen landscape"),
    PORTRAIT("portrait", "Portrait", "Lock stream to vertical portrait");

    companion object {
        fun fromId(id: String?): OrientationLockMode =
            entries.firstOrNull { it.id == id } ?: AUTO
    }
}

enum class ResolutionPreset(
    val id: String,
    val label: String,
    val subtitle: String,
    val shortSideCapPx: Int,
    val longSideCapPx: Int,
) {
    NATIVE_FIT("native_fit", "Native Fit", "Match exact screen resolution", 0, 0),
    CRISP_1080P("crisp_1080p", "Crisp 1080p", "1080p cap matching your device aspect ratio", 1080, 2560),
    FAST_720P("fast_720p", "Fast 720p", "720p cap for fast cellular & readable phone UI", 720, 1680);

    companion object {
        fun fromId(id: String?): ResolutionPreset =
            entries.firstOrNull { it.id == id } ?: NATIVE_FIT
    }
}

data class PresetViewport(
    val widthPx: Int,
    val heightPx: Int,
    val effectiveDensityDpi: Int,
    val scaleFactor: Float,
)

private fun roundEven(value: Float): Int = ((value / 2f).roundToInt() * 2)

fun computePresetViewport(
    widthPx: Int,
    heightPx: Int,
    densityDpi: Int,
    preset: ResolutionPreset,
): PresetViewport {
    val safeW = widthPx.coerceAtLeast(1)
    val safeH = heightPx.coerceAtLeast(1)
    val safeDpi = densityDpi.coerceAtLeast(120)

    val scale = if (preset.shortSideCapPx <= 0) {
        1.0f
    } else {
        val shortSide = minOf(safeW, safeH)
        val longSide = maxOf(safeW, safeH)
        minOf(
            1.0f,
            preset.shortSideCapPx.toFloat() / shortSide.toFloat(),
            preset.longSideCapPx.toFloat() / longSide.toFloat(),
        )
    }

    val outW = roundEven(safeW * scale).coerceIn(640, 7680) and 1.inv()
    val outH = roundEven(safeH * scale).coerceIn(480, 4320) and 1.inv()
    val effDpi = (safeDpi * scale).roundToInt().coerceIn(120, 960)
    return PresetViewport(
        widthPx = outW,
        heightPx = outH,
        effectiveDensityDpi = effDpi,
        scaleFactor = scale,
    )
}

enum class SessionMacro(
    val id: String,
    val label: String,
    val accessibleName: String,
    val hidChord: List<UInt>,
    val syncClipboardFirst: Boolean = false,
) {
    ALT_TAB("alt_tab", "Alt+Tab", "Switch window Alt Tab", listOf(0xE2u, 0x2Bu)),
    WIN_D("win_d", "Win+D", "Show desktop Windows D", listOf(0xE3u, 0x07u)),
    WIN_TAB("win_tab", "Win+Tab", "Task view Windows Tab", listOf(0xE3u, 0x2Bu)),
    CTRL_ALT_DEL("ctrl_alt_del", "Ctrl+Alt+Del", "Send Control Alt Delete", listOf(0xE0u, 0xE2u, 0x4Cu)),
    PASTE("paste", "Paste", "Sync clipboard and paste Control V", listOf(0xE0u, 0x19u), syncClipboardFirst = true),
}
