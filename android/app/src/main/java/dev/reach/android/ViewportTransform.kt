package dev.reach.android

import android.graphics.Matrix
import android.view.TextureView
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import kotlin.math.max
import kotlin.math.min

/**
 * Fraction of the portrait session viewport reserved for the top-locked gaming screen
 * when the on-screen virtual Xbox gamepad is visible (matches `VirtualGamepadController.kt`).
 */
const val PORTRAIT_HANDHELD_TOP_FRACTION: Float = 0.50f

/**
 * Returns true when the Android session should lock its stream flush to the top of the screen
 * above the portrait virtual gamepad deck like a handheld gaming console.
 */
fun isPortraitHandheldMode(
    viewportW: Int,
    viewportH: Int,
    virtualGamepadVisible: Boolean,
): Boolean = virtualGamepadVisible && viewportW > 0 && viewportH > viewportW

/**
 * Returns true on compact portrait phones (width < 600dp in vertical orientation), excluding
 * tablets where centered/full-screen behavior is preferred.
 */
fun isPortraitPhoneLayout(
    viewportW: Int,
    viewportH: Int,
    density: Float,
): Boolean =
    viewportW > 0 && viewportH > viewportW && (viewportW / density.coerceAtLeast(1f)) < 600f

/**
 * Resolves the top-locked viewport height fraction in vertical orientation:
 * - Portrait virtual gamepad handheld mode -> [PORTRAIT_HANDHELD_TOP_FRACTION] (`0.50f`).
 * - Vertical phone with soft keyboard open -> fits cleanly above keyboard + Quick-Keys bar.
 * - Vertical phone with keyboard closed -> `1.0f` (keeps video flush to top edge of screen).
 * - Landscape or portrait tablet without gamepad -> `null` (standard centered viewport).
 */
fun computePortraitTopLockFraction(
    viewportW: Int,
    viewportH: Int,
    density: Float,
    virtualGamepadVisible: Boolean,
    imeInsetPx: Int,
    keysBarHeightPx: Int,
): Float? {
    if (viewportW <= 0 || viewportH <= viewportW) return null
    if (virtualGamepadVisible) return PORTRAIT_HANDHELD_TOP_FRACTION
    if (!isPortraitPhoneLayout(viewportW, viewportH, density)) return null
    if (imeInsetPx > 0) {
        val reserved = (imeInsetPx + keysBarHeightPx).coerceAtLeast(0)
        val availH = (viewportH - reserved).coerceAtLeast((viewportH * 0.25f).toInt())
        return (availH.toFloat() / viewportH.toFloat()).coerceIn(0.25f, 0.85f)
    }
    return 1.0f
}

/**
 * Current viewport zoom & pan transform applied to the remote desktop video surface.
 *
 * `panX` and `panY` are in view-pixel offsets relative to the centered aspect-fitted video rect
 * (or relative to `top = 0f` when `topLockFraction` is active).
 */
data class ViewportTransform(
    val zoom: Float = 1f,
    val panX: Float = 0f,
    val panY: Float = 0f,
) {
    val isZoomed: Boolean
        get() = zoom > ZOOM_ACTIVE_EPSILON

    companion object {
        const val MIN_ZOOM: Float = 1f
        const val MAX_ZOOM: Float = 5f
        const val ZOOM_ACTIVE_EPSILON: Float = 1.01f
        const val ZOOM_SNAP_RESET_THRESHOLD: Float = 1.04f
    }
}

/**
 * Resolved position and dimensions of the rendered video quad inside the viewport view.
 */
data class VideoRect(
    val left: Float,
    val top: Float,
    val width: Float,
    val height: Float,
    val baseWidth: Float,
    val baseHeight: Float,
    val maxPanX: Float,
    val maxPanY: Float,
    val clampedPanX: Float,
    val clampedPanY: Float,
)

/**
 * Pure Kotlin viewport math shared between [ViewportTransformController], [ReachInputOverlayView],
 * and JVM unit tests.
 */
object ViewportGeometry {
    fun computeVideoRect(
        viewW: Float,
        viewH: Float,
        streamW: Int,
        streamH: Int,
        transform: ViewportTransform,
        allowOverscroll: Boolean = false,
        topLockFraction: Float? = null,
    ): VideoRect {
        val vw = viewW.coerceAtLeast(1f)
        val vh = viewH.coerceAtLeast(1f)
        val lockFrac = topLockFraction?.coerceIn(0.20f, 1.0f)
        val fitH = if (lockFrac != null) (vh * lockFrac).coerceAtLeast(1f) else vh

        val baseW: Float
        val baseH: Float
        if (streamW > 0 && streamH > 0) {
            val viewRatio = vw / fitH
            val videoRatio = streamW.toFloat() / streamH.toFloat()
            if (videoRatio > viewRatio) {
                baseW = vw
                baseH = vw / videoRatio
            } else {
                baseH = fitH
                baseW = fitH * videoRatio
            }
        } else {
            baseW = vw
            baseH = fitH
        }

        val clampedZoom = transform.zoom.coerceIn(ViewportTransform.MIN_ZOOM, ViewportTransform.MAX_ZOOM)
        val scaledW = baseW * clampedZoom
        val scaledH = baseH * clampedZoom

        if (lockFrac != null) {
            val maxPanX = max(0f, (scaledW - vw) * 0.5f)
            val maxPanY = max(0f, scaledH - fitH)
            val panX = if (clampedZoom <= 1.001f) 0f else transform.panX.coerceIn(-maxPanX, maxPanX)
            val panY = if (clampedZoom <= 1.001f || scaledH <= fitH) 0f else transform.panY.coerceIn(-maxPanY, 0f)
            val left = vw * 0.5f + panX - scaledW * 0.5f
            val top = panY
            return VideoRect(
                left = left,
                top = top,
                width = scaledW,
                height = scaledH,
                baseWidth = baseW,
                baseHeight = baseH,
                maxPanX = maxPanX,
                maxPanY = maxPanY,
                clampedPanX = panX,
                clampedPanY = panY,
            )
        }

        val maxPanX = if (allowOverscroll) scaledW * 0.5f else max(0f, (scaledW - vw) * 0.5f)
        val maxPanY = if (allowOverscroll) scaledH * 0.5f else max(0f, (scaledH - vh) * 0.5f)
        val panX = if (!allowOverscroll && clampedZoom <= 1.001f) 0f else transform.panX.coerceIn(-maxPanX, maxPanX)
        val panY = if (!allowOverscroll && clampedZoom <= 1.001f) 0f else transform.panY.coerceIn(-maxPanY, maxPanY)
        val left = vw * 0.5f + panX - scaledW * 0.5f
        val top = vh * 0.5f + panY - scaledH * 0.5f

        return VideoRect(
            left = left,
            top = top,
            width = scaledW,
            height = scaledH,
            baseWidth = baseW,
            baseHeight = baseH,
            maxPanX = maxPanX,
            maxPanY = maxPanY,
            clampedPanX = panX,
            clampedPanY = panY,
        )
    }

    fun clamp(
        current: ViewportTransform,
        viewW: Float,
        viewH: Float,
        streamW: Int,
        streamH: Int,
        allowOverscroll: Boolean = false,
        topLockFraction: Float? = null,
    ): ViewportTransform {
        val z = current.zoom.coerceIn(ViewportTransform.MIN_ZOOM, ViewportTransform.MAX_ZOOM)
        val effectiveOverscroll = allowOverscroll && topLockFraction == null
        if (!effectiveOverscroll && z <= 1.001f) {
            return ViewportTransform(ViewportTransform.MIN_ZOOM, 0f, 0f)
        }
        val rect = computeVideoRect(
            viewW = viewW,
            viewH = viewH,
            streamW = streamW,
            streamH = streamH,
            transform = current.copy(zoom = z),
            allowOverscroll = effectiveOverscroll,
            topLockFraction = topLockFraction,
        )
        return ViewportTransform(z, rect.clampedPanX, rect.clampedPanY)
    }

    fun centerOnCursor(
        zoom: Float,
        viewW: Float,
        viewH: Float,
        streamW: Int,
        streamH: Int,
        cursorX: Float,
        cursorY: Float,
        allowOverscroll: Boolean = false,
        topLockFraction: Float? = null,
    ): ViewportTransform {
        val clampedZoom = zoom.coerceIn(ViewportTransform.MIN_ZOOM, ViewportTransform.MAX_ZOOM)
        val effectiveOverscroll = allowOverscroll && topLockFraction == null
        val rect = computeVideoRect(
            viewW = viewW,
            viewH = viewH,
            streamW = streamW,
            streamH = streamH,
            transform = ViewportTransform(clampedZoom, 0f, 0f),
            allowOverscroll = effectiveOverscroll,
            topLockFraction = topLockFraction,
        )
        val cx = cursorX.coerceIn(0f, 1f)
        val cy = cursorY.coerceIn(0f, 1f)
        val panX = (0.5f - cx) * rect.width
        val panY = if (topLockFraction != null) {
            val fitH = viewH * topLockFraction
            fitH * 0.5f - cy * rect.height
        } else {
            (0.5f - cy) * rect.height
        }
        return clamp(
            current = ViewportTransform(clampedZoom, panX, panY),
            viewW = viewW,
            viewH = viewH,
            streamW = streamW,
            streamH = streamH,
            allowOverscroll = effectiveOverscroll,
            topLockFraction = topLockFraction,
        )
    }

    fun normalizedToViewCoords(
        nx: Float,
        ny: Float,
        viewW: Float,
        viewH: Float,
        streamW: Int,
        streamH: Int,
        transform: ViewportTransform,
        allowOverscroll: Boolean = false,
        topLockFraction: Float? = null,
    ): Pair<Float, Float> {
        val rect = computeVideoRect(
            viewW = viewW,
            viewH = viewH,
            streamW = streamW,
            streamH = streamH,
            transform = transform,
            allowOverscroll = allowOverscroll && topLockFraction == null,
            topLockFraction = topLockFraction,
        )
        val sx = rect.left + nx.coerceIn(0f, 1f) * rect.width
        val sy = rect.top + ny.coerceIn(0f, 1f) * rect.height
        return sx to sy
    }

    fun applyPinchAndPan(
        current: ViewportTransform,
        viewW: Float,
        viewH: Float,
        streamW: Int,
        streamH: Int,
        oldFocalX: Float,
        oldFocalY: Float,
        newFocalX: Float,
        newFocalY: Float,
        scaleFactor: Float,
        allowOverscroll: Boolean = false,
        topLockFraction: Float? = null,
    ): ViewportTransform {
        val effectiveOverscroll = allowOverscroll && topLockFraction == null
        val safeScale = scaleFactor.coerceIn(0.5f, 2.0f)
        val oldZoom = current.zoom.coerceIn(ViewportTransform.MIN_ZOOM, ViewportTransform.MAX_ZOOM)
        val newZoom = (oldZoom * safeScale).coerceIn(ViewportTransform.MIN_ZOOM, ViewportTransform.MAX_ZOOM)
        if (!effectiveOverscroll && newZoom <= 1.001f) {
            return ViewportTransform(ViewportTransform.MIN_ZOOM, 0f, 0f)
        }

        val ratio = newZoom / oldZoom
        val centerX = viewW * 0.5f
        val rawPanX = (newFocalX - centerX) - ratio * (oldFocalX - centerX - current.panX)
        val rawPanY = if (topLockFraction != null) {
            newFocalY - ratio * (oldFocalY - current.panY)
        } else {
            val centerY = viewH * 0.5f
            (newFocalY - centerY) - ratio * (oldFocalY - centerY - current.panY)
        }

        val rect = computeVideoRect(
            viewW = viewW,
            viewH = viewH,
            streamW = streamW,
            streamH = streamH,
            transform = ViewportTransform(newZoom, rawPanX, rawPanY),
            allowOverscroll = effectiveOverscroll,
            topLockFraction = topLockFraction,
        )
        return ViewportTransform(newZoom, rect.clampedPanX, rect.clampedPanY)
    }

    fun panBy(
        current: ViewportTransform,
        viewW: Float,
        viewH: Float,
        streamW: Int,
        streamH: Int,
        dx: Float,
        dy: Float,
        allowOverscroll: Boolean = false,
        topLockFraction: Float? = null,
    ): ViewportTransform {
        val effectiveOverscroll = allowOverscroll && topLockFraction == null
        if (!effectiveOverscroll && !current.isZoomed) return ViewportTransform()
        return clamp(
            current = current.copy(panX = current.panX + dx, panY = current.panY + dy),
            viewW = viewW,
            viewH = viewH,
            streamW = streamW,
            streamH = streamH,
            allowOverscroll = effectiveOverscroll,
            topLockFraction = topLockFraction,
        )
    }

    fun zoomAroundCenter(
        current: ViewportTransform,
        viewW: Float,
        viewH: Float,
        streamW: Int,
        streamH: Int,
        factor: Float,
        allowOverscroll: Boolean = false,
        topLockFraction: Float? = null,
    ): ViewportTransform {
        val cx = viewW * 0.5f
        val cy = if (topLockFraction != null) {
            val fitH = (viewH * topLockFraction.coerceIn(0.20f, 1.0f)).coerceAtLeast(1f)
            val rect = computeVideoRect(
                viewW = viewW,
                viewH = viewH,
                streamW = streamW,
                streamH = streamH,
                transform = current,
                allowOverscroll = false,
                topLockFraction = topLockFraction,
            )
            min(rect.height, fitH) * 0.5f
        } else {
            viewH * 0.5f
        }
        return applyPinchAndPan(
            current = current,
            viewW = viewW,
            viewH = viewH,
            streamW = streamW,
            streamH = streamH,
            oldFocalX = cx,
            oldFocalY = cy,
            newFocalX = cx,
            newFocalY = cy,
            scaleFactor = factor,
            allowOverscroll = allowOverscroll && topLockFraction == null,
            topLockFraction = topLockFraction,
        )
    }

    fun ensureCursorVisible(
        current: ViewportTransform,
        viewW: Float,
        viewH: Float,
        streamW: Int,
        streamH: Int,
        cursorX: Float,
        cursorY: Float,
        marginPx: Float,
        topLockFraction: Float? = null,
    ): ViewportTransform {
        if (!current.isZoomed || viewW <= 0f || viewH <= 0f) return current
        val rect = computeVideoRect(
            viewW = viewW,
            viewH = viewH,
            streamW = streamW,
            streamH = streamH,
            transform = current,
            allowOverscroll = false,
            topLockFraction = topLockFraction,
        )
        val curPx = rect.left + cursorX.coerceIn(0f, 1f) * rect.width
        val curPy = rect.top + cursorY.coerceIn(0f, 1f) * rect.height

        val visibleBottom = if (topLockFraction != null) {
            val fitH = (viewH * topLockFraction.coerceIn(0.20f, 1.0f)).coerceAtLeast(1f)
            min(rect.height, fitH)
        } else {
            viewH
        }

        val mx = min(marginPx, viewW * 0.18f)
        val my = min(marginPx, visibleBottom * 0.18f)

        var shiftX = 0f
        if (curPx < mx) {
            shiftX = mx - curPx
        } else if (curPx > viewW - mx) {
            shiftX = (viewW - mx) - curPx
        }

        var shiftY = 0f
        if (curPy < my) {
            shiftY = my - curPy
        } else if (curPy > visibleBottom - my) {
            shiftY = (visibleBottom - my) - curPy
        }

        if (shiftX == 0f && shiftY == 0f) return current
        return panBy(
            current = current,
            viewW = viewW,
            viewH = viewH,
            streamW = streamW,
            streamH = streamH,
            dx = shiftX,
            dy = shiftY,
            allowOverscroll = false,
            topLockFraction = topLockFraction,
        )
    }

    fun snapIfNearReset(current: ViewportTransform, allowOverscroll: Boolean = false): ViewportTransform {
        return if (current.zoom <= ViewportTransform.ZOOM_SNAP_RESET_THRESHOLD) {
            if (allowOverscroll) {
                current.copy(zoom = ViewportTransform.MIN_ZOOM)
            } else {
                ViewportTransform(ViewportTransform.MIN_ZOOM, 0f, 0f)
            }
        } else {
            current
        }
    }

    fun viewCoordsToNormalized(
        px: Float,
        py: Float,
        viewW: Float,
        viewH: Float,
        streamW: Int,
        streamH: Int,
        transform: ViewportTransform,
        allowOverscroll: Boolean = false,
        topLockFraction: Float? = null,
    ): Pair<Float, Float> {
        val rect = computeVideoRect(
            viewW = viewW,
            viewH = viewH,
            streamW = streamW,
            streamH = streamH,
            transform = transform,
            allowOverscroll = allowOverscroll && topLockFraction == null,
            topLockFraction = topLockFraction,
        )
        val nx = ((px - rect.left) / rect.width.coerceAtLeast(1f)).coerceIn(0f, 1f)
        val ny = ((py - rect.top) / rect.height.coerceAtLeast(1f)).coerceIn(0f, 1f)
        return nx to ny
    }

    fun applyToMatrix(rect: VideoRect, viewW: Float, viewH: Float, outMatrix: Matrix) {
        val vw = viewW.coerceAtLeast(1f)
        val vh = viewH.coerceAtLeast(1f)
        outMatrix.reset()
        outMatrix.setScale(rect.width / vw, rect.height / vh)
        outMatrix.postTranslate(rect.left, rect.top)
    }
}

/**
 * UI-thread controller owning the active [ViewportTransform] and pushing transforms to [TextureView].
 */
class ViewportTransformController {
    var transform by mutableStateOf(ViewportTransform())
        private set

    var viewW: Int = 0
        private set
    var viewH: Int = 0
        private set
    var streamW: Int = 0
        private set
    var streamH: Int = 0
        private set
    var allowOverscroll: Boolean = false
        set(value) {
            val effective = value && topLockFraction == null
            if (field != effective) {
                field = effective
                if (viewW > 0 && viewH > 0) {
                    transform = ViewportGeometry.clamp(
                        current = transform,
                        viewW = viewW.toFloat(),
                        viewH = viewH.toFloat(),
                        streamW = streamW,
                        streamH = streamH,
                        allowOverscroll = field,
                        topLockFraction = topLockFraction,
                    )
                    applyMatrixToTextureView()
                }
            }
        }
    var topLockFraction: Float? = null
        set(value) {
            val next = value?.coerceIn(0.20f, 1.0f)
            if (field != next) {
                field = next
                if (next != null) {
                    allowOverscroll = false
                }
                if (viewW > 0 && viewH > 0) {
                    transform = ViewportGeometry.clamp(
                        current = transform,
                        viewW = viewW.toFloat(),
                        viewH = viewH.toFloat(),
                        streamW = streamW,
                        streamH = streamH,
                        allowOverscroll = allowOverscroll && next == null,
                        topLockFraction = next,
                    )
                }
                applyMatrixToTextureView()
            }
        }
    var onTransformChanged: (() -> Unit)? = null

    private var textureView: TextureView? = null
    private val matrix = Matrix()

    fun currentVideoRect(): VideoRect? {
        if (viewW <= 0 || viewH <= 0) return null
        return ViewportGeometry.computeVideoRect(
            viewW = viewW.toFloat(),
            viewH = viewH.toFloat(),
            streamW = streamW,
            streamH = streamH,
            transform = transform,
            allowOverscroll = allowOverscroll && topLockFraction == null,
            topLockFraction = topLockFraction,
        )
    }

    fun attachTextureView(view: TextureView?) {
        if (textureView === view) return
        textureView = view
        applyMatrixToTextureView()
    }

    fun updateViewSize(w: Int, h: Int) {
        if (w <= 0 || h <= 0) return
        if (viewW == w && viewH == h) return
        viewW = w
        viewH = h
        transform = ViewportGeometry.clamp(
            current = transform,
            viewW = w.toFloat(),
            viewH = h.toFloat(),
            streamW = streamW,
            streamH = streamH,
            allowOverscroll = allowOverscroll && topLockFraction == null,
            topLockFraction = topLockFraction,
        )
        applyMatrixToTextureView()
    }

    fun updateStreamSize(w: Int, h: Int) {
        if (streamW == w && streamH == h) return
        streamW = w
        streamH = h
        if (viewW > 0 && viewH > 0) {
            transform = ViewportGeometry.clamp(
                current = transform,
                viewW = viewW.toFloat(),
                viewH = viewH.toFloat(),
                streamW = streamW,
                streamH = streamH,
                allowOverscroll = allowOverscroll && topLockFraction == null,
                topLockFraction = topLockFraction,
            )
        }
        applyMatrixToTextureView()
    }

    fun applyTransform(next: ViewportTransform) {
        val clamped = if (viewW > 0 && viewH > 0) {
            ViewportGeometry.clamp(
                current = next,
                viewW = viewW.toFloat(),
                viewH = viewH.toFloat(),
                streamW = streamW,
                streamH = streamH,
                allowOverscroll = allowOverscroll && topLockFraction == null,
                topLockFraction = topLockFraction,
            )
        } else {
            next
        }
        transform = clamped
        applyMatrixToTextureView()
    }

    fun reset() {
        applyTransform(ViewportTransform())
    }

    fun resetKeepingCenter(cursorX: Float, cursorY: Float) {
        val vw = viewW.toFloat().coerceAtLeast(1f)
        val vh = viewH.toFloat().coerceAtLeast(1f)
        val effectiveOverscroll = allowOverscroll && topLockFraction == null
        if (effectiveOverscroll) {
            applyTransform(
                ViewportGeometry.centerOnCursor(
                    zoom = ViewportTransform.MIN_ZOOM,
                    viewW = vw,
                    viewH = vh,
                    streamW = streamW,
                    streamH = streamH,
                    cursorX = cursorX,
                    cursorY = cursorY,
                    allowOverscroll = true,
                    topLockFraction = topLockFraction,
                ),
            )
        } else {
            applyTransform(ViewportTransform())
        }
    }

    fun centerOnCursor(cursorX: Float, cursorY: Float) {
        val vw = viewW.toFloat().coerceAtLeast(1f)
        val vh = viewH.toFloat().coerceAtLeast(1f)
        applyTransform(
            ViewportGeometry.centerOnCursor(
                zoom = transform.zoom,
                viewW = vw,
                viewH = vh,
                streamW = streamW,
                streamH = streamH,
                cursorX = cursorX,
                cursorY = cursorY,
                allowOverscroll = allowOverscroll && topLockFraction == null,
                topLockFraction = topLockFraction,
            ),
        )
    }

    fun zoomCenteredOnCursor(scaleFactor: Float, cursorX: Float, cursorY: Float) {
        val safeScale = scaleFactor.coerceIn(0.5f, 2.0f)
        val nextZoom = (transform.zoom * safeScale).coerceIn(ViewportTransform.MIN_ZOOM, ViewportTransform.MAX_ZOOM)
        val vw = viewW.toFloat().coerceAtLeast(1f)
        val vh = viewH.toFloat().coerceAtLeast(1f)
        applyTransform(
            ViewportGeometry.centerOnCursor(
                zoom = nextZoom,
                viewW = vw,
                viewH = vh,
                streamW = streamW,
                streamH = streamH,
                cursorX = cursorX,
                cursorY = cursorY,
                allowOverscroll = allowOverscroll && topLockFraction == null,
                topLockFraction = topLockFraction,
            ),
        )
    }

    fun zoomBy(factor: Float) {
        val vw = viewW.toFloat().coerceAtLeast(1f)
        val vh = viewH.toFloat().coerceAtLeast(1f)
        applyTransform(
            ViewportGeometry.zoomAroundCenter(
                current = transform,
                viewW = vw,
                viewH = vh,
                streamW = streamW,
                streamH = streamH,
                factor = factor,
                allowOverscroll = allowOverscroll && topLockFraction == null,
                topLockFraction = topLockFraction,
            ),
        )
    }

    fun applyPinch(
        oldFocalX: Float,
        oldFocalY: Float,
        newFocalX: Float,
        newFocalY: Float,
        scaleFactor: Float,
    ) {
        val vw = viewW.toFloat().coerceAtLeast(1f)
        val vh = viewH.toFloat().coerceAtLeast(1f)
        applyTransform(
            ViewportGeometry.applyPinchAndPan(
                current = transform,
                viewW = vw,
                viewH = vh,
                streamW = streamW,
                streamH = streamH,
                oldFocalX = oldFocalX,
                oldFocalY = oldFocalY,
                newFocalX = newFocalX,
                newFocalY = newFocalY,
                scaleFactor = scaleFactor,
                allowOverscroll = allowOverscroll && topLockFraction == null,
                topLockFraction = topLockFraction,
            ),
        )
    }

    fun panBy(dx: Float, dy: Float) {
        val vw = viewW.toFloat().coerceAtLeast(1f)
        val vh = viewH.toFloat().coerceAtLeast(1f)
        applyTransform(
            ViewportGeometry.panBy(
                current = transform,
                viewW = vw,
                viewH = vh,
                streamW = streamW,
                streamH = streamH,
                dx = dx,
                dy = dy,
                allowOverscroll = allowOverscroll && topLockFraction == null,
                topLockFraction = topLockFraction,
            ),
        )
    }

    fun ensureCursorVisible(cursorX: Float, cursorY: Float, marginPx: Float) {
        if (viewW <= 0 || viewH <= 0) return
        val next = ViewportGeometry.ensureCursorVisible(
            current = transform,
            viewW = viewW.toFloat(),
            viewH = viewH.toFloat(),
            streamW = streamW,
            streamH = streamH,
            cursorX = cursorX,
            cursorY = cursorY,
            marginPx = marginPx,
            topLockFraction = topLockFraction,
        )
        if (next != transform) {
            transform = next
            applyMatrixToTextureView()
        }
    }

    fun snapIfNearReset(centeredCursor: Pair<Float, Float>? = null) {
        val effectiveOverscroll = allowOverscroll && topLockFraction == null
        val snapped = if (effectiveOverscroll && centeredCursor != null &&
            transform.zoom <= ViewportTransform.ZOOM_SNAP_RESET_THRESHOLD
        ) {
            val vw = viewW.toFloat().coerceAtLeast(1f)
            val vh = viewH.toFloat().coerceAtLeast(1f)
            ViewportGeometry.centerOnCursor(
                zoom = ViewportTransform.MIN_ZOOM,
                viewW = vw,
                viewH = vh,
                streamW = streamW,
                streamH = streamH,
                cursorX = centeredCursor.first,
                cursorY = centeredCursor.second,
                allowOverscroll = effectiveOverscroll,
                topLockFraction = topLockFraction,
            )
        } else {
            ViewportGeometry.snapIfNearReset(transform, effectiveOverscroll)
        }
        if (snapped != transform) {
            applyTransform(snapped)
        }
    }

    private fun applyMatrixToTextureView() {
        val tv = textureView ?: return
        val vw = (if (viewW > 0) viewW else tv.width).toFloat()
        val vh = (if (viewH > 0) viewH else tv.height).toFloat()
        if (vw <= 0f || vh <= 0f) return
        val rect = ViewportGeometry.computeVideoRect(
            viewW = vw,
            viewH = vh,
            streamW = streamW,
            streamH = streamH,
            transform = transform,
            allowOverscroll = allowOverscroll && topLockFraction == null,
            topLockFraction = topLockFraction,
        )
        ViewportGeometry.applyToMatrix(rect, vw, vh, matrix)
        tv.setTransform(matrix)
        tv.invalidate()
        onTransformChanged?.invoke()
    }
}
