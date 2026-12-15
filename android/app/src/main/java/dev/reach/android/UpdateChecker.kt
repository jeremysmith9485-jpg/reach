package dev.reach.android

import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import uniffi.reach_android.UpdateCheckInfo
import uniffi.reach_android.getUpdateApiUrl
import uniffi.reach_android.parseGithubUpdateJson
import java.net.HttpURLConnection
import java.net.URL

object UpdateChecker {
    suspend fun checkLatest(): Result<UpdateCheckInfo> = withContext(Dispatchers.IO) {
        runCatching {
            val conn = (URL(getUpdateApiUrl()).openConnection() as HttpURLConnection).apply {
                requestMethod = "GET"
                connectTimeout = 8000
                readTimeout = 8000
                setRequestProperty("Accept", "application/vnd.github+json")
                setRequestProperty("User-Agent", "Reach-Android")
            }
            try {
                val code = conn.responseCode
                if (code !in 200..299) {
                    error("GitHub Releases API returned HTTP $code")
                }
                val body = conn.inputStream.bufferedReader().use { it.readText() }
                parseGithubUpdateJson(body)
            } finally {
                conn.disconnect()
            }
        }
    }
}
