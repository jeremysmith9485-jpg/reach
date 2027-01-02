package dev.reach.android

import android.graphics.SurfaceTexture
import android.media.MediaCodec
import android.media.MediaCodecInfo
import android.media.MediaCodecList
import android.media.MediaFormat
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.os.Process
import android.view.Surface
import android.view.TextureView
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.viewinterop.AndroidView
import java.util.concurrent.ConcurrentHashMap
import uniffi.reach_android.EncodedVideoFrame
import uniffi.reach_android.logInfo
import uniffi.reach_android.pollNextVideoFrame
import uniffi.reach_android.reportDecodeStats
import uniffi.reach_android.requestKeyframe
import uniffi.reach_android.setVideoSurfaceActive

@Composable
fun VideoDecoderSurface(
    modifier: Modifier = Modifier,
    streamWidth: Int,
    streamHeight: Int,
    resizeFrozen: Boolean,
    transformController: ViewportTransformController,
) {
    val curW by rememberUpdatedState(streamWidth)
    val curH by rememberUpdatedState(streamHeight)
    val _resizeFrozen = resizeFrozen

    Box(modifier = modifier.background(Color.Black)) {
        AndroidView(
            modifier = Modifier.fillMaxSize(),
            factory = { ctx ->
                TextureView(ctx).apply {
                    isOpaque = false
                    val controller = TextureDecoderController(transformController)
                    tag = controller
                    surfaceTextureListener = controller
                    transformController.attachTextureView(this)
                }
            },
            update = { view ->
                transformController.attachTextureView(view)
                transformController.updateStreamSize(curW, curH)
            },
            onRelease = { view ->
                transformController.attachTextureView(null)
                (view.tag as? TextureDecoderController)?.stopAndRelease()
            },
        )
    }

    DisposableEffect(Unit) {
        onDispose {
            transformController.attachTextureView(null)
            reportDecodeStats(0u, 0.0, 0.0, "")
        }
    }
}

private class TextureDecoderController(
    private val transformController: ViewportTransformController,
) : TextureView.SurfaceTextureListener {
    private val lock = Any()
    private val mainHandler = Handler(Looper.getMainLooper())
    private var decoder: LowLatencyVideoDecoder? = null
    private var outputSurface: Surface? = null

    override fun onSurfaceTextureAvailable(surfaceTexture: SurfaceTexture, width: Int, height: Int) {
        transformController.updateViewSize(width, height)
        synchronized(lock) {
            decoder?.stop()
            outputSurface?.release()
            val surface = Surface(surfaceTexture)
            outputSurface = surface
            decoder = LowLatencyVideoDecoder(surface) { w, h ->
                mainHandler.post { transformController.updateStreamSize(w, h) }
            }.also { it.start() }
        }
        setVideoSurfaceActive(true)
        requestKeyframe()
    }

    override fun onSurfaceTextureSizeChanged(surfaceTexture: SurfaceTexture, width: Int, height: Int) {
        transformController.updateViewSize(width, height)
    }

    override fun onSurfaceTextureDestroyed(surfaceTexture: SurfaceTexture): Boolean {
        stopAndRelease()
        return true
    }

    override fun onSurfaceTextureUpdated(surfaceTexture: SurfaceTexture) = Unit

    fun stopAndRelease() {
        val d: LowLatencyVideoDecoder?
        val s: Surface?
        synchronized(lock) {
            d = decoder
            decoder = null
            s = outputSurface
            outputSurface = null
        }
        // Always stop the MediaCodec worker thread before releasing the backing Surface.
        d?.stop()
        s?.release()
        setVideoSurfaceActive(false)
    }
}

private class LowLatencyVideoDecoder(
    private val surface: Surface,
    private val onVideoSizeChanged: (Int, Int) -> Unit,
) {
    @Volatile
    private var running = false
    private var worker: Thread? = null

    private var activeCodec: MediaCodec? = null
    private var activeCodecName = ""
    private var activeKey: StreamConfig? = null
    private var awaitingKeyframe = true
    private var lastKfReqMs = 0L
    private var consecutiveInputTimeouts = 0
    private var inFlightFrames = 0
    private var firstUnrenderedInputMs = 0L

    private val submitNsByPts = ConcurrentHashMap<Long, Long>()
    private val latencyWindow = ArrayDeque<Double>(128)
    private var renderedInWindow = 0u
    private var lastStatsReportNs = System.nanoTime()
    private val bufInfo = MediaCodec.BufferInfo()

    private data class StreamConfig(
        val codec: String,
        val width: Int,
        val height: Int,
        val streamGen: UInt,
        val isHdr10Bit: Boolean,
    )

    fun start() {
        if (running) return
        running = true
        worker = Thread({ runLoop() }, "ReachMediaCodec").apply {
            isDaemon = true
            start()
        }
    }

    fun stop() {
        running = false
        val t = worker
        worker = null
        if (t != null && t !== Thread.currentThread()) {
            runCatching { t.join(700) }
        }
    }

    private fun runLoop() {
        runCatching { Process.setThreadPriority(Process.THREAD_PRIORITY_URGENT_DISPLAY) }
        try {
            while (running && surface.isValid) {
                try {
                    if (inFlightFrames > 0) {
                        drainOutput(timeoutUs = 4_000)
                        if (inFlightFrames > 0 &&
                            firstUnrenderedInputMs > 0L &&
                            System.currentTimeMillis() - firstUnrenderedInputMs >= 1_500L
                        ) {
                            logInfo("MediaCodec output stalled for 1.5s ($inFlightFrames in-flight); resetting decoder")
                            releaseCodec()
                            awaitingKeyframe = true
                            triggerKeyframeRequest()
                            continue
                        }
                    }

                    val pollMs = if (inFlightFrames > 0) 4u else 20u
                    val frame = pollNextVideoFrame(pollMs)
                    if (!running || !surface.isValid) break

                    if (frame == null) {
                        drainOutput(timeoutUs = 0)
                        if (awaitingKeyframe) {
                            triggerKeyframeRequest()
                        }
                        maybeReportStats()
                        continue
                    }

                    val cfg = StreamConfig(
                        codec = frame.codec,
                        width = frame.width.toInt().coerceAtLeast(16),
                        height = frame.height.toInt().coerceAtLeast(16),
                        streamGen = frame.streamGen,
                        isHdr10Bit = frame.isHdr10bit,
                    )

                    if (activeKey != cfg || activeCodec == null) {
                        reconfigure(cfg)
                    }

                    if (awaitingKeyframe && !frame.isKeyframe) {
                        drainOutput(timeoutUs = 0)
                        triggerKeyframeRequest()
                        continue
                    }
                    if (frame.isKeyframe) {
                        awaitingKeyframe = false
                    }

                    val codec = activeCodec ?: continue
                    feedFrame(codec, frame)
                    drainOutput(timeoutUs = 4_000)
                    maybeReportStats()
                } catch (t: Throwable) {
                    logInfo("Android MediaCodec recoverable error: ${t.message ?: t}")
                    releaseCodec()
                    awaitingKeyframe = true
                    triggerKeyframeRequest()
                    if (running && surface.isValid) {
                        runCatching { Thread.sleep(120) }
                    }
                }
            }
        } finally {
            releaseCodec()
            reportDecodeStats(0u, 0.0, 0.0, "")
        }
    }

    private fun mimeForCodec(codec: String): String = when (codec.lowercase()) {
        "av1" -> "video/av01"
        "hevc", "h265" -> MediaFormat.MIMETYPE_VIDEO_HEVC
        else -> MediaFormat.MIMETYPE_VIDEO_AVC
    }

    private fun supportsHdr10Profile(mime: String, caps: MediaCodecInfo.CodecCapabilities): Boolean {
        val levels = caps.profileLevels ?: return false
        return when {
            mime.equals(MediaFormat.MIMETYPE_VIDEO_HEVC, ignoreCase = true) -> levels.any {
                it.profile == MediaCodecInfo.CodecProfileLevel.HEVCProfileMain10 ||
                    it.profile == MediaCodecInfo.CodecProfileLevel.HEVCProfileMain10HDR10 ||
                    it.profile == MediaCodecInfo.CodecProfileLevel.HEVCProfileMain10HDR10Plus
            }
            mime.equals("video/av01", ignoreCase = true) && Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q -> levels.any {
                it.profile == MediaCodecInfo.CodecProfileLevel.AV1ProfileMain10 ||
                    it.profile == MediaCodecInfo.CodecProfileLevel.AV1ProfileMain10HDR10 ||
                    it.profile == MediaCodecInfo.CodecProfileLevel.AV1ProfileMain10HDR10Plus
            }
            else -> false
        }
    }

    private fun selectDecoder(mime: String, requireHdr10: Boolean): MediaCodec {
        val infos = MediaCodecList(MediaCodecList.REGULAR_CODECS).codecInfos
        var bestHwHdrLowLat: MediaCodecInfo? = null
        var bestHwHdr: MediaCodecInfo? = null
        var bestHwLowLat: MediaCodecInfo? = null
        var bestHw: MediaCodecInfo? = null

        for (info in infos) {
            if (info.isEncoder) continue
            if (!info.supportedTypes.any { it.equals(mime, ignoreCase = true) }) continue
            val isHw = !info.isSoftwareOnly
            if (!isHw) continue
            val caps = runCatching { info.getCapabilitiesForType(mime) }.getOrNull()
            val hasLowLatFeature = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R && caps != null) {
                caps.isFeatureSupported(MediaCodecInfo.CodecCapabilities.FEATURE_LowLatency)
            } else {
                false
            }
            val hasHdr10 = requireHdr10 && caps != null && supportsHdr10Profile(mime, caps)
            if (hasHdr10 && hasLowLatFeature && bestHwHdrLowLat == null) {
                bestHwHdrLowLat = info
            }
            if (hasHdr10 && bestHwHdr == null) {
                bestHwHdr = info
            }
            if (hasLowLatFeature && bestHwLowLat == null) {
                bestHwLowLat = info
            }
            if (bestHw == null) {
                bestHw = info
            }
        }

        val chosen = if (requireHdr10) {
            bestHwHdrLowLat ?: bestHwHdr ?: bestHwLowLat ?: bestHw
        } else {
            bestHwLowLat ?: bestHw
        }
        return if (chosen != null) {
            MediaCodec.createByCodecName(chosen.name)
        } else {
            MediaCodec.createDecoderByType(mime)
        }
    }

    private fun buildFormat(
        mime: String,
        width: Int,
        height: Int,
        isHdr10Bit: Boolean,
        includeVendorKeys: Boolean,
    ): MediaFormat {
        return MediaFormat.createVideoFormat(mime, width, height).apply {
            setInteger(MediaFormat.KEY_PRIORITY, 0)
            setInteger(MediaFormat.KEY_OPERATING_RATE, Short.MAX_VALUE.toInt())
            if (isHdr10Bit) {
                setInteger(MediaFormat.KEY_COLOR_STANDARD, MediaFormat.COLOR_STANDARD_BT2020)
                setInteger(MediaFormat.KEY_COLOR_TRANSFER, MediaFormat.COLOR_TRANSFER_ST2084)
                setInteger(MediaFormat.KEY_COLOR_RANGE, MediaFormat.COLOR_RANGE_LIMITED)
            }
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                setInteger(MediaFormat.KEY_LOW_LATENCY, 1)
            }
            if (includeVendorKeys) {
                setInteger("vendor.qti-ext-dec-low-latency.enable", 1)
                setInteger("vendor.qti-ext-dec-picture-order.enable", 1)
                setInteger("vendor.mtk.vdec.low.latency.enable", 1)
                setInteger("vendor.rtc-ext-dec-low-latency.enable", 1)
                setInteger("vendor.low-latency.enable", 1)
                setInteger("low-latency", 1)
            }
        }
    }

    private fun reconfigure(cfg: StreamConfig) {
        releaseCodec()
        awaitingKeyframe = true
        consecutiveInputTimeouts = 0
        inFlightFrames = 0
        firstUnrenderedInputMs = 0L
        submitNsByPts.clear()

        if (!surface.isValid) return
        val mime = mimeForCodec(cfg.codec)
        var codec = selectDecoder(mime, cfg.isHdr10Bit)
        var vendorKeysApplied = true
        try {
            codec.configure(
                buildFormat(mime, cfg.width, cfg.height, cfg.isHdr10Bit, includeVendorKeys = true),
                surface,
                null,
                0,
            )
            codec.start()
        } catch (_: Throwable) {
            vendorKeysApplied = false
            try {
                codec.reset()
                codec.configure(
                    buildFormat(mime, cfg.width, cfg.height, cfg.isHdr10Bit, includeVendorKeys = false),
                    surface,
                    null,
                    0,
                )
                codec.start()
            } catch (_: Throwable) {
                runCatching { codec.release() }
                codec = MediaCodec.createDecoderByType(mime)
                codec.configure(
                    buildFormat(mime, cfg.width, cfg.height, isHdr10Bit = false, includeVendorKeys = false),
                    surface,
                    null,
                    0,
                )
                codec.start()
            }
        }
        val name = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            codec.canonicalName
        } else {
            codec.name
        }
        runCatching { codec.setVideoScalingMode(MediaCodec.VIDEO_SCALING_MODE_SCALE_TO_FIT) }

        activeCodec = codec
        activeCodecName = name
        activeKey = cfg
        onVideoSizeChanged(cfg.width, cfg.height)
        logInfo(
            "Android MediaCodec started: $name ($mime ${cfg.width}x${cfg.height}, hdr10=${cfg.isHdr10Bit}, vendorLowLat=$vendorKeysApplied)",
        )
        reportDecodeStats(0u, 0.0, 0.0, name)
    }

    private fun releaseCodec() {
        val c = activeCodec
        activeCodec = null
        activeKey = null
        inFlightFrames = 0
        firstUnrenderedInputMs = 0L
        if (c != null) {
            runCatching { c.stop() }
            runCatching { c.release() }
        }
    }

    private fun triggerKeyframeRequest() {
        val nowMs = System.currentTimeMillis()
        if (nowMs - lastKfReqMs >= 450L) {
            lastKfReqMs = nowMs
            requestKeyframe()
        }
    }

    private fun feedFrame(codec: MediaCodec, frame: EncodedVideoFrame) {
        // Always drain completed outputs before requesting a fresh input buffer so
        // MediaCodec cannot stall when output buffers are full.
        drainOutput(timeoutUs = 0)
        var inIdx = try {
            codec.dequeueInputBuffer(25_000)
        } catch (t: Throwable) {
            logInfo("MediaCodec dequeueInputBuffer failed: ${t.message}")
            releaseCodec()
            awaitingKeyframe = true
            triggerKeyframeRequest()
            return
        }
        if (inIdx < 0) {
            drainOutput(timeoutUs = 5_000)
            inIdx = try {
                codec.dequeueInputBuffer(15_000)
            } catch (t: Throwable) {
                logInfo("MediaCodec retry dequeueInputBuffer failed: ${t.message}")
                releaseCodec()
                awaitingKeyframe = true
                triggerKeyframeRequest()
                return
            }
        }
        if (inIdx < 0) {
            consecutiveInputTimeouts += 1
            if (consecutiveInputTimeouts >= 3) {
                logInfo("MediaCodec wedged on input buffers; resetting decoder")
                releaseCodec()
                consecutiveInputTimeouts = 0
            }
            awaitingKeyframe = true
            triggerKeyframeRequest()
            return
        }
        consecutiveInputTimeouts = 0

        val buf = codec.getInputBuffer(inIdx) ?: run {
            awaitingKeyframe = true
            triggerKeyframeRequest()
            return
        }
        buf.clear()
        val payload = frame.data
        if (payload.size > buf.remaining()) {
            logInfo("MediaCodec input buffer too small (${buf.remaining()} < ${payload.size}); resetting for keyframe")
            codec.queueInputBuffer(inIdx, 0, 0, 0L, 0)
            awaitingKeyframe = true
            triggerKeyframeRequest()
            return
        }
        buf.put(payload)

        val ptsUs = frame.captureTsUs.toLong()
        if (submitNsByPts.size > 64) {
            submitNsByPts.clear()
        }
        submitNsByPts[ptsUs] = System.nanoTime()

        val flags = if (frame.isKeyframe) MediaCodec.BUFFER_FLAG_KEY_FRAME else 0
        try {
            codec.queueInputBuffer(inIdx, 0, payload.size, ptsUs, flags)
            inFlightFrames += 1
            if (firstUnrenderedInputMs == 0L) {
                firstUnrenderedInputMs = System.currentTimeMillis()
            }
        } catch (t: Throwable) {
            logInfo("MediaCodec queueInputBuffer failed: ${t.message}")
            releaseCodec()
            awaitingKeyframe = true
            triggerKeyframeRequest()
        }
    }

    private fun drainOutput(timeoutUs: Long) {
        val codec = activeCodec ?: return
        var wait = timeoutUs
        while (running) {
            val outIdx = try {
                codec.dequeueOutputBuffer(bufInfo, wait)
            } catch (t: Throwable) {
                logInfo("MediaCodec dequeueOutputBuffer failed: ${t.message}")
                releaseCodec()
                return
            }
            wait = 0
            when {
                outIdx >= 0 -> {
                    val render = bufInfo.size > 0
                    val doneNs = System.nanoTime()
                    codec.releaseOutputBuffer(outIdx, render)
                    inFlightFrames = (inFlightFrames - 1).coerceAtLeast(0)
                    firstUnrenderedInputMs = if (inFlightFrames == 0) 0L else System.currentTimeMillis()
                    if (render) {
                        renderedInWindow += 1u
                        val subNs = submitNsByPts.remove(bufInfo.presentationTimeUs)
                        if (subNs != null && doneNs >= subNs) {
                            val ms = (doneNs - subNs) / 1_000_000.0
                            if (latencyWindow.size >= 120) {
                                latencyWindow.removeFirst()
                            }
                            latencyWindow.addLast(ms)
                        }
                    }
                }
                outIdx == MediaCodec.INFO_OUTPUT_FORMAT_CHANGED -> {
                    val fmt = runCatching { codec.outputFormat }.getOrNull()
                    logInfo("Android MediaCodec output format changed: $fmt")
                    if (fmt != null) {
                        val dispW = if (fmt.containsKey("crop-right") && fmt.containsKey("crop-left")) {
                            fmt.getInteger("crop-right") - fmt.getInteger("crop-left") + 1
                        } else if (fmt.containsKey(MediaFormat.KEY_WIDTH)) {
                            fmt.getInteger(MediaFormat.KEY_WIDTH)
                        } else {
                            0
                        }
                        val dispH = if (fmt.containsKey("crop-bottom") && fmt.containsKey("crop-top")) {
                            fmt.getInteger("crop-bottom") - fmt.getInteger("crop-top") + 1
                        } else if (fmt.containsKey(MediaFormat.KEY_HEIGHT)) {
                            fmt.getInteger(MediaFormat.KEY_HEIGHT)
                        } else {
                            0
                        }
                        if (dispW > 0 && dispH > 0) {
                            onVideoSizeChanged(dispW, dispH)
                        }
                    }
                }
                else -> break
            }
        }
    }

    private fun maybeReportStats() {
        val now = System.nanoTime()
        val elapsedNs = now - lastStatsReportNs
        if (elapsedNs < 500_000_000L) return

        val elapsedSec = elapsedNs / 1_000_000_000.0
        val fps = if (elapsedSec > 0.0) {
            ((renderedInWindow.toDouble() / elapsedSec) + 0.5).toInt().coerceAtLeast(0).toUInt()
        } else {
            0u
        }
        renderedInWindow = 0u
        lastStatsReportNs = now

        val (p50, p99) = if (latencyWindow.isEmpty()) {
            0.0 to 0.0
        } else {
            val sorted = latencyWindow.sorted()
            val idx50 = ((sorted.size - 1) * 50) / 100
            val idx99 = ((sorted.size - 1) * 99) / 100
            sorted[idx50] to sorted[idx99]
        }
        reportDecodeStats(fps, p50, p99, activeCodecName)
    }
}
