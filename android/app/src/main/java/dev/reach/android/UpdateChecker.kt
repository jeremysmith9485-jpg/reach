package dev.reach.android

import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.Build
import android.provider.Settings
import androidx.core.content.FileProvider
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import uniffi.reach_android.UpdateCheckInfo
import uniffi.reach_android.getUpdateApiUrl
import uniffi.reach_android.parseGithubUpdateJson
import uniffi.reach_android.parseSha256ForAsset
import java.io.File
import java.io.FileOutputStream
import java.net.HttpURLConnection
import java.net.URL
import java.security.MessageDigest

sealed class UpdateInstallState {
    data object Idle : UpdateInstallState()
    data class Downloading(val downloadedBytes: Long, val totalBytes: Long) : UpdateInstallState()
    data object Verifying : UpdateInstallState()
    data class ReadyToInstall(val apkFile: File, val note: String? = null) : UpdateInstallState()
    data class Error(val message: String) : UpdateInstallState()
}

object UpdateChecker {
    suspend fun checkLatest(): Result<UpdateCheckInfo> = withContext(Dispatchers.IO) {
        runCatching {
            val conn = openFollowingRedirects(
                getUpdateApiUrl(),
                accept = "application/vnd.github+json",
            )
            try {
                val body = conn.inputStream.bufferedReader().use { it.readText() }
                parseGithubUpdateJson(body)
            } finally {
                conn.disconnect()
            }
        }
    }

    suspend fun downloadAndVerifyApk(
        context: Context,
        info: UpdateCheckInfo,
        onProgress: (downloadedBytes: Long, totalBytes: Long) -> Unit,
    ): Result<File> = withContext(Dispatchers.IO) {
        runCatching {
            val apkUrl = info.apkDownloadUrl
            require(apkUrl.isNotEmpty()) { "Release did not include an Android APK download URL." }
            val sumsUrl = info.checksumsUrl
            require(sumsUrl.isNotEmpty()) { "Release did not include SHA256SUMS.txt." }
            val apkName = info.apkName.ifEmpty { "Reach-arm64.apk" }

            val sumsText = openFollowingRedirects(sumsUrl).let { conn ->
                try {
                    conn.inputStream.bufferedReader().use { it.readText() }
                } finally {
                    conn.disconnect()
                }
            }
            val expectedHash = parseSha256ForAsset(sumsText, apkName)
            require(expectedHash.isNotEmpty()) { "Checksum for $apkName not found in SHA256SUMS.txt." }

            val updateDir = File(context.cacheDir, "updates").apply { mkdirs() }
            val cleanVer = info.latestVersion.replace(Regex("[^0-9A-Za-z._-]"), "_")
            val finalFile = File(updateDir, "Reach-v$cleanVer.apk")
            val partFile = File(updateDir, "Reach-v$cleanVer.apk.part")

            // Clean up any older cached APKs before writing the new one.
            updateDir.listFiles()?.forEach { f ->
                if (f != finalFile && (f.name.endsWith(".apk") || f.name.endsWith(".part"))) {
                    f.delete()
                }
            }

            val conn = openFollowingRedirects(apkUrl, readTimeoutMs = 30000)
            try {
                val contentLen = conn.contentLengthLong.takeIf { it > 0 }
                    ?: info.apkSizeBytes.toLong().coerceAtLeast(0L)
                val digest = MessageDigest.getInstance("SHA-256")
                val buf = ByteArray(64 * 1024)
                var downloaded = 0L
                var lastReportMs = 0L

                withContext(Dispatchers.Main) { onProgress(0L, contentLen) }

                conn.inputStream.use { input ->
                    FileOutputStream(partFile).use { out ->
                        while (true) {
                            val n = input.read(buf)
                            if (n <= 0) break
                            out.write(buf, 0, n)
                            digest.update(buf, 0, n)
                            downloaded += n
                            val now = System.currentTimeMillis()
                            if (now - lastReportMs >= 120L) {
                                lastReportMs = now
                                val cur = downloaded
                                withContext(Dispatchers.Main) { onProgress(cur, contentLen) }
                            }
                        }
                        out.fd.sync()
                    }
                }
                withContext(Dispatchers.Main) { onProgress(downloaded, contentLen) }

                val actualHash = digest.digest().joinToString("") { "%02x".format(it) }
                if (!actualHash.equals(expectedHash, ignoreCase = true)) {
                    partFile.delete()
                    error("SHA-256 mismatch: expected $expectedHash, got $actualHash")
                }

                if (finalFile.exists()) {
                    finalFile.delete()
                }
                check(partFile.renameTo(finalFile)) { "Could not finalize ${finalFile.name}" }
                finalFile
            } catch (t: Throwable) {
                partFile.delete()
                throw t
            } finally {
                conn.disconnect()
            }
        }
    }

    /**
     * Launches Android's package installer UI for [apkFile].
     * Returns `true` if the installer sheet opened immediately, or `false` if we opened
     * the system "Install unknown apps" permission screen first.
     */
    fun launchApkInstaller(context: Context, apkFile: File): Result<Boolean> = runCatching {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O &&
            !context.packageManager.canRequestPackageInstalls()
        ) {
            val permIntent = Intent(
                Settings.ACTION_MANAGE_UNKNOWN_APP_SOURCES,
                Uri.parse("package:${context.packageName}"),
            ).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
            context.startActivity(permIntent)
            false
        } else {
            val contentUri = FileProvider.getUriForFile(
                context,
                "${context.packageName}.fileprovider",
                apkFile,
            )
            val installIntent = Intent(Intent.ACTION_VIEW).apply {
                setDataAndType(contentUri, "application/vnd.android.package-archive")
                addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
                addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
            }
            context.startActivity(installIntent)
            true
        }
    }

    private fun openFollowingRedirects(
        startUrl: String,
        accept: String? = null,
        readTimeoutMs: Int = 10000,
    ): HttpURLConnection {
        var current = startUrl
        repeat(6) {
            val conn = (URL(current).openConnection() as HttpURLConnection).apply {
                requestMethod = "GET"
                instanceFollowRedirects = false
                connectTimeout = 10000
                readTimeout = readTimeoutMs
                setRequestProperty("User-Agent", "Reach-Android")
                if (!accept.isNullOrEmpty()) {
                    setRequestProperty("Accept", accept)
                }
            }
            val code = conn.responseCode
            if (code in 200..299) {
                return conn
            }
            if (code == HttpURLConnection.HTTP_MOVED_PERM ||
                code == HttpURLConnection.HTTP_MOVED_TEMP ||
                code == HttpURLConnection.HTTP_SEE_OTHER ||
                code == 307 ||
                code == 308
            ) {
                val loc = conn.getHeaderField("Location")
                conn.disconnect()
                require(!loc.isNullOrBlank()) { "Redirect missing Location header" }
                current = URL(URL(current), loc).toString()
            } else {
                conn.disconnect()
                error("HTTP $code downloading $current")
            }
        }
        error("Too many HTTP redirects for $startUrl")
    }
}
