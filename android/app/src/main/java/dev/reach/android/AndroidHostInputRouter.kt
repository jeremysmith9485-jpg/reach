package dev.reach.android

import android.content.Context
import uniffi.reach_android.HostInputEvent
import uniffi.reach_android.setAndroidHostInputStatus
import uniffi.reach_android.waitAndroidHostInputEvents
import kotlin.concurrent.thread

object AndroidHostInputRouter {
    private const val PREFS_NAME = "reach_host_prefs"
    private const val KEY_PREFER_SHIZUKU = "prefer_shizuku"

    @Volatile
    private var running = false

    @Volatile
    private var worker: Thread? = null

    fun isPreferShizuku(context: Context): Boolean =
        context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
            .getBoolean(KEY_PREFER_SHIZUKU, true)

    fun setPreferShizuku(context: Context, prefer: Boolean) {
        context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
            .edit()
            .putBoolean(KEY_PREFER_SHIZUKU, prefer)
            .apply()
        refreshStatus(context)
    }

    fun currentBackendLabel(context: Context): String {
        if (isPreferShizuku(context) && ShizukuInputBackend.isReady()) {
            return "Shizuku (ADB)"
        }
        if (ReachAccessibilityService.isConnected()) {
            return "AccessibilityService"
        }
        return "View-Only (No Input Permission)"
    }

    fun refreshStatus(context: Context) {
        val label = currentBackendLabel(context)
        val detail = "Active: $label | Shizuku: ${ShizukuInputBackend.statusLabel(context)} | Accessibility: ${
            if (ReachAccessibilityService.isConnected()) "Connected" else "Disabled"
        }"
        runCatching { setAndroidHostInputStatus(label, detail) }
    }

    fun start(context: Context) {
        stop()
        val appCtx = context.applicationContext
        ShizukuInputBackend.init(appCtx)
        running = true
        refreshStatus(appCtx)
        var lastStatusAt = 0L
        worker = thread(name = "reach-host-input", isDaemon = true) {
            while (running) {
                val now = System.currentTimeMillis()
                if (now - lastStatusAt >= 1500L) {
                    lastStatusAt = now
                    refreshStatus(appCtx)
                }
                val batch = runCatching { waitAndroidHostInputEvents(150u) }.getOrNull().orEmpty()
                if (batch.isEmpty()) continue
                val preferShizuku = isPreferShizuku(appCtx)
                for (ev in batch) {
                    dispatchEvent(ev, preferShizuku)
                }
            }
        }
    }

    private fun dispatchEvent(ev: HostInputEvent, preferShizuku: Boolean) {
        if (preferShizuku && ShizukuInputBackend.handleInputEvent(ev)) {
            return
        }
        ReachAccessibilityService.instance?.handleInputEvent(ev)
    }

    fun stop() {
        running = false
        val w = worker
        worker = null
        runCatching { w?.join(350L) }
    }
}
