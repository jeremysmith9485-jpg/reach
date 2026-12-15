package dev.reach.android

import android.graphics.Color
import android.graphics.Paint
import android.media.MediaCodec
import android.media.MediaCodecInfo
import android.media.MediaCodecList
import android.media.MediaFormat
import android.os.Build
import android.os.Bundle
import android.os.SystemClock
import android.view.Surface
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicLong
import uniffi.reach_android.logInfo
import uniffi.reach_android.pollAndroidHostEncoderControl
import uniffi.reach_android.submitAndroidHostVideoFrame

/**
 * Low-latency hardware MediaCodec Surface encoder feeding Reach's Rust QUIC host (`submitAndroidHostVideoFrame`).
 */
class AndroidScreenEncoder private constructor(
    val codecKey: String,
    val width: Int,
    val height: Int,
    private val codec: MediaCodec,
    val inputSurface: Surface,
    private val initialBitrateBps: Long,
    private val onCodecSwitchRequested: ((String) -> Unit)?,
) {
    private val running = AtomicBoolean(true)
    private var codecConfig: ByteArray? = null
    private val currentBitrate = AtomicLong(initialBitrateBps)
    private val drainThread: Thread

    init {
        drainThread = Thread({ drainLoop() }, "reach-mc-enc-drain").apply { start() }
    }

    private fun drainLoop() {
        val info = MediaCodec.BufferInfo()
        var lastControlCheckMs = 0L

        while (running.get()) {
            val nowMs = SystemClock.elapsedRealtime()
            if (onCodecSwitchRequested != null && nowMs - lastControlCheckMs >= 40L) {
                lastControlCheckMs = nowMs
                val ctrl = pollAndroidHostEncoderControl()
                if (ctrl.hasClient) {
                    if (ctrl.negotiatedCodec != codecKey) {
                        logInfo("Android host codec switch requested: $codecKey -> ${ctrl.negotiatedCodec}")
                        onCodecSwitchRequested.invoke(ctrl.negotiatedCodec)
                        break
                    }
                    if (ctrl.forceKeyframe) {
                        requestSyncFrame()
                    }
                    val tgtBps = ctrl.targetBitrateBps.toLong().coerceIn(3_000_000L, 80_000_000L)
                    val prevBps = currentBitrate.get()
                    if (prevBps > 0 && kotlin.math.abs(tgtBps - prevBps) * 100 / prevBps >= 15L) {
                        updateBitrate(tgtBps)
                    }
                }
            }

            val outIdx = try {
                codec.dequeueOutputBuffer(info, 25_000L)
            } catch (_: Throwable) {
                if (!running.get()) break
                continue
            }
            if (outIdx < 0) continue

            try {
                val outBuf = codec.getOutputBuffer(outIdx) ?: continue
                if (info.size > 0) {
                    outBuf.position(info.offset)
                    outBuf.limit(info.offset + info.size)
                    val raw = ByteArray(info.size)
                    outBuf.get(raw)

                    val isConfig = (info.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG) != 0
                    val isKey = (info.flags and MediaCodec.BUFFER_FLAG_KEY_FRAME) != 0
                    if (isConfig) {
                        codecConfig = raw
                    } else if (onCodecSwitchRequested != null) {
                        val payload = if (isKey) prependConfigIfNeeded(raw, codecConfig) else raw
                        submitAndroidHostVideoFrame(
                            data = payload,
                            captureTsUs = info.presentationTimeUs.coerceAtLeast(0L).toULong(),
                            isKeyframe = isKey,
                        )
                    }
                }
            } finally {
                runCatching { codec.releaseOutputBuffer(outIdx, false) }
            }
        }
    }

    fun requestSyncFrame() {
        runCatching {
            val b = Bundle().apply { putInt(MediaCodec.PARAMETER_KEY_REQUEST_SYNC_FRAME, 0) }
            codec.setParameters(b)
        }
    }

    fun updateBitrate(bps: Long) {
        currentBitrate.set(bps)
        runCatching {
            val b = Bundle().apply {
                putInt(MediaCodec.PARAMETER_KEY_VIDEO_BITRATE, bps.coerceIn(1_000_000L, 80_000_000L).toInt())
            }
            codec.setParameters(b)
        }
    }

    fun release() {
        if (!running.compareAndSet(true, false)) return
        runCatching { codec.signalEndOfInputStream() }
        runCatching { drainThread.join(600L) }
        runCatching { codec.stop() }
        runCatching { codec.release() }
        runCatching { inputSurface.release() }
    }

    companion object {
        fun mimeForCodec(key: String): String = when (key.lowercase()) {
            "av1" -> "video/av01"
            "hevc" -> "video/hevc"
            else -> "video/avc"
        }

        fun supportedHardwareCodecs(): List<String> {
            val infos = MediaCodecList(MediaCodecList.REGULAR_CODECS).codecInfos
            val result = mutableListOf<String>()
            for ((key, mime) in listOf("av1" to "video/av01", "hevc" to "video/hevc", "h264" to "video/avc")) {
                if (infos.any { it.isEncoder && !it.isSoftwareOnly && it.supportedTypes.any { t -> t.equals(mime, true) } }) {
                    result.add(key)
                }
            }
            if (!result.contains("h264")) result.add("h264")
            return result
        }

        private fun prependConfigIfNeeded(frame: ByteArray, cfg: ByteArray?): ByteArray {
            if (cfg == null || cfg.isEmpty()) return frame
            if (frame.size >= cfg.size) {
                var same = true
                for (i in cfg.indices) {
                    if (frame[i] != cfg[i]) {
                        same = false
                        break
                    }
                }
                if (same) return frame
            }
            val merged = ByteArray(cfg.size + frame.size)
            System.arraycopy(cfg, 0, merged, 0, cfg.size)
            System.arraycopy(frame, 0, merged, cfg.size, frame.size)
            return merged
        }

        private fun selectEncoderName(mime: String): String? {
            val infos = MediaCodecList(MediaCodecList.REGULAR_CODECS).codecInfos
            return infos.firstOrNull {
                it.isEncoder && !it.isSoftwareOnly && it.supportedTypes.any { t -> t.equals(mime, true) }
            }?.name
        }

        fun create(
            codecKey: String,
            width: Int,
            height: Int,
            bitrateBps: Long,
            fps: Int = 60,
            onCodecSwitchRequested: ((String) -> Unit)? = null,
        ): AndroidScreenEncoder {
            val mime = mimeForCodec(codecKey)
            val hwName = selectEncoderName(mime)
            val codec = if (hwName != null) {
                MediaCodec.createByCodecName(hwName)
            } else {
                MediaCodec.createEncoderByType(mime)
            }

            fun buildFormat(withCbr: Boolean): MediaFormat =
                MediaFormat.createVideoFormat(mime, width, height).apply {
                    setInteger(MediaFormat.KEY_COLOR_FORMAT, MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface)
                    setInteger(MediaFormat.KEY_BIT_RATE, bitrateBps.toInt())
                    setInteger(MediaFormat.KEY_FRAME_RATE, fps)
                    setInteger(MediaFormat.KEY_I_FRAME_INTERVAL, 2)
                    setInteger(MediaFormat.KEY_PRIORITY, 0)
                    setLong(MediaFormat.KEY_REPEAT_PREVIOUS_FRAME_AFTER, 100_000L)
                    if (withCbr) {
                        setInteger(
                            MediaFormat.KEY_BITRATE_MODE,
                            MediaCodecInfo.EncoderCapabilities.BITRATE_MODE_CBR,
                        )
                    }
                    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                        setInteger(MediaFormat.KEY_MAX_B_FRAMES, 0)
                    }
                    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                        setInteger(MediaFormat.KEY_LOW_LATENCY, 1)
                        setInteger(MediaFormat.KEY_LATENCY, 1)
                    }
                }

            try {
                codec.configure(buildFormat(withCbr = true), null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
            } catch (_: Throwable) {
                codec.reset()
                codec.configure(buildFormat(withCbr = false), null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
            }

            val surface = codec.createInputSurface()
            codec.start()
            return AndroidScreenEncoder(
                codecKey = codecKey,
                width = width,
                height = height,
                codec = codec,
                inputSurface = surface,
                initialBitrateBps = bitrateBps,
                onCodecSwitchRequested = onCodecSwitchRequested,
            )
        }

        /**
         * Run a 30-frame offscreen Surface -> hardware MediaCodec self-test without MediaProjection consent.
         */
        fun runHardwareEncoderSelfTest(preferredCodec: String): String {
            val codecKey = if (supportedHardwareCodecs().contains(preferredCodec)) {
                preferredCodec
            } else {
                supportedHardwareCodecs().firstOrNull() ?: "h264"
            }
            val w = 1280
            val h = 720
            val mime = mimeForCodec(codecKey)
            val hwName = selectEncoderName(mime) ?: "software-fallback"

            var cfgBytes: ByteArray? = null
            var encodedFrames = 0
            var keyFrames = 0
            var totalBytes = 0L

            val t0 = SystemClock.elapsedRealtimeNanos()
            val codec = if (hwName != "software-fallback") {
                MediaCodec.createByCodecName(hwName)
            } else {
                MediaCodec.createEncoderByType(mime)
            }
            try {
                val fmt = MediaFormat.createVideoFormat(mime, w, h).apply {
                    setInteger(MediaFormat.KEY_COLOR_FORMAT, MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface)
                    setInteger(MediaFormat.KEY_BIT_RATE, 12_000_000)
                    setInteger(MediaFormat.KEY_FRAME_RATE, 60)
                    setInteger(MediaFormat.KEY_I_FRAME_INTERVAL, 1)
                    setInteger(MediaFormat.KEY_PRIORITY, 0)
                    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                        setInteger(MediaFormat.KEY_MAX_B_FRAMES, 0)
                    }
                    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                        setInteger(MediaFormat.KEY_LOW_LATENCY, 1)
                    }
                }
                codec.configure(fmt, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
                val surface = codec.createInputSurface()
                codec.start()

                val paint = Paint()
                val info = MediaCodec.BufferInfo()
                for (i in 0 until 30) {
                    val canvas = try {
                        surface.lockHardwareCanvas()
                    } catch (_: Throwable) {
                        surface.lockCanvas(null)
                    }
                    canvas.drawColor(Color.rgb((i * 8) and 255, 40, (255 - i * 7) and 255))
                    paint.color = Color.WHITE
                    paint.textSize = 42f
                    canvas.drawText("Reach HW Encode Benchmark #$i ($codecKey)", 40f, 120f, paint)
                    surface.unlockCanvasAndPost(canvas)

                    while (true) {
                        val idx = codec.dequeueOutputBuffer(info, 5_000L)
                        if (idx < 0) break
                        if (info.size > 0) {
                            if ((info.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG) != 0) {
                                cfgBytes = ByteArray(info.size)
                            } else {
                                encodedFrames++
                                totalBytes += info.size.toLong()
                                if ((info.flags and MediaCodec.BUFFER_FLAG_KEY_FRAME) != 0) {
                                    keyFrames++
                                }
                            }
                        }
                        codec.releaseOutputBuffer(idx, false)
                    }
                }
                codec.signalEndOfInputStream()
                val flushDeadline = SystemClock.elapsedRealtime() + 600L
                while (SystemClock.elapsedRealtime() < flushDeadline) {
                    val idx = codec.dequeueOutputBuffer(info, 15_000L)
                    if (idx < 0) continue
                    if (info.size > 0 && (info.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG) == 0) {
                        encodedFrames++
                        totalBytes += info.size.toLong()
                        if ((info.flags and MediaCodec.BUFFER_FLAG_KEY_FRAME) != 0) keyFrames++
                    }
                    val eos = (info.flags and MediaCodec.BUFFER_FLAG_END_OF_STREAM) != 0
                    codec.releaseOutputBuffer(idx, false)
                    if (eos) break
                }
                val elapsedMs = (SystemClock.elapsedRealtimeNanos() - t0) / 1_000_000.0
                val fps = if (elapsedMs > 0) encodedFrames * 1000.0 / elapsedMs else 0.0
                val avgMs = if (encodedFrames > 0) elapsedMs / encodedFrames else 0.0
                surface.release()
                return "Android Hardware Encode Benchmark ($hwName / $codecKey ${w}x${h}):\n" +
                    "  frames=$encodedFrames/30, keyframes=$keyFrames, config=${cfgBytes?.size ?: 0}B, bytes=$totalBytes\n" +
                    "  throughput=%.1f fps | avg=%.2f ms/frame".format(fps, avgMs)
            } finally {
                runCatching { codec.stop() }
                runCatching { codec.release() }
            }
        }
    }
}
