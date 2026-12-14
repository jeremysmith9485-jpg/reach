package dev.reach.android

import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.graphics.Bitmap
import android.graphics.BitmapFactory
import androidx.core.content.FileProvider
import uniffi.reach_android.ClipboardEventInfo
import java.io.ByteArrayOutputStream
import java.io.File

sealed class LocalClip {
    data class Text(val text: String) : LocalClip()
    data class PngBytes(val bytes: ByteArray) : LocalClip()
}

object ClipboardHelper {
    private const val MAX_DIM = 4096

    fun readCurrentClip(context: Context): LocalClip? {
        val cm = context.getSystemService(Context.CLIPBOARD_SERVICE) as? ClipboardManager ?: return null
        val clip = cm.primaryClip ?: return null
        if (clip.itemCount == 0) return null
        val desc = clip.description
        val item = clip.getItemAt(0)

        val uri = item.uri
        if (uri != null && (desc.hasMimeType("image/*") || (context.contentResolver.getType(uri)?.startsWith("image/") == true))) {
            runCatching {
                context.contentResolver.openInputStream(uri)?.use { stream ->
                    val bmp = BitmapFactory.decodeStream(stream) ?: return@use null
                    val scaled = if (bmp.width > MAX_DIM || bmp.height > MAX_DIM) {
                        val ratio = MAX_DIM.toFloat() / maxOf(bmp.width, bmp.height).toFloat()
                        Bitmap.createScaledBitmap(
                            bmp,
                            (bmp.width * ratio).toInt().coerceAtLeast(1),
                            (bmp.height * ratio).toInt().coerceAtLeast(1),
                            true,
                        )
                    } else {
                        bmp
                    }
                    val baos = ByteArrayOutputStream()
                    scaled.compress(Bitmap.CompressFormat.PNG, 100, baos)
                    if (scaled !== bmp) scaled.recycle()
                    bmp.recycle()
                    baos.toByteArray()
                }
            }.getOrNull()?.let { png ->
                if (png.isNotEmpty()) return LocalClip.PngBytes(png)
            }
        }

        val text = item.coerceToText(context)?.toString()
        if (!text.isNullOrEmpty()) {
            return LocalClip.Text(text)
        }
        return null
    }

    fun applyIncomingClip(context: Context, ev: ClipboardEventInfo): Result<Unit> = runCatching {
        val cm = context.getSystemService(Context.CLIPBOARD_SERVICE) as? ClipboardManager
            ?: error("ClipboardManager unavailable")
        when (ev.kind) {
            "text" -> {
                cm.setPrimaryClip(ClipData.newPlainText("Reach", ev.text))
            }
            "image_png" -> {
                val clipDir = File(context.cacheDir, "clipboard").apply { mkdirs() }
                // Clean older temporary clipboard images before writing newest.
                clipDir.listFiles()?.forEach { f ->
                    if (f.isFile) runCatching { f.delete() }
                }
                val file = File(clipDir, "clip-${ev.seq}.png")
                file.writeBytes(ev.pngBytes)
                val uri = FileProvider.getUriForFile(
                    context,
                    "${context.packageName}.fileprovider",
                    file,
                )
                cm.setPrimaryClip(ClipData.newUri(context.contentResolver, "Reach Image", uri))
            }
        }
    }
}
