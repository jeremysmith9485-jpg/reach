package dev.reach.android

import android.graphics.Matrix
import android.view.TextureView
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import kotlin.math.max
import kotlin.math.min

/**
 * Current viewport zoom & pan transform applied to the remote desktop video surface.
 *
 * `panX` and `panY` are in view-pixel offsets relative to the centered aspect-fitted video rect.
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
    ): VideoRect {
        val vw = viewW.coerceAtLeast(1f)
        val vh = viewH.coerceAtLeast(1f)
        val baseW: Float
        val baseH: Float
        if (streamW > 0 && streamH > 0) {
            val viewRatio = vw / vh
            val videoRatio = streamW.toFloat() / streamH.toFloat()
            if (videoRatio > viewRatio) {
                baseW = vw
                baseH = vw / videoRatio
            } else {
                baseH = vh
                baseW = vh * videoRatio
            }
        } else {
            baseW = vw
            baseH = vh
        }

        val clampedZoom = transform.zoom.coerceIn(ViewportTransform.MIN_ZOOM, ViewportTransform.MAX_ZOOM)
        val scaledW = baseW * clampedZoom
        val scaledH = baseH * clampedZoom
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
    ): ViewportTransform {
        val z = current.zoom.coerceIn(ViewportTransform.MIN_ZOOM, ViewportTransform.MAX_ZOOM)
        if (!allowOverscroll && z <= 1.001f) {
            return ViewportTransform(ViewportTransform.MIN_ZOOM, 0f, 0f)
        }
        val rect = computeVideoRect(viewW, viewH, streamW, streamH, current.copy(zoom = z), allowOverscroll)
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
    ): ViewportTransform {
        val clampedZoom = zoom.coerceIn(ViewportTransform.MIN_ZOOM, ViewportTransform.MAX_ZOOM)
        val rect = computeVideoRect(
            viewW = viewW,
            viewH = viewH,
            streamW = streamW,
            streamH = streamH,
            transform = ViewportTransform(clampedZoom, 0f, 0f),
            allowOverscroll = true,
        )
        val panX = (0.5f - cursorX.coerceIn(0f, 1f)) * rect.width
        val panY = (0.5f - cursorY.coerceIn(0f, 1f)) * rect.height
        return ViewportTransform(clampedZoom, panX, panY)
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
    ): Pair<Float, Float> {
        val rect = computeVideoRect(viewW, viewH, streamW, streamH, transform, allowOverscroll)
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
    ): ViewportTransform {
        val safeScale = scaleFactor.coerceIn(0.5f, 2.0f)
        val oldZoom = current.zoom.coerceIn(ViewportTransform.MIN_ZOOM, ViewportTransform.MAX_ZOOM)
        val newZoom = (oldZoom * safeScale).coerceIn(ViewportTransform.MIN_ZOOM, ViewportTransform.MAX_ZOOM)
        if (!allowOverscroll && newZoom <= 1.001f) {
            return ViewportTransform(ViewportTransform.MIN_ZOOM, 0f, 0f)
        }

        val ratio = newZoom / oldZoom
        val centerX = viewW * 0.5f
        val centerY = viewH * 0.5f
        val rawPanX = (newFocalX - centerX) - ratio * (oldFocalX - centerX - current.panX)
        val rawPanY = (newFocalY - centerY) - ratio * (oldFocalY - centerY - current.panY)

        val rect = computeVideoRect(
            viewW = viewW,
            viewH = viewH,
            streamW = streamW,
            streamH = streamH,
            transform = ViewportTransform(newZoom, rawPanX, rawPanY),
            allowOverscroll = allowOverscroll,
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
    ): ViewportTransform {
        if (!allowOverscroll && !current.isZoomed) return ViewportTransform()
        return clamp(
            current = current.copy(panX = current.panX + dx, panY = current.panY + dy),
            viewW = viewW,
            viewH = viewH,
            streamW = streamW,
            streamH = streamH,
            allowOverscroll = allowOverscroll,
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
    ): ViewportTransform {
        val cx = viewW * 0.5f
        val cy = viewH * 0.5f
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
            allowOverscroll = allowOverscroll,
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
    ): ViewportTransform {
        if (!current.isZoomed || viewW <= 0f || viewH <= 0f) return current
        val rect = computeVideoRect(viewW, viewH, streamW, streamH, current)
        val curPx = rect.left + cursorX.coerceIn(0f, 1f) * rect.width
        val curPy = rect.top + cursorY.coerceIn(0f, 1f) * rect.height

        val mx = min(marginPx, viewW * 0.18f)
        val my = min(marginPx, viewH * 0.18f)

        var shiftX = 0f
        if (curPx < mx) {
            shiftX = mx - curPx
        } else if (curPx > viewW - mx) {
            shiftX = (viewW - mx) - curPx
        }

        var shiftY = 0f
        if (curPy < my) {
            shiftY = my - curPy
        } else if (curPy > viewH - my) {
            shiftY = (viewH - my) - curPy
        }

        if (shiftX == 0f && shiftY == 0f) return current
        return panBy(current, viewW, viewH, streamW, streamH, shiftX, shiftY)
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
    ): Pair<Float, Float> {
        val rect = computeVideoRect(viewW, viewH, streamW, streamH, transform, allowOverscroll)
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
            if (field != value) {
                field = value
                if (viewW > 0 && viewH > 0) {
                    transform = ViewportGeometry.clamp(transform, viewW.toFloat(), viewH.toFloat(), streamW, streamH, field)
                    applyMatrixToTextureView()
                }
            }
        }
    var onTransformChanged: (() -> Unit)? = null

    private var textureView: TextureView? = null
    private val matrix = Matrix()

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
        transform = ViewportGeometry.clamp(transform, w.toFloat(), h.toFloat(), streamW, streamH, allowOverscroll)
        applyMatrixToTextureView()
    }

    fun updateStreamSize(w: Int, h: Int) {
        if (streamW == w && streamH == h) return
        streamW = w
        streamH = h
        if (viewW > 0 && viewH > 0) {
            transform = ViewportGeometry.clamp(transform, viewW.toFloat(), viewH.toFloat(), streamW, streamH, allowOverscroll)
        }
        applyMatrixToTextureView()
    }

    fun applyTransform(next: ViewportTransform) {
        val clamped = if (viewW > 0 && viewH > 0) {
            ViewportGeometry.clamp(next, viewW.toFloat(), viewH.toFloat(), streamW, streamH, allowOverscroll)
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
        if (allowOverscroll) {
            applyTransform(ViewportGeometry.centerOnCursor(ViewportTransform.MIN_ZOOM, vw, vh, streamW, streamH, cursorX, cursorY))
        } else {
            applyTransform(ViewportTransform())
        }
    }

    fun centerOnCursor(cursorX: Float, cursorY: Float) {
        val vw = viewW.toFloat().coerceAtLeast(1f)
        val vh = viewH.toFloat().coerceAtLeast(1f)
        applyTransform(ViewportGeometry.centerOnCursor(transform.zoom, vw, vh, streamW, streamH, cursorX, cursorY))
    }

    fun zoomCenteredOnCursor(scaleFactor: Float, cursorX: Float, cursorY: Float) {
        val safeScale = scaleFactor.coerceIn(0.5f, 2.0f)
        val nextZoom = (transform.zoom * safeScale).coerceIn(ViewportTransform.MIN_ZOOM, ViewportTransform.MAX_ZOOM)
        val vw = viewW.toFloat().coerceAtLeast(1f)
        val vh = viewH.toFloat().coerceAtLeast(1f)
        applyTransform(ViewportGeometry.centerOnCursor(nextZoom, vw, vh, streamW, streamH, cursorX, cursorY))
    }

    fun zoomBy(factor: Float) {
        val vw = viewW.toFloat().coerceAtLeast(1f)
        val vh = viewH.toFloat().coerceAtLeast(1f)
        applyTransform(ViewportGeometry.zoomAroundCenter(transform, vw, vh, streamW, streamH, factor, allowOverscroll))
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
                allowOverscroll = allowOverscroll,
            ),
        )
    }

    fun panBy(dx: Float, dy: Float) {
        val vw = viewW.toFloat().coerceAtLeast(1f)
        val vh = viewH.toFloat().coerceAtLeast(1f)
        applyTransform(ViewportGeometry.panBy(transform, vw, vh, streamW, streamH, dx, dy, allowOverscroll))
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
        )
        if (next != transform) {
            transform = next
            applyMatrixToTextureView()
        }
    }

    fun snapIfNearReset(centeredCursor: Pair<Float, Float>? = null) {
        val snapped = if (allowOverscroll && centeredCursor != null &&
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
            )
        } else {
            ViewportGeometry.snapIfNearReset(transform, allowOverscroll)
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
        val rect = ViewportGeometry.computeVideoRect(vw, vh, streamW, streamH, transform, allowOverscroll)
        ViewportGeometry.applyToMatrix(rect, vw, vh, matrix)
        tv.setTransform(matrix)
        tv.invalidate()
        onTransformChanged?.invoke()
    }
}
