package dev.reach.android

import android.accessibilityservice.AccessibilityService
import android.accessibilityservice.GestureDescription
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.graphics.Path
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.provider.Settings
import android.util.DisplayMetrics
import android.view.KeyEvent
import android.view.WindowManager
import android.view.accessibility.AccessibilityEvent
import android.view.accessibility.AccessibilityNodeInfo
import uniffi.reach_android.HostInputEvent
import uniffi.reach_android.notifyAndroidHostTextFocus
import kotlin.math.hypot

class ReachAccessibilityService : AccessibilityService() {
    private val mainHandler = Handler(Looper.getMainLooper())

    private var cursorX = 400f
    private var cursorY = 400f
    private var leftDown = false
    private var downTimeMs = 0L
    private val strokePoints = mutableListOf<Pair<Float, Float>>()

    private var ctrlDown = false
    private var altDown = false
    private var metaDown = false

    override fun onServiceConnected() {
        super.onServiceConnected()
        instance = this
        val (w, h) = screenBounds()
        cursorX = w * 0.5f
        cursorY = h * 0.5f
    }

    override fun onUnbind(intent: Intent?): Boolean {
        if (instance === this) {
            instance = null
        }
        return super.onUnbind(intent)
    }

    override fun onDestroy() {
        if (instance === this) {
            instance = null
        }
        super.onDestroy()
    }

    override fun onAccessibilityEvent(event: AccessibilityEvent?) {
        val ev = event ?: return
        if (ev.eventType == AccessibilityEvent.TYPE_VIEW_FOCUSED) {
            val editable = runCatching { ev.source?.isEditable == true }.getOrDefault(false)
            runCatching { notifyAndroidHostTextFocus(editable) }
        }
    }

    override fun onInterrupt() {}

    fun handleInputEvent(ev: HostInputEvent): Boolean {
        mainHandler.post { processOnMain(ev) }
        return true
    }

    @Suppress("DEPRECATION")
    private fun screenBounds(): Pair<Float, Float> {
        val wm = getSystemService(Context.WINDOW_SERVICE) as WindowManager
        return if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            val b = wm.currentWindowMetrics.bounds
            b.width().toFloat().coerceAtLeast(100f) to b.height().toFloat().coerceAtLeast(100f)
        } else {
            val dm = DisplayMetrics()
            wm.defaultDisplay?.getRealMetrics(dm)
            dm.widthPixels.toFloat().coerceAtLeast(100f) to dm.heightPixels.toFloat().coerceAtLeast(100f)
        }
    }

    private fun processOnMain(ev: HostInputEvent) {
        val (w, h) = screenBounds()
        when (ev.kind) {
            "mouse_abs" -> {
                cursorX = (ev.x * w).coerceIn(1f, w - 1f)
                cursorY = (ev.y * h).coerceIn(1f, h - 1f)
                recordDragSampleIfDown()
            }
            "mouse_rel" -> {
                cursorX = (cursorX + ev.x).coerceIn(1f, w - 1f)
                cursorY = (cursorY + ev.y).coerceIn(1f, h - 1f)
                recordDragSampleIfDown()
            }
            "button" -> handleMouseButton(ev.button, ev.down)
            "scroll" -> handleScroll(ev.x, ev.y, w, h)
            "key" -> handleKey(ev)
            "text" -> if (ev.text.isNotEmpty()) appendTextToFocusedNode(ev.text)
            "release_all" -> {
                leftDown = false
                ctrlDown = false
                altDown = false
                metaDown = false
                strokePoints.clear()
            }
        }
    }

    private fun recordDragSampleIfDown() {
        if (!leftDown || strokePoints.size >= 48) return
        val last = strokePoints.lastOrNull()
        if (last == null || hypot((cursorX - last.first).toDouble(), (cursorY - last.second).toDouble()) >= 6.0) {
            strokePoints.add(cursorX to cursorY)
        }
    }

    private fun handleMouseButton(button: String, down: Boolean) {
        when (button) {
            "left" -> {
                if (down) {
                    leftDown = true
                    downTimeMs = System.currentTimeMillis()
                    strokePoints.clear()
                    strokePoints.add(cursorX to cursorY)
                } else if (leftDown) {
                    leftDown = false
                    strokePoints.add(cursorX to cursorY)
                    val elapsed = (System.currentTimeMillis() - downTimeMs).coerceAtLeast(0L)
                    val first = strokePoints.first()
                    val maxDist = strokePoints.maxOf { pt ->
                        hypot((pt.first - first.first).toDouble(), (pt.second - first.second).toDouble())
                    }
                    if (maxDist < 18.0) {
                        val duration = if (elapsed >= 450L) 600L else 65L
                        dispatchPointTap(cursorX, cursorY, duration)
                    } else {
                        val path = Path().apply {
                            moveTo(first.first, first.second)
                            for (i in 1 until strokePoints.size) {
                                lineTo(strokePoints[i].first, strokePoints[i].second)
                            }
                        }
                        dispatchPathGesture(path, elapsed.coerceIn(140L, 1200L))
                    }
                    strokePoints.clear()
                }
            }
            "right", "back" -> if (down) performGlobalAction(GLOBAL_ACTION_BACK)
            "middle" -> if (down) performGlobalAction(GLOBAL_ACTION_HOME)
            "forward" -> if (down) performGlobalAction(GLOBAL_ACTION_RECENTS)
        }
    }

    private fun handleScroll(dxDetents: Float, dyDetents: Float, w: Float, h: Float) {
        if (dxDetents == 0f && dyDetents == 0f) return
        val sx = cursorX.coerceIn(16f, w - 16f)
        val sy = cursorY.coerceIn(16f, h - 16f)
        val moveX = (-dxDetents * 180f).coerceIn(-w * 0.4f, w * 0.4f)
        val moveY = (dyDetents * 180f).coerceIn(-h * 0.4f, h * 0.4f)
        val ex = (sx + moveX).coerceIn(8f, w - 8f)
        val ey = (sy + moveY).coerceIn(8f, h - 8f)
        if (hypot((ex - sx).toDouble(), (ey - sy).toDouble()) < 4.0) return
        val path = Path().apply {
            moveTo(sx, sy)
            lineTo(ex, ey)
        }
        dispatchPathGesture(path, 150L)
    }

    private fun handleKey(ev: HostInputEvent) {
        when (ev.hidUsage) {
            0xE0u, 0xE4u -> {
                ctrlDown = ev.down
                return
            }
            0xE2u, 0xE6u -> {
                altDown = ev.down
                return
            }
            0xE3u, 0xE7u -> {
                metaDown = ev.down
                if (!ev.down) return
                performGlobalAction(GLOBAL_ACTION_HOME)
                return
            }
            0xE1u, 0xE5u -> return
        }
        if (!ev.down) return

        val kc = ev.androidKeycode.toInt()
        if (kc == KeyEvent.KEYCODE_ESCAPE) {
            performGlobalAction(GLOBAL_ACTION_BACK)
            return
        }

        if (ctrlDown) {
            val focused = findFocusedInputNode() ?: return
            when (kc) {
                KeyEvent.KEYCODE_C -> focused.performAction(AccessibilityNodeInfo.ACTION_COPY)
                KeyEvent.KEYCODE_V -> focused.performAction(AccessibilityNodeInfo.ACTION_PASTE)
                KeyEvent.KEYCODE_X -> focused.performAction(AccessibilityNodeInfo.ACTION_CUT)
                KeyEvent.KEYCODE_A -> {
                    val len = focused.text?.length ?: 0
                    val args = Bundle().apply {
                        putInt(AccessibilityNodeInfo.ACTION_ARGUMENT_SELECTION_START_INT, 0)
                        putInt(AccessibilityNodeInfo.ACTION_ARGUMENT_SELECTION_END_INT, len)
                    }
                    focused.performAction(AccessibilityNodeInfo.ACTION_SET_SELECTION, args)
                }
            }
            return
        }

        when (kc) {
            KeyEvent.KEYCODE_DEL -> backspaceFocusedNode()
            KeyEvent.KEYCODE_ENTER, KeyEvent.KEYCODE_NUMPAD_ENTER -> enterOnFocusedNode()
            else -> if (!altDown && ev.text.isNotEmpty()) {
                appendTextToFocusedNode(ev.text)
            }
        }
    }

    private fun findFocusedInputNode(): AccessibilityNodeInfo? =
        runCatching { findFocus(AccessibilityNodeInfo.FOCUS_INPUT) }.getOrNull()

    private fun appendTextToFocusedNode(add: String) {
        val node = findFocusedInputNode() ?: return
        val cur = node.text?.toString() ?: ""
        val next = if (node.textSelectionStart >= 0 && node.textSelectionEnd >= node.textSelectionStart && node.textSelectionEnd <= cur.length) {
            cur.substring(0, node.textSelectionStart) + add + cur.substring(node.textSelectionEnd)
        } else {
            cur + add
        }
        setNodeText(node, next, next.length)
    }

    private fun backspaceFocusedNode() {
        val node = findFocusedInputNode() ?: return
        val cur = node.text?.toString() ?: ""
        if (cur.isEmpty()) return
        val start = node.textSelectionStart
        val end = node.textSelectionEnd
        val (next, cursorPos) = if (start >= 0 && end > start && end <= cur.length) {
            (cur.substring(0, start) + cur.substring(end)) to start
        } else if (start > 0 && start <= cur.length) {
            (cur.substring(0, start - 1) + cur.substring(start)) to (start - 1)
        } else {
            cur.dropLast(1) to (cur.length - 1).coerceAtLeast(0)
        }
        setNodeText(node, next, cursorPos)
    }

    private fun enterOnFocusedNode() {
        val node = findFocusedInputNode() ?: return
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            if (node.performAction(AccessibilityNodeInfo.AccessibilityAction.ACTION_IME_ENTER.id)) {
                return
            }
        }
        appendTextToFocusedNode("\n")
    }

    private fun setNodeText(node: AccessibilityNodeInfo, text: String, cursorPos: Int) {
        val args = Bundle().apply {
            putCharSequence(AccessibilityNodeInfo.ACTION_ARGUMENT_SET_TEXT_CHARSEQUENCE, text)
        }
        if (node.performAction(AccessibilityNodeInfo.ACTION_SET_TEXT, args)) {
            val sel = Bundle().apply {
                putInt(AccessibilityNodeInfo.ACTION_ARGUMENT_SELECTION_START_INT, cursorPos)
                putInt(AccessibilityNodeInfo.ACTION_ARGUMENT_SELECTION_END_INT, cursorPos)
            }
            node.performAction(AccessibilityNodeInfo.ACTION_SET_SELECTION, sel)
        }
    }

    private fun dispatchPointTap(x: Float, y: Float, durationMs: Long) {
        val path = Path().apply { moveTo(x, y) }
        dispatchPathGesture(path, durationMs)
    }

    private fun dispatchPathGesture(path: Path, durationMs: Long) {
        val stroke = GestureDescription.StrokeDescription(path, 0L, durationMs.coerceAtLeast(10L))
        val gesture = GestureDescription.Builder().addStroke(stroke).build()
        runCatching { dispatchGesture(gesture, null, null) }
    }

    companion object {
        @Volatile
        var instance: ReachAccessibilityService? = null
            private set

        fun isConnected(): Boolean = instance != null

        fun isEnabledInSettings(context: Context): Boolean {
            if (instance != null) return true
            val enabled = runCatching {
                Settings.Secure.getString(
                    context.contentResolver,
                    Settings.Secure.ENABLED_ACCESSIBILITY_SERVICES,
                )
            }.getOrNull() ?: return false
            val target = ComponentName(context, ReachAccessibilityService::class.java).flattenToString()
            return enabled.split(':').any { it.equals(target, ignoreCase = true) }
        }

        fun openAccessibilitySettings(context: Context) {
            val intent = Intent(Settings.ACTION_ACCESSIBILITY_SETTINGS).apply {
                addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
            }
            runCatching { context.startActivity(intent) }
        }
    }
}
