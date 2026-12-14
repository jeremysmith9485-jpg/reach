package dev.reach.android

import android.content.ContentValues
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.Environment
import android.provider.MediaStore
import android.provider.OpenableColumns
import android.webkit.MimeTypeMap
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

    fun copyUriToTempFile(context: Context, uri: Uri): Result<File> = runCatching {
        val resolver = context.contentResolver
        var rawName = "upload_${System.currentTimeMillis()}"
        resolver.query(uri, arrayOf(OpenableColumns.DISPLAY_NAME), null, null, null)?.use { c ->
            if (c.moveToFirst()) {
                val idx = c.getColumnIndex(OpenableColumns.DISPLAY_NAME)
                if (idx >= 0) {
                    val v = c.getString(idx)
                    if (!v.isNullOrBlank()) rawName = v
                }
            }
        }
        val cleanName = rawName.replace(Regex("""[/\\:\u0000-\u001F]"""), "_").ifBlank { "file" }
        val outDir = File(context.cacheDir, "outgoing").apply { mkdirs() }
        val outFile = File(outDir, cleanName)
        resolver.openInputStream(uri)?.use { input ->
            outFile.outputStream().use { output ->
                input.copyTo(output, bufferSize = 64 * 1024)
            }
        } ?: error("Could not read selected document")
        outFile
    }

    fun saveFileToDownloads(context: Context, sourceFile: File, displayName: String): Result<String> = runCatching {
        require(sourceFile.isFile) { "Received file no longer exists" }
        val ext = displayName.substringAfterLast('.', "").lowercase(Locale.US)
        val mime = if (ext.isNotEmpty()) {
            MimeTypeMap.getSingleton().getMimeTypeFromExtension(ext) ?: "application/octet-stream"
        } else {
            "application/octet-stream"
        }
        val values = ContentValues().apply {
            put(MediaStore.Downloads.DISPLAY_NAME, displayName)
            put(MediaStore.Downloads.MIME_TYPE, mime)
            put(MediaStore.Downloads.RELATIVE_PATH, "${Environment.DIRECTORY_DOWNLOADS}/Reach Inbox")
            put(MediaStore.Downloads.IS_PENDING, 1)
        }
        val resolver = context.contentResolver
        val uri = resolver.insert(MediaStore.Downloads.EXTERNAL_CONTENT_URI, values)
            ?: error("MediaStore.Downloads returned null Uri")
        resolver.openOutputStream(uri)?.use { out ->
            sourceFile.inputStream().use { input ->
                input.copyTo(out, bufferSize = 64 * 1024)
            }
        } ?: error("Failed to open Downloads output stream")
        val finish = ContentValues().apply { put(MediaStore.Downloads.IS_PENDING, 0) }
        resolver.update(uri, finish, null, null)
        "Downloads/Reach Inbox/$displayName"
    }
}
