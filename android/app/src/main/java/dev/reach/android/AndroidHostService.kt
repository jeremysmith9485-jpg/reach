package dev.reach.android

import android.app.Activity
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.ClipboardManager
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.hardware.display.DisplayManager
import android.hardware.display.VirtualDisplay
import android.media.projection.MediaProjection
import android.media.projection.MediaProjectionManager
import android.os.Build
import android.os.Handler
import android.os.HandlerThread
import android.os.IBinder
import android.os.Looper
import android.util.DisplayMetrics
import android.view.WindowManager
import uniffi.reach_android.computeAndroidHostEncodeSize
import uniffi.reach_android.getAllowClipboardSync
import uniffi.reach_android.logInfo
import uniffi.reach_android.sendClipboardImagePng
import uniffi.reach_android.sendClipboardText
import uniffi.reach_android.startAndroidHost
import uniffi.reach_android.stopAndroidHost
import uniffi.reach_android.takeIncomingClipboard
import uniffi.reach_android.updateAndroidHostStreamGeometry
import java.util.concurrent.Executors
import java.util.concurrent.ScheduledExecutorService
import java.util.concurrent.TimeUnit

class AndroidHostService : Service() {
    private var mediaProjection: MediaProjection? = null
    private var virtualDisplay: VirtualDisplay? = null
    private var screenEncoder: AndroidScreenEncoder? = null
    private var callbackThread: HandlerThread? = null
    private var callbackHandler: Handler? = null
    private val mainHandler = Handler(Looper.getMainLooper())
    private var clipScheduler: ScheduledExecutorService? = null
    private var clipboardManager: ClipboardManager? = null
    private var clipListener: ClipboardManager.OnPrimaryClipChangedListener? = null

    @Volatile
    private var suppressLocalClipUntilMs: Long = 0L

    private var activeCodec: String = "h264"
    private var activeBitrateMbps: Long = 20L
    private var activeMaxLongEdge: UInt = 1920u
    private var currentWidth: Int = 1280
    private var currentHeight: Int = 720
    private var currentDpi: Int = 320

    private val projectionCallback = object : MediaProjection.Callback() {
        override fun onStop() {
            logInfo("MediaProjection stopped by system/user")
            shutdownSession(clearError = true)
            stopSelf()
        }

        override fun onCapturedContentResize(width: Int, height: Int) {
            if (width <= 0 || height <= 0) return
            callbackHandler?.post {
                val target = computeAndroidHostEncodeSize(width.toUInt(), height.toUInt(), activeMaxLongEdge)
                val nw = target.width.toInt()
                val nh = target.height.toInt()
                if (nw != currentWidth || nh != currentHeight) {
                    rebuildEncoderAndResizeDisplay(activeCodec, nw, nh)
                }
            }
        }
    }

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (intent?.action == ACTION_STOP) {
            shutdownSession(clearError = true)
            stopSelf()
            return START_NOT_STICKY
        }

        val resultCode = intent?.getIntExtra(EXTRA_RESULT_CODE, Activity.RESULT_CANCELED) ?: Activity.RESULT_CANCELED
        val dataIntent: Intent? = if (intent != null && Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            intent.getParcelableExtra(EXTRA_DATA_INTENT, Intent::class.java)
        } else {
            @Suppress("DEPRECATION")
            intent?.getParcelableExtra(EXTRA_DATA_INTENT)
        }

        if (resultCode != Activity.RESULT_OK || dataIntent == null) {
            lastServiceError = "Screen capture permission was not granted."
            stopSelf()
            return START_NOT_STICKY
        }

        val preferredCodec = intent?.getStringExtra(EXTRA_CODEC) ?: "auto"
        activeBitrateMbps = (intent?.getIntExtra(EXTRA_BITRATE_MBPS, 20) ?: 20).coerceIn(5, 80).toLong()
        activeMaxLongEdge = (intent?.getIntExtra(EXTRA_MAX_LONG_EDGE, 1920) ?: 1920).coerceIn(720, 2560).toUInt()

        startForegroundCompat()

        val ht = HandlerThread("reach-mp-cb").apply { start() }
        callbackThread = ht
        callbackHandler = Handler(ht.looper)

        try {
            val mpm = getSystemService(Context.MEDIA_PROJECTION_SERVICE) as MediaProjectionManager
            val mp = mpm.getMediaProjection(resultCode, dataIntent)
                ?: error("MediaProjectionManager returned null projection")
            mp.registerCallback(projectionCallback, callbackHandler)
            mediaProjection = mp

            val (physW, physH, dpi) = readScreenMetrics()
            currentDpi = dpi
            val target = computeAndroidHostEncodeSize(physW.toUInt(), physH.toUInt(), activeMaxLongEdge)
            currentWidth = target.width.toInt()
            currentHeight = target.height.toInt()

            val hwCodecs = AndroidScreenEncoder.supportedHardwareCodecs()
            val orderedCodecs = if (preferredCodec != "auto" && hwCodecs.contains(preferredCodec)) {
                listOf(preferredCodec) + hwCodecs.filter { it != preferredCodec }
            } else {
                hwCodecs
            }
            activeCodec = orderedCodecs.firstOrNull() ?: "h264"

            startAndroidHost(
                supportedCodecs = orderedCodecs,
                initialWidth = currentWidth.toUInt(),
                initialHeight = currentHeight.toUInt(),
                maxBitrateMbps = activeBitrateMbps.toUInt(),
            )

            val enc = AndroidScreenEncoder.create(
                codecKey = activeCodec,
                width = currentWidth,
                height = currentHeight,
                bitrateBps = activeBitrateMbps * 1_000_000L,
                fps = 60,
                onCodecSwitchRequested = { nextCodec ->
                    callbackHandler?.post {
                        rebuildEncoderAndResizeDisplay(nextCodec, currentWidth, currentHeight)
                    }
                },
            )
            screenEncoder = enc

            virtualDisplay = mp.createVirtualDisplay(
                "ReachScreenHost",
                currentWidth,
                currentHeight,
                currentDpi,
                DisplayManager.VIRTUAL_DISPLAY_FLAG_AUTO_MIRROR,
                enc.inputSurface,
                null,
                callbackHandler,
            )

            updateAndroidHostStreamGeometry(activeCodec, currentWidth.toUInt(), currentHeight.toUInt(), 60_000u)
            AndroidHostInputRouter.start(applicationContext)
            startClipboardSync()
            isRunning = true
            lastServiceError = ""
            logInfo("AndroidHostService started: ${currentWidth}x${currentHeight} codec=$activeCodec")
        } catch (t: Throwable) {
            lastServiceError = t.message ?: t.toString()
            logInfo("AndroidHostService start failed: $lastServiceError")
            shutdownSession(clearError = false)
            stopSelf()
        }

        return START_NOT_STICKY
    }

    private fun rebuildEncoderAndResizeDisplay(nextCodec: String, nextW: Int, nextH: Int) {
        val mp = mediaProjection ?: return
        val oldEnc = screenEncoder
        screenEncoder = null
        runCatching { oldEnc?.release() }

        activeCodec = nextCodec
        currentWidth = nextW
        currentHeight = nextH

        val enc = runCatching {
            AndroidScreenEncoder.create(
                codecKey = nextCodec,
                width = nextW,
                height = nextH,
                bitrateBps = activeBitrateMbps * 1_000_000L,
                fps = 60,
                onCodecSwitchRequested = { sw ->
                    callbackHandler?.post {
                        rebuildEncoderAndResizeDisplay(sw, currentWidth, currentHeight)
                    }
                },
            )
        }.getOrElse { err ->
            lastServiceError = "Encoder rebuild failed ($nextCodec ${nextW}x${nextH}): ${err.message}"
            shutdownSession(clearError = false)
            stopSelf()
            return
        }

        screenEncoder = enc
        val vd = virtualDisplay
        if (vd != null) {
            vd.resize(nextW, nextH, currentDpi)
            vd.surface = enc.inputSurface
        } else {
            virtualDisplay = mp.createVirtualDisplay(
                "ReachScreenHost",
                nextW,
                nextH,
                currentDpi,
                DisplayManager.VIRTUAL_DISPLAY_FLAG_AUTO_MIRROR,
                enc.inputSurface,
                null,
                callbackHandler,
            )
        }
        updateAndroidHostStreamGeometry(nextCodec, nextW.toUInt(), nextH.toUInt(), 60_000u)
    }

    @Suppress("DEPRECATION")
    private fun readScreenMetrics(): Triple<Int, Int, Int> {
        val wm = getSystemService(Context.WINDOW_SERVICE) as WindowManager
        val dpi = resources.displayMetrics.densityDpi.coerceAtLeast(160)
        return if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            val b = wm.currentWindowMetrics.bounds
            Triple(b.width(), b.height(), dpi)
        } else {
            val dm = DisplayMetrics()
            wm.defaultDisplay?.getRealMetrics(dm)
            Triple(dm.widthPixels.coerceAtLeast(720), dm.heightPixels.coerceAtLeast(1280), dpi)
        }
    }

    private fun startForegroundCompat() {
        val nm = getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            val chan = NotificationChannel(
                CHANNEL_ID,
                "Reach Screen Sharing Host",
                NotificationManager.IMPORTANCE_LOW,
            )
            nm.createNotificationChannel(chan)
        }

        val stopIntent = Intent(this, AndroidHostService::class.java).apply { action = ACTION_STOP }
        val stopPending = PendingIntent.getService(
            this,
            1,
            stopIntent,
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )
        val openIntent = Intent(this, MainActivity::class.java)
        val openPending = PendingIntent.getActivity(
            this,
            2,
            openIntent,
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )

        val builder = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            Notification.Builder(this, CHANNEL_ID)
        } else {
            @Suppress("DEPRECATION")
            Notification.Builder(this)
        }
        val notif = builder
            .setContentTitle("Reach Host Active")
            .setContentText("Sharing Android screen over Reach")
            .setSmallIcon(android.R.drawable.presence_video_online)
            .setContentIntent(openPending)
            .addAction(Notification.Action.Builder(null, "Stop", stopPending).build())
            .setOngoing(true)
            .build()

        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            startForeground(NOTIF_ID, notif, ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PROJECTION)
        } else {
            startForeground(NOTIF_ID, notif)
        }
    }

    private fun startClipboardSync() {
        stopClipboardSync()
        val cm = getSystemService(Context.CLIPBOARD_SERVICE) as? ClipboardManager
        val sched = Executors.newSingleThreadScheduledExecutor()
        clipboardManager = cm
        clipScheduler = sched

        if (cm != null) {
            val listener = ClipboardManager.OnPrimaryClipChangedListener {
                if (System.currentTimeMillis() < suppressLocalClipUntilMs || !getAllowClipboardSync()) {
                    return@OnPrimaryClipChangedListener
                }
                sched.execute {
                    val clip = ClipboardHelper.readCurrentClip(applicationContext) ?: return@execute
                    when (clip) {
                        is LocalClip.Text -> runCatching { sendClipboardText(clip.text) }
                        is LocalClip.PngBytes -> runCatching { sendClipboardImagePng(clip.bytes) }
                    }
                }
            }
            clipListener = listener
            mainHandler.post { runCatching { cm.addPrimaryClipChangedListener(listener) } }
        }

        sched.scheduleWithFixedDelay({
            if (!getAllowClipboardSync()) return@scheduleWithFixedDelay
            val ev = runCatching { takeIncomingClipboard() }.getOrNull() ?: return@scheduleWithFixedDelay
            if (ev.kind == "text" || ev.kind == "image_png") {
                suppressLocalClipUntilMs = System.currentTimeMillis() + 900L
                mainHandler.post { ClipboardHelper.applyIncomingClip(applicationContext, ev) }
            }
        }, 250L, 250L, TimeUnit.MILLISECONDS)
    }

    private fun stopClipboardSync() {
        val listener = clipListener
        val cm = clipboardManager
        clipListener = null
        clipboardManager = null
        if (listener != null && cm != null) {
            mainHandler.post { runCatching { cm.removePrimaryClipChangedListener(listener) } }
        }
        runCatching { clipScheduler?.shutdownNow() }
        clipScheduler = null
    }

    private fun shutdownSession(clearError: Boolean) {
        isRunning = false
        if (clearError) lastServiceError = ""
        stopClipboardSync()
        AndroidHostInputRouter.stop()
        runCatching { virtualDisplay?.release() }
        virtualDisplay = null
        runCatching { screenEncoder?.release() }
        screenEncoder = null
        runCatching {
            mediaProjection?.unregisterCallback(projectionCallback)
            mediaProjection?.stop()
        }
        mediaProjection = null
        stopAndroidHost()
        runCatching { callbackThread?.quitSafely() }
        callbackThread = null
        callbackHandler = null
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.N) {
            runCatching { stopForeground(STOP_FOREGROUND_REMOVE) }
        }
    }

    override fun onDestroy() {
        shutdownSession(clearError = false)
        super.onDestroy()
    }

    companion object {
        private const val CHANNEL_ID = "reach_host_projection"
        private const val NOTIF_ID = 9001
        private const val ACTION_STOP = "dev.reach.android.HOST_STOP"
        private const val EXTRA_RESULT_CODE = "result_code"
        private const val EXTRA_DATA_INTENT = "data_intent"
        private const val EXTRA_CODEC = "codec"
        private const val EXTRA_BITRATE_MBPS = "bitrate_mbps"
        private const val EXTRA_MAX_LONG_EDGE = "max_long_edge"

        @Volatile
        var isRunning: Boolean = false
            private set

        @Volatile
        var lastServiceError: String = ""
            private set

        fun start(
            context: Context,
            resultCode: Int,
            data: Intent,
            preferredCodec: String,
            bitrateMbps: Int,
            maxLongEdge: Int,
        ) {
            val intent = Intent(context, AndroidHostService::class.java).apply {
                putExtra(EXTRA_RESULT_CODE, resultCode)
                putExtra(EXTRA_DATA_INTENT, data)
                putExtra(EXTRA_CODEC, preferredCodec)
                putExtra(EXTRA_BITRATE_MBPS, bitrateMbps)
                putExtra(EXTRA_MAX_LONG_EDGE, maxLongEdge)
            }
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                context.startForegroundService(intent)
            } else {
                context.startService(intent)
            }
        }

        fun stop(context: Context) {
            val intent = Intent(context, AndroidHostService::class.java).apply {
                action = ACTION_STOP
            }
            context.startService(intent)
        }
    }
}
