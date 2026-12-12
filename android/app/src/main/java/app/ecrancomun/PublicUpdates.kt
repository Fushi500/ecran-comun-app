package app.ecrancomun

import android.app.DownloadManager
import android.content.Context
import android.net.Uri
import android.os.Environment
import org.json.JSONObject
import java.io.IOException
import java.net.HttpURLConnection
import java.net.URL

/**
 * Manual updates for public APKs. Owned by one menu, with all calls serialized on
 * its update worker. Never schedules checks or invokes the package installer.
 */
internal class PublicUpdates(
    private val versionName: String,
    private val open: (URL) -> HttpURLConnection = { it.openConnection() as HttpURLConnection },
) {
    private var offeredTag: String? = null

    /** Only the most recent successful check can authorize a download. */
    fun check(): JSONObject {
        offeredTag = null
        val none = JSONObject().put("status", "none")
        val response = fetch() ?: return none
        val release = JSONObject(response)
        require(release.get("draft") == false && release.get("prerelease") == false)
        val tag = release.getString("tag_name")
        val latest = version(tag)
        require(release.get("html_url") == "$RELEASES/tag/$tag")
        val installed = version("v" + versionName.substringBefore('+'))
        // GitHub's run number is the Android versionCode, not the public version.
        // Compare the release tag to the versionName without build metadata.
        val dev = versionName.endsWith("+dev")
        val comparison = latest.zip(installed).firstOrNull { (a, b) -> a != b }?.let { (a, b) -> a.compareTo(b) } ?: 0
        if (comparison < 0 || (comparison == 0 && !dev)) {
            return JSONObject().put("status", "current").put("version", tag)
        }

        val assets = release.getJSONArray("assets")
        var size: Long? = null
        for (i in 0 until assets.length()) {
            val asset = assets.getJSONObject(i)
            if (asset.get("name") != APK) continue
            require(size == null && asset.get("state") == "uploaded")
            require(asset.get("browser_download_url") == apkUrl(tag))
            size = when (val bytes = asset.get("size")) {
                is Long -> bytes
                is Int -> bytes.toLong()
                else -> throw IllegalArgumentException()
            }
            require(size in 1..MAX_APK_BYTES)
        }
        if (size == null) return none
        offeredTag = tag
        return JSONObject().put("status", "available").put("version", tag).put("size", size).put("dev", dev)
    }

    /** The WebView can confirm the displayed version, never provide a URL or file name. */
    fun download(tag: String, enqueue: (String) -> Unit) {
        if (tag != offeredTag) throw NoOffer()
        enqueue(apkUrl(tag))
        offeredTag = null
    }

    class NoOffer : Exception()
    class RateLimited : IOException()

    private fun fetch(): String? {
        val connection = open(URL("https://api.github.com/repos/$REPOSITORY/releases/latest"))
        try {
            connection.instanceFollowRedirects = false
            connection.useCaches = false
            connection.connectTimeout = 10_000
            connection.readTimeout = 10_000
            connection.setRequestProperty("Accept", "application/vnd.github+json")
            connection.setRequestProperty("User-Agent", "Ecran-comun-Android")
            when (connection.responseCode) {
                404 -> return null
                403, 429 -> throw RateLimited()
                200 -> return connection.inputStream.use { it.readLimited(connection.url, 512 * 1024L).decodeToString() }
                else -> throw IOException()
            }
        } finally {
            connection.disconnect()
        }
    }

    companion object {
        private const val REPOSITORY = "Fushi500/ecran-comun-app"
        private const val RELEASES = "https://github.com/$REPOSITORY/releases"
        private const val APK = "ecran-comun-android.apk"
        private const val MAX_APK_BYTES = 512 * 1024 * 1024L
        private val stableTag = Regex("""v(0|[1-9][0-9]{0,8})\.(0|[1-9][0-9]{0,8})\.(0|[1-9][0-9]{0,8})""")

        private fun version(tag: String): List<Int> =
            requireNotNull(stableTag.matchEntire(tag)).groupValues.drop(1).map { it.toInt() }

        private fun apkUrl(tag: String) = "$RELEASES/download/$tag/$APK"
    }
}

/** Android manages progress and completion. Keep previous files intact on retries. */
internal fun PublicUpdates.downloadTo(context: Context, tag: String) = download(tag) { url ->
    val manager = checkNotNull(context.getSystemService(DownloadManager::class.java))
    val request = DownloadManager.Request(Uri.parse(url))
        .setTitle("Ecran comun $tag")
        .setMimeType("application/vnd.android.package-archive")
        .setNotificationVisibility(DownloadManager.Request.VISIBILITY_VISIBLE_NOTIFY_COMPLETED)
        .setDestinationInExternalPublicDir(Environment.DIRECTORY_DOWNLOADS, "ecran-comun-$tag-${System.currentTimeMillis()}.apk")
    check(manager.enqueue(request) > 0)
}
