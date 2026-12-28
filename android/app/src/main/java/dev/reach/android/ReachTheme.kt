package dev.reach.android

import android.app.Activity
import android.content.Context
import android.content.ContextWrapper
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ColumnScope
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.selection.toggleable
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.Button
import androidx.compose.material3.Card
import androidx.compose.material3.CardDefaults
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Shapes
import androidx.compose.material3.Surface
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.material3.Typography
import androidx.compose.material3.darkColorScheme
import androidx.compose.material3.lightColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.ReadOnlyComposable
import androidx.compose.runtime.SideEffect
import androidx.compose.runtime.staticCompositionLocalOf
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.platform.LocalView
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.core.view.WindowCompat

enum class ReachThemeMode(val id: String, val label: String) {
    DARK("dark", "Obsidian Dark"),
    LIGHT("light", "Crisp Light"),
    HIGH_CONTRAST("high_contrast", "High Contrast");

    companion object {
        fun fromId(id: String?): ReachThemeMode =
            entries.firstOrNull { it.id == id } ?: DARK
    }
}

enum class TrackpadCursorMode(val id: String, val label: String, val subtitle: String) {
    CENTERED_PAN("centered_pan", "Centered Pan", "Cursor stays centered while zoomed, stops cleanly at display edges with no void"),
    FREE_LOCAL("free_local", "Free Local", "Local virtual cursor glides over a steady desktop with 0 ms lag"),
    HOST_VIDEO("host_video", "Host Video", "Show Windows cursor inside video stream (switches live)");

    companion object {
        fun fromId(id: String?): TrackpadCursorMode =
            entries.firstOrNull { it.id == id } ?: CENTERED_PAN
    }
}

object ReachThemePrefs {
    private const val PREF_NAME = "reach_ui_prefs"
    private const val KEY_THEME_MODE = "theme_mode"
    private const val KEY_TRACKPAD_SENSITIVITY = "trackpad_sensitivity"
    private const val KEY_NATURAL_SCROLL = "natural_scroll"
    private const val KEY_AUTO_HIDE_TOOLBAR = "auto_hide_toolbar"
    private const val KEY_CURSOR_MODE = "trackpad_cursor_mode"
    private const val KEY_VIRTUAL_PAD_OPACITY = "virtual_gamepad_opacity"
    private const val KEY_VIRTUAL_PAD_SCALE = "virtual_gamepad_scale"
    private const val KEY_VIRTUAL_PAD_AUTO_HIDE = "virtual_gamepad_auto_hide"
    private const val KEY_VIRTUAL_PAD_HAPTICS = "virtual_gamepad_haptics"
    private const val KEY_ORIENTATION_LOCK = "orientation_lock"
    private const val KEY_RESOLUTION_PRESET = "resolution_preset"
    private const val KEY_MACRO_HAPTICS = "macro_haptics"
    private const val KEY_PIP_ENABLED = "pip_enabled"
    private const val KEY_STYLUS_PALM_REJECTION = "stylus_palm_rejection"
    private const val KEY_ACTIVE_CONTROLLER_PROFILE = "active_controller_profile_id"
    private const val KEY_CONTROLLER_PROFILES = "controller_profiles_v1"
    private const val KEY_MIC_PUSH_TO_TALK = "mic_push_to_talk"

    fun loadThemeMode(context: Context): ReachThemeMode {
        val raw = context.getSharedPreferences(PREF_NAME, Context.MODE_PRIVATE)
            .getString(KEY_THEME_MODE, ReachThemeMode.DARK.id)
        return ReachThemeMode.fromId(raw)
    }

    fun saveThemeMode(context: Context, mode: ReachThemeMode) {
        context.getSharedPreferences(PREF_NAME, Context.MODE_PRIVATE)
            .edit()
            .putString(KEY_THEME_MODE, mode.id)
            .apply()
    }

    fun loadTrackpadSensitivity(context: Context): Float =
        context.getSharedPreferences(PREF_NAME, Context.MODE_PRIVATE)
            .getFloat(KEY_TRACKPAD_SENSITIVITY, 1.0f)
            .coerceIn(0.5f, 2.5f)

    fun saveTrackpadSensitivity(context: Context, value: Float) {
        context.getSharedPreferences(PREF_NAME, Context.MODE_PRIVATE)
            .edit()
            .putFloat(KEY_TRACKPAD_SENSITIVITY, value.coerceIn(0.5f, 2.5f))
            .apply()
    }

    fun loadNaturalScroll(context: Context): Boolean =
        context.getSharedPreferences(PREF_NAME, Context.MODE_PRIVATE)
            .getBoolean(KEY_NATURAL_SCROLL, true)

    fun saveNaturalScroll(context: Context, enabled: Boolean) {
        context.getSharedPreferences(PREF_NAME, Context.MODE_PRIVATE)
            .edit()
            .putBoolean(KEY_NATURAL_SCROLL, enabled)
            .apply()
    }

    fun loadAutoHideToolbar(context: Context): Boolean =
        context.getSharedPreferences(PREF_NAME, Context.MODE_PRIVATE)
            .getBoolean(KEY_AUTO_HIDE_TOOLBAR, true)

    fun saveAutoHideToolbar(context: Context, enabled: Boolean) {
        context.getSharedPreferences(PREF_NAME, Context.MODE_PRIVATE)
            .edit()
            .putBoolean(KEY_AUTO_HIDE_TOOLBAR, enabled)
            .apply()
    }

    fun loadCursorMode(context: Context): TrackpadCursorMode {
        val raw = context.getSharedPreferences(PREF_NAME, Context.MODE_PRIVATE)
            .getString(KEY_CURSOR_MODE, TrackpadCursorMode.CENTERED_PAN.id)
        return TrackpadCursorMode.fromId(raw)
    }

    fun saveCursorMode(context: Context, mode: TrackpadCursorMode) {
        context.getSharedPreferences(PREF_NAME, Context.MODE_PRIVATE)
            .edit()
            .putString(KEY_CURSOR_MODE, mode.id)
            .apply()
    }

    fun loadVirtualGamepadOpacity(context: Context): Float =
        context.getSharedPreferences(PREF_NAME, Context.MODE_PRIVATE)
            .getFloat(KEY_VIRTUAL_PAD_OPACITY, 0.65f)
            .coerceIn(0.20f, 1.00f)

    fun saveVirtualGamepadOpacity(context: Context, value: Float) {
        context.getSharedPreferences(PREF_NAME, Context.MODE_PRIVATE)
            .edit()
            .putFloat(KEY_VIRTUAL_PAD_OPACITY, value.coerceIn(0.20f, 1.00f))
            .apply()
    }

    fun loadVirtualGamepadScale(context: Context): Float =
        context.getSharedPreferences(PREF_NAME, Context.MODE_PRIVATE)
            .getFloat(KEY_VIRTUAL_PAD_SCALE, 1.00f)
            .coerceIn(0.70f, 1.40f)

    fun saveVirtualGamepadScale(context: Context, value: Float) {
        context.getSharedPreferences(PREF_NAME, Context.MODE_PRIVATE)
            .edit()
            .putFloat(KEY_VIRTUAL_PAD_SCALE, value.coerceIn(0.70f, 1.40f))
            .apply()
    }

    fun loadVirtualGamepadAutoHide(context: Context): Boolean =
        context.getSharedPreferences(PREF_NAME, Context.MODE_PRIVATE)
            .getBoolean(KEY_VIRTUAL_PAD_AUTO_HIDE, true)

    fun saveVirtualGamepadAutoHide(context: Context, enabled: Boolean) {
        context.getSharedPreferences(PREF_NAME, Context.MODE_PRIVATE)
            .edit()
            .putBoolean(KEY_VIRTUAL_PAD_AUTO_HIDE, enabled)
            .apply()
    }

    fun loadVirtualGamepadHaptics(context: Context): Boolean =
        context.getSharedPreferences(PREF_NAME, Context.MODE_PRIVATE)
            .getBoolean(KEY_VIRTUAL_PAD_HAPTICS, true)

    fun saveVirtualGamepadHaptics(context: Context, enabled: Boolean) {
        context.getSharedPreferences(PREF_NAME, Context.MODE_PRIVATE)
            .edit()
            .putBoolean(KEY_VIRTUAL_PAD_HAPTICS, enabled)
            .apply()
    }

    fun loadOrientationLock(context: Context): OrientationLockMode {
        val raw = context.getSharedPreferences(PREF_NAME, Context.MODE_PRIVATE)
            .getString(KEY_ORIENTATION_LOCK, OrientationLockMode.AUTO.id)
        return OrientationLockMode.fromId(raw)
    }

    fun saveOrientationLock(context: Context, mode: OrientationLockMode) {
        context.getSharedPreferences(PREF_NAME, Context.MODE_PRIVATE)
            .edit()
            .putString(KEY_ORIENTATION_LOCK, mode.id)
            .apply()
    }

    fun loadResolutionPreset(context: Context): ResolutionPreset {
        val raw = context.getSharedPreferences(PREF_NAME, Context.MODE_PRIVATE)
            .getString(KEY_RESOLUTION_PRESET, ResolutionPreset.NATIVE_FIT.id)
        return ResolutionPreset.fromId(raw)
    }

    fun saveResolutionPreset(context: Context, preset: ResolutionPreset) {
        context.getSharedPreferences(PREF_NAME, Context.MODE_PRIVATE)
            .edit()
            .putString(KEY_RESOLUTION_PRESET, preset.id)
            .apply()
    }

    fun loadMacroHaptics(context: Context): Boolean =
        context.getSharedPreferences(PREF_NAME, Context.MODE_PRIVATE)
            .getBoolean(KEY_MACRO_HAPTICS, true)

    fun saveMacroHaptics(context: Context, enabled: Boolean) {
        context.getSharedPreferences(PREF_NAME, Context.MODE_PRIVATE)
            .edit()
            .putBoolean(KEY_MACRO_HAPTICS, enabled)
            .apply()
    }

    fun loadPipEnabled(context: Context): Boolean =
        context.getSharedPreferences(PREF_NAME, Context.MODE_PRIVATE)
            .getBoolean(KEY_PIP_ENABLED, true)

    fun savePipEnabled(context: Context, enabled: Boolean) {
        context.getSharedPreferences(PREF_NAME, Context.MODE_PRIVATE)
            .edit()
            .putBoolean(KEY_PIP_ENABLED, enabled)
            .apply()
    }

    fun loadStylusPalmRejection(context: Context): Boolean =
        context.getSharedPreferences(PREF_NAME, Context.MODE_PRIVATE)
            .getBoolean(KEY_STYLUS_PALM_REJECTION, true)

    fun saveStylusPalmRejection(context: Context, enabled: Boolean) {
        context.getSharedPreferences(PREF_NAME, Context.MODE_PRIVATE)
            .edit()
            .putBoolean(KEY_STYLUS_PALM_REJECTION, enabled)
            .apply()
    }

    fun loadActiveControllerProfileId(context: Context): String =
        context.getSharedPreferences(PREF_NAME, Context.MODE_PRIVATE)
            .getString(KEY_ACTIVE_CONTROLLER_PROFILE, "default")
            .orEmpty()
            .ifBlank { "default" }

    fun saveActiveControllerProfileId(context: Context, id: String) {
        context.getSharedPreferences(PREF_NAME, Context.MODE_PRIVATE)
            .edit()
            .putString(KEY_ACTIVE_CONTROLLER_PROFILE, id)
            .apply()
    }

    fun loadControllerProfiles(context: Context): List<TouchControllerProfile> {
        val raw = context.getSharedPreferences(PREF_NAME, Context.MODE_PRIVATE)
            .getString(KEY_CONTROLLER_PROFILES, null)
        return TouchControllerProfileCodec.decodeProfiles(raw)
    }

    fun saveControllerProfiles(context: Context, profiles: List<TouchControllerProfile>) {
        context.getSharedPreferences(PREF_NAME, Context.MODE_PRIVATE)
            .edit()
            .putString(KEY_CONTROLLER_PROFILES, TouchControllerProfileCodec.encodeProfiles(profiles))
            .apply()
    }

    fun loadMicPushToTalk(context: Context): Boolean =
        context.getSharedPreferences(PREF_NAME, Context.MODE_PRIVATE)
            .getBoolean(KEY_MIC_PUSH_TO_TALK, false)

    fun saveMicPushToTalk(context: Context, enabled: Boolean) {
        context.getSharedPreferences(PREF_NAME, Context.MODE_PRIVATE)
            .edit()
            .putBoolean(KEY_MIC_PUSH_TO_TALK, enabled)
            .apply()
    }
}

data class ReachExtendedColors(
    val online: Color,
    val onlineContainer: Color,
    val onOnlineContainer: Color,
    val warning: Color,
    val warningContainer: Color,
    val onWarningContainer: Color,
    val cardBorder: Color,
    val cardBorderWidth: Dp,
    val glassSurface: Color,
    val glassBorder: Color,
    val onGlass: Color,
    val onGlassMuted: Color,
    val subtleSurface: Color,
    val isDark: Boolean,
)

private val DarkPalette = darkColorScheme(
    primary = Color(0xFF60A5FA),
    onPrimary = Color(0xFF041326),
    primaryContainer = Color(0xFF172E4E),
    onPrimaryContainer = Color(0xFFDBEAFE),
    secondary = Color(0xFF34D399),
    onSecondary = Color(0xFF042218),
    secondaryContainer = Color(0xFF103428),
    onSecondaryContainer = Color(0xFFD1FAE5),
    background = Color(0xFF090D14),
    onBackground = Color(0xFFE6EDF6),
    surface = Color(0xFF111824),
    onSurface = Color(0xFFE6EDF6),
    surfaceVariant = Color(0xFF182233),
    onSurfaceVariant = Color(0xFFA8B7CB),
    outline = Color(0xFF2B394F),
    error = Color(0xFFF87171),
    onError = Color(0xFF2A0707),
    errorContainer = Color(0xFF47161B),
    onErrorContainer = Color(0xFFFEE2E2),
)

private val LightPalette = lightColorScheme(
    primary = Color(0xFF1D4ED8),
    onPrimary = Color(0xFFFFFFFF),
    primaryContainer = Color(0xFFDBEAFE),
    onPrimaryContainer = Color(0xFF0F295C),
    secondary = Color(0xFF047857),
    onSecondary = Color(0xFFFFFFFF),
    secondaryContainer = Color(0xFFD1FAE5),
    onSecondaryContainer = Color(0xFF064E3B),
    background = Color(0xFFF4F7FB),
    onBackground = Color(0xFF0F172A),
    surface = Color(0xFFFFFFFF),
    onSurface = Color(0xFF0F172A),
    surfaceVariant = Color(0xFFE8EEF7),
    onSurfaceVariant = Color(0xFF475569),
    outline = Color(0xFFCBD5E1),
    error = Color(0xFFDC2626),
    onError = Color(0xFFFFFFFF),
    errorContainer = Color(0xFFFEE2E2),
    onErrorContainer = Color(0xFF7F1D1D),
)

private val HighContrastPalette = darkColorScheme(
    primary = Color(0xFF7DD3FC),
    onPrimary = Color(0xFF000000),
    primaryContainer = Color(0xFF0B2E46),
    onPrimaryContainer = Color(0xFFFFFFFF),
    secondary = Color(0xFF6EE7B7),
    onSecondary = Color(0xFF000000),
    secondaryContainer = Color(0xFF053322),
    onSecondaryContainer = Color(0xFFFFFFFF),
    background = Color(0xFF000000),
    onBackground = Color(0xFFFFFFFF),
    surface = Color(0xFF0D1117),
    onSurface = Color(0xFFFFFFFF),
    surfaceVariant = Color(0xFF161D27),
    onSurfaceVariant = Color(0xFFE5EDF7),
    outline = Color(0xFF7DD3FC),
    error = Color(0xFFFF8A8A),
    onError = Color(0xFF000000),
    errorContainer = Color(0xFF4A0D0D),
    onErrorContainer = Color(0xFFFFFFFF),
)

private val DarkExtended = ReachExtendedColors(
    online = Color(0xFF34D399),
    onlineContainer = Color(0xFF103428),
    onOnlineContainer = Color(0xFFA7F3D0),
    warning = Color(0xFFFBBF24),
    warningContainer = Color(0xFF3B2C0E),
    onWarningContainer = Color(0xFFFDE68A),
    cardBorder = Color(0xFF243044),
    cardBorderWidth = 1.dp,
    glassSurface = Color(0xD90E1520),
    glassBorder = Color(0xFF314159),
    onGlass = Color(0xFFF1F5F9),
    onGlassMuted = Color(0xFFA9B9CF),
    subtleSurface = Color(0xFF151E2C),
    isDark = true,
)

private val LightExtended = ReachExtendedColors(
    online = Color(0xFF059669),
    onlineContainer = Color(0xFFD1FAE5),
    onOnlineContainer = Color(0xFF065F46),
    warning = Color(0xFFD97706),
    warningContainer = Color(0xFFFEF3C7),
    onWarningContainer = Color(0xFF78350F),
    cardBorder = Color(0xFFD7E0EC),
    cardBorderWidth = 1.dp,
    glassSurface = Color(0xD90F172A),
    glassBorder = Color(0xFF334155),
    onGlass = Color(0xFFF8FAFC),
    onGlassMuted = Color(0xFFCBD5E1),
    subtleSurface = Color(0xFFEEF3FA),
    isDark = false,
)

private val HighContrastExtended = ReachExtendedColors(
    online = Color(0xFF6EE7B7),
    onlineContainer = Color(0xFF063A27),
    onOnlineContainer = Color(0xFFFFFFFF),
    warning = Color(0xFFFDE047),
    warningContainer = Color(0xFF3F3200),
    onWarningContainer = Color(0xFFFFFFFF),
    cardBorder = Color(0xFF7DD3FC),
    cardBorderWidth = 2.dp,
    glassSurface = Color(0xF0000000),
    glassBorder = Color(0xFF7DD3FC),
    onGlass = Color(0xFFFFFFFF),
    onGlassMuted = Color(0xFFE2E8F0),
    subtleSurface = Color(0xFF121821),
    isDark = true,
)

val LocalReachColors = staticCompositionLocalOf { DarkExtended }

val ReachColors: ReachExtendedColors
    @Composable
    @ReadOnlyComposable
    get() = LocalReachColors.current

private val ReachTypography = Typography(
    titleLarge = TextStyle(fontSize = 20.sp, fontWeight = FontWeight.Bold, letterSpacing = (-0.2).sp),
    titleMedium = TextStyle(fontSize = 16.sp, fontWeight = FontWeight.SemiBold),
    titleSmall = TextStyle(fontSize = 14.sp, fontWeight = FontWeight.SemiBold),
    bodyLarge = TextStyle(fontSize = 15.sp, lineHeight = 22.sp),
    bodyMedium = TextStyle(fontSize = 14.sp, lineHeight = 20.sp),
    bodySmall = TextStyle(fontSize = 12.sp, lineHeight = 17.sp),
    labelLarge = TextStyle(fontSize = 13.sp, fontWeight = FontWeight.SemiBold),
    labelMedium = TextStyle(fontSize = 12.sp, fontWeight = FontWeight.Medium),
    labelSmall = TextStyle(fontSize = 11.sp, fontWeight = FontWeight.Medium),
)

private val ReachShapes = Shapes(
    extraSmall = RoundedCornerShape(8.dp),
    small = RoundedCornerShape(10.dp),
    medium = RoundedCornerShape(14.dp),
    large = RoundedCornerShape(18.dp),
    extraLarge = RoundedCornerShape(24.dp),
)

private tailrec fun Context.findThemeActivity(): Activity? = when (this) {
    is Activity -> this
    is ContextWrapper -> baseContext.findThemeActivity()
    else -> null
}

@Composable
fun ReachTheme(
    mode: ReachThemeMode,
    content: @Composable () -> Unit,
) {
    val scheme = when (mode) {
        ReachThemeMode.DARK -> DarkPalette
        ReachThemeMode.LIGHT -> LightPalette
        ReachThemeMode.HIGH_CONTRAST -> HighContrastPalette
    }
    val extended = when (mode) {
        ReachThemeMode.DARK -> DarkExtended
        ReachThemeMode.LIGHT -> LightExtended
        ReachThemeMode.HIGH_CONTRAST -> HighContrastExtended
    }

    val view = LocalView.current
    if (!view.isInEditMode) {
        SideEffect {
            val window = view.context.findThemeActivity()?.window
            if (window != null) {
                val controller = WindowCompat.getInsetsController(window, view)
                controller.isAppearanceLightStatusBars = !extended.isDark
                controller.isAppearanceLightNavigationBars = !extended.isDark
            }
        }
    }

    CompositionLocalProvider(LocalReachColors provides extended) {
        MaterialTheme(
            colorScheme = scheme,
            typography = ReachTypography,
            shapes = ReachShapes,
            content = content,
        )
    }
}

@Composable
fun ReachSectionCard(
    title: String,
    modifier: Modifier = Modifier,
    subtitle: String? = null,
    icon: ImageVector? = null,
    badge: (@Composable () -> Unit)? = null,
    content: @Composable ColumnScope.() -> Unit,
) {
    val ext = ReachColors
    Card(
        modifier = modifier.fillMaxWidth(),
        shape = MaterialTheme.shapes.large,
        colors = CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.surface),
        border = BorderStroke(ext.cardBorderWidth, ext.cardBorder),
    ) {
        Column(modifier = Modifier.padding(16.dp)) {
            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .semantics { heading() },
                horizontalArrangement = Arrangement.SpaceBetween,
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Row(
                    modifier = Modifier.weight(1f),
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    if (icon != null) {
                        Icon(
                            imageVector = icon,
                            contentDescription = null,
                            tint = MaterialTheme.colorScheme.primary,
                            modifier = Modifier.size(20.dp),
                        )
                        Spacer(Modifier.width(8.dp))
                    }
                    Column(modifier = Modifier.weight(1f)) {
                        Text(
                            text = title,
                            style = MaterialTheme.typography.titleMedium,
                            color = MaterialTheme.colorScheme.onSurface,
                        )
                        if (!subtitle.isNullOrBlank()) {
                            Text(
                                text = subtitle,
                                style = MaterialTheme.typography.bodySmall,
                                color = MaterialTheme.colorScheme.onSurfaceVariant,
                            )
                        }
                    }
                }
                if (badge != null) {
                    Spacer(Modifier.width(8.dp))
                    badge()
                }
            }
            Spacer(Modifier.height(12.dp))
            content()
        }
    }
}

@Composable
fun ReachStatusPill(
    label: String,
    color: Color,
    containerColor: Color,
    modifier: Modifier = Modifier,
    icon: ImageVector? = null,
    contentDescriptionText: String? = null,
) {
    Surface(
        modifier = modifier.semantics {
            if (contentDescriptionText != null) {
                contentDescription = contentDescriptionText
            }
        },
        shape = RoundedCornerShape(999.dp),
        color = containerColor,
        border = BorderStroke(1.dp, color.copy(alpha = 0.45f)),
    ) {
        Row(
            modifier = Modifier.padding(horizontal = 10.dp, vertical = 4.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(5.dp),
        ) {
            if (icon != null) {
                Icon(
                    imageVector = icon,
                    contentDescription = null,
                    tint = color,
                    modifier = Modifier.size(13.dp),
                )
            }
            Text(
                text = label,
                style = MaterialTheme.typography.labelSmall,
                fontWeight = FontWeight.SemiBold,
                color = color,
                maxLines = 1,
            )
        }
    }
}

@Composable
fun ReachToggleRow(
    title: String,
    checked: Boolean,
    onCheckedChange: (Boolean) -> Unit,
    modifier: Modifier = Modifier,
    subtitle: String? = null,
    enabled: Boolean = true,
) {
    Row(
        modifier = modifier
            .fillMaxWidth()
            .heightIn(min = 52.dp)
            .toggleable(
                value = checked,
                enabled = enabled,
                role = Role.Switch,
                onValueChange = onCheckedChange,
            )
            .padding(vertical = 6.dp),
        horizontalArrangement = Arrangement.SpaceBetween,
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Column(modifier = Modifier.weight(1f).padding(end = 12.dp)) {
            Text(
                text = title,
                style = MaterialTheme.typography.bodyMedium,
                fontWeight = FontWeight.Medium,
                color = if (enabled) MaterialTheme.colorScheme.onSurface else MaterialTheme.colorScheme.onSurfaceVariant,
            )
            if (!subtitle.isNullOrBlank()) {
                Text(
                    text = subtitle,
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
        }
        Switch(
            checked = checked,
            onCheckedChange = null,
            enabled = enabled,
        )
    }
}

@Composable
fun ReachEmptyState(
    icon: ImageVector,
    title: String,
    message: String,
    modifier: Modifier = Modifier,
    actionLabel: String? = null,
    onAction: (() -> Unit)? = null,
) {
    val ext = ReachColors
    Surface(
        modifier = modifier.fillMaxWidth(),
        shape = MaterialTheme.shapes.medium,
        color = ext.subtleSurface,
        border = BorderStroke(1.dp, ext.cardBorder),
    ) {
        Column(
            modifier = Modifier.padding(horizontal = 20.dp, vertical = 22.dp),
            horizontalAlignment = Alignment.CenterHorizontally,
            verticalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            Icon(
                imageVector = icon,
                contentDescription = null,
                tint = MaterialTheme.colorScheme.primary,
                modifier = Modifier.size(32.dp),
            )
            Text(
                text = title,
                style = MaterialTheme.typography.titleSmall,
                color = MaterialTheme.colorScheme.onSurface,
                textAlign = TextAlign.Center,
            )
            Text(
                text = message,
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
                textAlign = TextAlign.Center,
            )
            if (actionLabel != null && onAction != null) {
                Spacer(Modifier.height(4.dp))
                Button(onClick = onAction, modifier = Modifier.heightIn(min = 48.dp)) {
                    Text(actionLabel)
                }
            }
        }
    }
}
