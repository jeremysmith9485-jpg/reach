package dev.reach.android

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.PictureInPictureParams
import android.app.RemoteAction
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.graphics.drawable.Icon
import android.net.wifi.WifiManager
import android.os.Build
import android.os.IBinder
import android.os.PowerManager
import android.util.Rational
import kotlin.math.roundToInt

const val ACTION_PIP_TOGGLE_MUTE = "dev.reach.android.PIP_TOGGLE_MUTE"
const val ACTION_PIP_DISCONNECT = "dev.reach.android.PIP_DISCONNECT"

private const val PIP_MIN_RATIO = 100f / 239f
private const val PIP_MAX_RATIO = 239f / 100f

/**
 * Pure-Kotlin helper that clamps any stream aspect ratio strictly inside Android's legal
 * `PictureInPictureParams` bounds (`100/239 .. 239/100`) so ultrawide 32:9 or tall portrait
 * streams never throw `IllegalArgumentException`.
 */
fun computeSafePipAspectRatio(
    streamW: Int,
    streamH: Int,
    fallbackW: Int = 16,
    fallbackH: Int = 9,
): Pair<Int, Int> {
    val rawW = if (streamW > 0 && streamH > 0) streamW else fallbackW.coerceAtLeast(1)
    val rawH = if (streamW > 0 && streamH > 0) streamH else fallbackH.coerceAtLeast(1)
    val ratio = (rawW.toFloat() / rawH.toFloat()).coerceIn(PIP_MIN_RATIO, PIP_MAX_RATIO)
    val base = 1000
    val outW: Int
    val outH: Int
    if (ratio >= 1f) {
        outH = base
        outW = (ratio * base).roundToInt().coerceIn(420, 2390)
    } else {
        outW = base
        outH = (base / ratio).roundToInt().coerceIn(420, 2390)
    }
    return outW to outH
}

/**
 * Pure-Kotlin guard deciding whether leaving the app should auto-enter Picture-in-Picture.
 */
fun shouldAutoEnterPip(
    hasActiveStreamingSession: Boolean,
    pipPrefEnabled: Boolean,
    isLaunchingChildActivity: Boolean,
): Boolean = hasActiveStreamingSession && pipPrefEnabled && !isLaunchingChildActivity

/**
 * Builds `PictureInPictureParams` with clamped aspect ratio, Mute/Unmute and Disconnect
 * `RemoteAction` buttons, and API 31+ seamless auto-enter support.
 */
fun buildSessionPipParams(
    context: Context,
    streamW: Int,
    streamH: Int,
    fallbackW: Int,
    fallbackH: Int,
    autoEnter: Boolean,
    audioMuted: Boolean,
): PictureInPictureParams {
    val (rw, rh) = computeSafePipAspectRatio(streamW, streamH, fallbackW, fallbackH)
    val muteIntent = Intent(ACTION_PIP_TOGGLE_MUTE).setPackage(context.packageName)
    val mutePending = PendingIntent.getBroadcast(
        context,
        101,
        muteIntent,
        PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
    )
    val muteLabel = if (audioMuted) "Unmute" else "Mute"
    val muteIconRes = if (audioMuted) android.R.drawable.ic_lock_silent_mode_off else android.R.drawable.ic_lock_silent_mode
    val muteAction = RemoteAction(
        Icon.createWithResource(context, muteIconRes),
        muteLabel,
        "$muteLabel host audio",
        mutePending,
    )

    val discIntent = Intent(ACTION_PIP_DISCONNECT).setPackage(context.packageName)
    val discPending = PendingIntent.getBroadcast(
        context,
        102,
        discIntent,
        PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
    )
    val discAction = RemoteAction(
        Icon.createWithResource(context, android.R.drawable.ic_menu_close_clear_cancel),
        "Disconnect",
        "Disconnect remote session",
        discPending,
    )

    val builder = PictureInPictureParams.Builder()
        .setAspectRatio(Rational(rw, rh))
        .setActions(listOf(muteAction, discAction))
    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
        builder.setAutoEnterEnabled(autoEnter)
        builder.setSeamlessResizeEnabled(true)
    }
    return builder.build()
}

/**
 * Foreground `mediaPlayback` service that keeps the QUIC stream and AAudio output alive while
 * the user swipes home or uses Picture-in-Picture, holding partial CPU & low-latency Wi-Fi locks.
 */
class AndroidClientKeepAliveService : Service() {
    private var wakeLock: PowerManager.WakeLock? = null
    private var wifiLock: WifiManager.WifiLock? = null

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        when (intent?.action) {
            ACTION_STOP -> {
                releaseLocks()
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.N) {
                    runCatching { stopForeground(STOP_FOREGROUND_REMOVE) }
                }
                stopSelf()
                return START_NOT_STICKY
            }
            ACTION_TOGGLE_MUTE -> {
                muteToggleRequestedSeq += 1L
                return START_STICKY
            }
            ACTION_DISCONNECT -> {
                disconnectRequestedSeq += 1L
                releaseLocks()
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.N) {
                    runCatching { stopForeground(STOP_FOREGROUND_REMOVE) }
                }
                stopSelf()
                return START_NOT_STICKY
            }
        }

        val hostName = intent?.getStringExtra(EXTRA_HOST_NAME).orEmpty().ifBlank { "Host" }
        val audioMuted = intent?.getBooleanExtra(EXTRA_AUDIO_MUTED, false) ?: false
        acquireLocks()
        val notif = buildNotification(hostName, audioMuted)
        runCatching {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                startForeground(NOTIF_ID, notif, ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PLAYBACK)
            } else {
                startForeground(NOTIF_ID, notif)
            }
        }
        return START_NOT_STICKY
    }

    override fun onDestroy() {
        releaseLocks()
        super.onDestroy()
    }

    private fun acquireLocks() {
        if (wakeLock == null) {
            val pm = getSystemService(Context.POWER_SERVICE) as? PowerManager
            wakeLock = pm?.newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "Reach:ClientKeepAlive")?.apply {
                setReferenceCounted(false)
                runCatching { acquire(4L * 60L * 60L * 1000L) }
            }
        }
        if (wifiLock == null) {
            val wm = applicationContext.getSystemService(Context.WIFI_SERVICE) as? WifiManager
            val mode = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                WifiManager.WIFI_MODE_FULL_LOW_LATENCY
            } else {
                @Suppress("DEPRECATION")
                WifiManager.WIFI_MODE_FULL_HIGH_PERF
            }
            wifiLock = wm?.createWifiLock(mode, "Reach:ClientWifiKeepAlive")?.apply {
                setReferenceCounted(false)
                runCatching { acquire() }
            }
        }
    }

    private fun releaseLocks() {
        runCatching {
            wakeLock?.let { if (it.isHeld) it.release() }
        }
        wakeLock = null
        runCatching {
            wifiLock?.let { if (it.isHeld) it.release() }
        }
        wifiLock = null
    }

    private fun buildNotification(hostName: String, audioMuted: Boolean): Notification {
        val nm = getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            val chan = NotificationChannel(
                CHANNEL_ID,
                "Reach Active Stream & Audio",
                NotificationManager.IMPORTANCE_LOW,
            ).apply {
                description = "Keeps your remote stream and background audio alive while multitasking."
                setShowBadge(false)
            }
            nm.createNotificationChannel(chan)
        }

        val returnIntent = Intent(this, MainActivity::class.java).apply {
            flags = Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_CLEAR_TOP
        }
        val returnPending = PendingIntent.getActivity(
            this,
            201,
            returnIntent,
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )

        val muteIntent = Intent(this, AndroidClientKeepAliveService::class.java).apply {
            action = ACTION_TOGGLE_MUTE
        }
        val mutePending = PendingIntent.getService(
            this,
            202,
            muteIntent,
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )

        val discIntent = Intent(this, AndroidClientKeepAliveService::class.java).apply {
            action = ACTION_DISCONNECT
        }
        val discPending = PendingIntent.getService(
            this,
            203,
            discIntent,
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )

        val builder = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            Notification.Builder(this, CHANNEL_ID)
        } else {
            @Suppress("DEPRECATION")
            Notification.Builder(this)
        }
        return builder
            .setContentTitle("Connected to $hostName")
            .setContentText("Tap to return • Background audio & stream active")
            .setSmallIcon(android.R.drawable.presence_online)
            .setContentIntent(returnPending)
            .addAction(
                Notification.Action.Builder(
                    null,
                    if (audioMuted) "Unmute" else "Mute",
                    mutePending,
                ).build(),
            )
            .addAction(Notification.Action.Builder(null, "Disconnect", discPending).build())
            .setOngoing(true)
            .setOnlyAlertOnce(true)
            .build()
    }

    companion object {
        private const val CHANNEL_ID = "reach_client_keepalive"
        private const val NOTIF_ID = 9002
        private const val ACTION_STOP = "dev.reach.android.CLIENT_KEEPALIVE_STOP"
        private const val ACTION_TOGGLE_MUTE = "dev.reach.android.CLIENT_KEEPALIVE_MUTE"
        private const val ACTION_DISCONNECT = "dev.reach.android.CLIENT_KEEPALIVE_DISCONNECT"
        private const val EXTRA_HOST_NAME = "host_name"
        private const val EXTRA_AUDIO_MUTED = "audio_muted"

        @Volatile
        var muteToggleRequestedSeq: Long = 0L

        @Volatile
        var disconnectRequestedSeq: Long = 0L

        fun startOrUpdate(context: Context, hostName: String, audioMuted: Boolean) {
            val intent = Intent(context, AndroidClientKeepAliveService::class.java).apply {
                putExtra(EXTRA_HOST_NAME, hostName)
                putExtra(EXTRA_AUDIO_MUTED, audioMuted)
            }
            runCatching {
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                    context.startForegroundService(intent)
                } else {
                    context.startService(intent)
                }
            }
        }

        fun stop(context: Context) {
            val intent = Intent(context, AndroidClientKeepAliveService::class.java).apply {
                action = ACTION_STOP
            }
            runCatching { context.startService(intent) }
        }
    }
}
