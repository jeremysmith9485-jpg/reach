package dev.reach.android

import android.content.Context
import android.content.pm.PackageManager
import android.os.Build
import android.os.IBinder
import android.os.SystemClock
import android.util.DisplayMetrics
import android.view.InputDevice
import android.view.InputEvent
import android.view.KeyCharacterMap
import android.view.KeyEvent
import android.view.MotionEvent
import android.view.WindowManager
import org.lsposed.hiddenapibypass.HiddenApiBypass
import rikka.shizuku.Shizuku
import rikka.shizuku.ShizukuBinderWrapper
import rikka.shizuku.SystemServiceHelper
import uniffi.reach_android.HostInputEvent
import java.lang.reflect.Method

enum class ShizukuStatus {
    NOT_INSTALLED,
    NOT_RUNNING,
    PERMISSION_REQUIRED,
    READY,
}

object ShizukuInputBackend {
    private const val SHIZUKU_PKG = "moe.shizuku.privileged.api"
    private const val REQ_CODE_SHIZUKU = 9201
    private const val INJECT_INPUT_EVENT_MODE_ASYNC = 0

    @Volatile
    private var initialized = false

    @Volatile
    var binderAlive = false
        private set

    @Volatile
    var permissionGranted = false
        private set

    private var appContext: Context? = null
    private var inputManagerObj: Any? = null
    private var injectMethod: Method? = null
    private var setActionButtonMethod: Method? = null
    private val keyCharMap: KeyCharacterMap by lazy {
        KeyCharacterMap.load(KeyCharacterMap.VIRTUAL_KEYBOARD)
    }

    private var cursorX = 500f
    private var cursorY = 500f
    private var pressedButtons = 0
    private var mouseDownTimeMs = 0L
    private var metaState = 0

    private val binderReceivedListener = Shizuku.OnBinderReceivedListener {
        binderAlive = true
        refreshPermissionState()
        resetInputManager()
    }

    private val binderDeadListener = Shizuku.OnBinderDeadListener {
        binderAlive = false
        resetInputManager()
    }

    private val permissionResultListener = Shizuku.OnRequestPermissionResultListener { requestCode, grantResult ->
        if (requestCode == REQ_CODE_SHIZUKU) {
            permissionGranted = grantResult == PackageManager.PERMISSION_GRANTED
        }
    }

    fun init(context: Context) {
        appContext = context.applicationContext
        if (initialized) {
            refreshState()
            return
        }
        initialized = true
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.P) {
            runCatching { HiddenApiBypass.addHiddenApiExemptions("L") }
        }
        setActionButtonMethod = runCatching {
            MotionEvent::class.java.getMethod("setActionButton", Int::class.javaPrimitiveType)
        }.getOrNull()
        runCatching {
            Shizuku.addBinderReceivedListenerSticky(binderReceivedListener)
            Shizuku.addBinderDeadListener(binderDeadListener)
            Shizuku.addRequestPermissionResultListener(permissionResultListener)
        }
        refreshState()
    }

    fun refreshState() {
        binderAlive = runCatching { Shizuku.pingBinder() }.getOrDefault(false)
        refreshPermissionState()
    }

    private fun refreshPermissionState() {
        permissionGranted = if (binderAlive) {
            runCatching { Shizuku.checkSelfPermission() == PackageManager.PERMISSION_GRANTED }.getOrDefault(false)
        } else {
            false
        }
    }

    fun status(context: Context): ShizukuStatus {
        refreshState()
        if (binderAlive) {
            return if (permissionGranted) ShizukuStatus.READY else ShizukuStatus.PERMISSION_REQUIRED
        }
        val installed = runCatching {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                context.packageManager.getPackageInfo(SHIZUKU_PKG, PackageManager.PackageInfoFlags.of(0))
            } else {
                @Suppress("DEPRECATION")
                context.packageManager.getPackageInfo(SHIZUKU_PKG, 0)
            }
            true
        }.getOrDefault(false)
        return if (installed) ShizukuStatus.NOT_RUNNING else ShizukuStatus.NOT_INSTALLED
    }

    fun isReady(): Boolean {
        refreshState()
        return binderAlive && permissionGranted
    }

    fun statusLabel(context: Context): String = when (status(context)) {
        ShizukuStatus.READY -> "Ready (ADB-level mouse/keyboard)"
        ShizukuStatus.PERMISSION_REQUIRED -> "Running (permission required)"
        ShizukuStatus.NOT_RUNNING -> "Installed (service not running)"
        ShizukuStatus.NOT_INSTALLED -> "Not installed"
    }

    fun requestPermission(): Boolean {
        refreshState()
        if (!binderAlive || permissionGranted) return permissionGranted
        return runCatching {
            Shizuku.requestPermission(REQ_CODE_SHIZUKU)
            true
        }.getOrDefault(false)
    }

    @Synchronized
    private fun resetInputManager() {
        inputManagerObj = null
        injectMethod = null
    }

    @Synchronized
    private fun ensureInputManager(): Pair<Any, Method>? {
        val obj = inputManagerObj
        val meth = injectMethod
        if (obj != null && meth != null) return obj to meth
        if (!isReady()) return null
        return runCatching {
            val raw = SystemServiceHelper.getSystemService("input") ?: return@runCatching null
            val wrapped = ShizukuBinderWrapper(raw)
            val stubClass = Class.forName("android.hardware.input.IInputManager\$Stub")
            val asInterface = stubClass.getMethod("asInterface", IBinder::class.java)
            val mgr = asInterface.invoke(null, wrapped) ?: return@runCatching null
            val inject = mgr.javaClass.getMethod(
                "injectInputEvent",
                InputEvent::class.java,
                Int::class.javaPrimitiveType,
            )
            inputManagerObj = mgr
            injectMethod = inject
            mgr to inject
        }.getOrNull()
    }

    private fun inject(event: InputEvent): Boolean {
        val (mgr, meth) = ensureInputManager() ?: return false
        return runCatching {
            meth.invoke(mgr, event, INJECT_INPUT_EVENT_MODE_ASYNC) as? Boolean ?: true
        }.onFailure {
            resetInputManager()
        }.getOrDefault(false)
    }

    @Suppress("DEPRECATION")
    private fun screenBounds(): Pair<Float, Float> {
        val ctx = appContext ?: return 1920f to 1080f
        val wm = ctx.getSystemService(Context.WINDOW_SERVICE) as WindowManager
        return if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            val b = wm.currentWindowMetrics.bounds
            b.width().toFloat().coerceAtLeast(100f) to b.height().toFloat().coerceAtLeast(100f)
        } else {
            val dm = DisplayMetrics()
            wm.defaultDisplay?.getRealMetrics(dm)
            dm.widthPixels.toFloat().coerceAtLeast(100f) to dm.heightPixels.toFloat().coerceAtLeast(100f)
        }
    }

    @Synchronized
    fun handleInputEvent(ev: HostInputEvent): Boolean {
        if (!isReady()) return false
        val (w, h) = screenBounds()
        val now = SystemClock.uptimeMillis()
        return when (ev.kind) {
            "mouse_abs" -> {
                cursorX = (ev.x * w).coerceIn(0f, w - 1f)
                cursorY = (ev.y * h).coerceIn(0f, h - 1f)
                val action = if (pressedButtons != 0) MotionEvent.ACTION_MOVE else MotionEvent.ACTION_HOVER_MOVE
                injectMouseMotion(now, action, pressedButtons, 0, 0f, 0f)
            }
            "mouse_rel" -> {
                cursorX = (cursorX + ev.x).coerceIn(0f, w - 1f)
                cursorY = (cursorY + ev.y).coerceIn(0f, h - 1f)
                val action = if (pressedButtons != 0) MotionEvent.ACTION_MOVE else MotionEvent.ACTION_HOVER_MOVE
                injectMouseMotion(now, action, pressedButtons, 0, 0f, 0f)
            }
            "button" -> handleMouseButton(now, ev.button, ev.down)
            "scroll" -> injectMouseMotion(now, MotionEvent.ACTION_SCROLL, pressedButtons, 0, -ev.x, ev.y)
            "key" -> handleKey(now, ev)
            "text" -> handleText(now, ev.text)
            "release_all" -> releaseAll(now)
            else -> true
        }
    }

    private fun buttonMask(btn: String): Int = when (btn) {
        "left" -> MotionEvent.BUTTON_PRIMARY
        "right" -> MotionEvent.BUTTON_SECONDARY
        "middle" -> MotionEvent.BUTTON_TERTIARY
        "back" -> MotionEvent.BUTTON_BACK
        "forward" -> MotionEvent.BUTTON_FORWARD
        else -> 0
    }

    private fun handleMouseButton(now: Long, button: String, down: Boolean): Boolean {
        val mask = buttonMask(button)
        if (mask == 0) return true
        val prev = pressedButtons
        if (down) {
            pressedButtons = pressedButtons or mask
            if (prev == 0) {
                mouseDownTimeMs = now
                if (!injectMouseMotion(now, MotionEvent.ACTION_DOWN, pressedButtons, 0, 0f, 0f)) return false
            }
            return injectMouseMotion(now, MotionEvent.ACTION_BUTTON_PRESS, pressedButtons, mask, 0f, 0f)
        } else {
            val okRelease = if ((prev and mask) != 0) {
                injectMouseMotion(now, MotionEvent.ACTION_BUTTON_RELEASE, prev and mask.inv(), mask, 0f, 0f)
            } else {
                true
            }
            pressedButtons = pressedButtons and mask.inv()
            if (prev != 0 && pressedButtons == 0) {
                return injectMouseMotion(now, MotionEvent.ACTION_UP, 0, 0, 0f, 0f) && okRelease
            }
            return okRelease
        }
    }

    private fun injectMouseMotion(
        now: Long,
        action: Int,
        buttonState: Int,
        actionButton: Int,
        hScroll: Float,
        vScroll: Float,
    ): Boolean {
        val props = arrayOf(
            MotionEvent.PointerProperties().apply {
                id = 0
                toolType = MotionEvent.TOOL_TYPE_MOUSE
            },
        )
        val coords = arrayOf(
            MotionEvent.PointerCoords().apply {
                x = cursorX
                y = cursorY
                pressure = if (buttonState != 0) 1f else 0f
                size = 1f
                if (action == MotionEvent.ACTION_SCROLL) {
                    setAxisValue(MotionEvent.AXIS_HSCROLL, hScroll)
                    setAxisValue(MotionEvent.AXIS_VSCROLL, vScroll)
                }
            },
        )
        val downTs = if (buttonState != 0 || action == MotionEvent.ACTION_UP) mouseDownTimeMs.coerceAtLeast(1L) else now
        val ev = MotionEvent.obtain(
            downTs,
            now,
            action,
            1,
            props,
            coords,
            metaState,
            buttonState,
            1f,
            1f,
            0,
            0,
            InputDevice.SOURCE_MOUSE,
            0,
        ) ?: return false
        if (actionButton != 0) {
            runCatching { setActionButtonMethod?.invoke(ev, actionButton) }
        }
        return try {
            inject(ev)
        } finally {
            ev.recycle()
        }
    }

    private fun updateModifierMeta(hidUsage: UInt, down: Boolean) {
        val flag = when (hidUsage) {
            0xE1u -> KeyEvent.META_SHIFT_ON or KeyEvent.META_SHIFT_LEFT_ON
            0xE5u -> KeyEvent.META_SHIFT_ON or KeyEvent.META_SHIFT_RIGHT_ON
            0xE0u -> KeyEvent.META_CTRL_ON or KeyEvent.META_CTRL_LEFT_ON
            0xE4u -> KeyEvent.META_CTRL_ON or KeyEvent.META_CTRL_RIGHT_ON
            0xE2u -> KeyEvent.META_ALT_ON or KeyEvent.META_ALT_LEFT_ON
            0xE6u -> KeyEvent.META_ALT_ON or KeyEvent.META_ALT_RIGHT_ON
            0xE3u -> KeyEvent.META_META_ON or KeyEvent.META_META_LEFT_ON
            0xE7u -> KeyEvent.META_META_ON or KeyEvent.META_META_RIGHT_ON
            else -> 0
        }
        if (flag == 0) return
        if (down) {
            metaState = metaState or flag
        } else {
            val baseMask = when (hidUsage) {
                0xE1u, 0xE5u -> KeyEvent.META_SHIFT_LEFT_ON or KeyEvent.META_SHIFT_RIGHT_ON or KeyEvent.META_SHIFT_ON
                0xE0u, 0xE4u -> KeyEvent.META_CTRL_LEFT_ON or KeyEvent.META_CTRL_RIGHT_ON or KeyEvent.META_CTRL_ON
                0xE2u, 0xE6u -> KeyEvent.META_ALT_LEFT_ON or KeyEvent.META_ALT_RIGHT_ON or KeyEvent.META_ALT_ON
                else -> KeyEvent.META_META_LEFT_ON or KeyEvent.META_META_RIGHT_ON or KeyEvent.META_META_ON
            }
            metaState = metaState and baseMask.inv()
        }
    }

    private fun handleKey(now: Long, ev: HostInputEvent): Boolean {
        updateModifierMeta(ev.hidUsage, ev.down)
        val kc = ev.androidKeycode.toInt()
        if (kc <= 0) {
            return if (ev.down && ev.text.isNotEmpty()) handleText(now, ev.text) else true
        }
        val action = if (ev.down) KeyEvent.ACTION_DOWN else KeyEvent.ACTION_UP
        val ke = KeyEvent(
            now,
            now,
            action,
            kc,
            0,
            metaState,
            KeyCharacterMap.VIRTUAL_KEYBOARD,
            0,
            0,
            InputDevice.SOURCE_KEYBOARD,
        )
        return inject(ke)
    }

    private fun handleText(now: Long, text: String): Boolean {
        if (text.isEmpty()) return true
        val events = runCatching { keyCharMap.getEvents(text.toCharArray()) }.getOrNull()
        if (events != null && events.isNotEmpty()) {
            var allOk = true
            for (src in events) {
                val ke = KeyEvent(
                    now,
                    now,
                    src.action,
                    src.keyCode,
                    src.repeatCount,
                    src.metaState,
                    KeyCharacterMap.VIRTUAL_KEYBOARD,
                    src.scanCode,
                    src.flags,
                    InputDevice.SOURCE_KEYBOARD,
                )
                if (!inject(ke)) allOk = false
            }
            return allOk
        }
        val unicodeEv = KeyEvent(now, text, KeyCharacterMap.VIRTUAL_KEYBOARD, 0)
        return inject(unicodeEv)
    }

    private fun releaseAll(now: Long): Boolean {
        var ok = true
        if (pressedButtons != 0) {
            pressedButtons = 0
            ok = injectMouseMotion(now, MotionEvent.ACTION_UP, 0, 0, 0f, 0f)
        }
        metaState = 0
        return ok
    }
}
