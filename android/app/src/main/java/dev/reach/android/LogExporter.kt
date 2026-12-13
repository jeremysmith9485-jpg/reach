package dev.reach.android

import android.content.ContentValues
import android.content.Context
import android.content.Intent
import android.os.Environment
import android.provider.MediaStore
import androidx.core.content.FileProvider
import java.io.File
import java.text.SimpleDateFormat
import java.util.Date
import java.util.Locale

data class ExportedLogResult(
    val displayPath: String,
    val shareFile: File,
)

object LogExporter {
    fun exportReport(context: Context, reportText: String): Result<ExportedLogResult> = runCatching {
        val stamp = SimpleDateFormat("yyyyMMdd-HHmmss", Locale.US).format(Date())
        val filename = "Reach-Android-Logs-$stamp.txt"

        // Always keep a copy in app cache for FileProvider sharing.
        val cacheDir = File(context.cacheDir, "logs").apply { mkdirs() }
        val shareFile = File(cacheDir, filename)
        shareFile.writeText(reportText)

        // Write atomically to public Downloads via MediaStore (zero storage permission needed on Android 10+).
        val values = ContentValues().apply {
            put(MediaStore.Downloads.DISPLAY_NAME, filename)
            put(MediaStore.Downloads.MIME_TYPE, "text/plain")
            put(MediaStore.Downloads.RELATIVE_PATH, Environment.DIRECTORY_DOWNLOADS)
            put(MediaStore.Downloads.IS_PENDING, 1)
        }
        val resolver = context.contentResolver
        val uri = resolver.insert(MediaStore.Downloads.EXTERNAL_CONTENT_URI, values)
            ?: error("MediaStore.Downloads returned null Uri")
        resolver.openOutputStream(uri)?.use { out ->
            out.write(reportText.toByteArray(Charsets.UTF_8))
        } ?: error("Failed to open Downloads output stream")

        val finish = ContentValues().apply {
            put(MediaStore.Downloads.IS_PENDING, 0)
        }
        resolver.update(uri, finish, null, null)

        ExportedLogResult(
            displayPath = "Downloads/$filename",
            shareFile = shareFile,
        )
    }

    fun shareLogFile(context: Context, file: File) {
        val uri = FileProvider.getUriForFile(
            context,
            "${context.packageName}.fileprovider",
            file,
        )
        val intent = Intent(Intent.ACTION_SEND).apply {
            type = "text/plain"
            putExtra(Intent.EXTRA_STREAM, uri)
            putExtra(Intent.EXTRA_SUBJECT, file.name)
            addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
        }
        context.startActivity(Intent.createChooser(intent, "Share Reach Diagnostic Logs"))
    }
}
