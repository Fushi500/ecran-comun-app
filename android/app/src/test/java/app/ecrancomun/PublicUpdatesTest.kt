package app.ecrancomun

import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Test
import java.io.IOException
import java.net.HttpURLConnection
import java.net.URL

class PublicUpdatesTest {
    private val repo = "Fushi500/ecran-comun-app"
    private val releases = "https://github.com/$repo/releases"
    private val apk = "ecran-comun-android.apk"
    private val tag = "v0.10.0"
    private val downloadUrl = "$releases/download/$tag/$apk"
    private val installed = "0.9.9+b927.7654321"

    /** The same HTTP, JSON, decision and URL handling as the menu, with no network. */
    private class Response(url: URL, val status: Int, val json: String) : HttpURLConnection(url) {
        var closed = false
        override fun connect() {}
        override fun getResponseCode() = status
        override fun getInputStream() = json.byteInputStream()
        override fun usingProxy() = false
        override fun disconnect() { closed = true }
    }

    private fun release(version: String = tag, edit: JSONObject.() -> Unit = {}): JSONObject {
        val asset = JSONObject().put("name", apk).put("state", "uploaded")
            .put("browser_download_url", "$releases/download/$version/$apk").put("size", 23456789).apply(edit)
        val assets = JSONArray().put(JSONObject().put("name", "SHA256SUMS")).put(asset)
        return JSONObject().put("tag_name", version).put("draft", false).put("prerelease", false)
            .put("html_url", "$releases/tag/$version").put("assets", assets)
    }

    private fun fixture(json: JSONObject, local: String = installed) =
        PublicUpdates(local) { Response(it, 200, json.toString()) }

    @Test
    fun onlyASeparateConfirmationOfTheOfferedTagCanQueueOneDownload() {
        lateinit var request: Response
        val updates = PublicUpdates(installed) { Response(it, 200, release().toString()).also { r -> request = r } }
        val queue = mutableListOf<String>()
        assertThrows(PublicUpdates.NoOffer::class.java) { updates.download(tag, queue::add) }
        val result = updates.check()
        assertTrue(request.closed)
        assertFalse(request.instanceFollowRedirects)
        assertTrue(request.readTimeout > 0 && request.connectTimeout > 0)
        assertEquals("https://api.github.com/repos/$repo/releases/latest", request.url.toString())
        assertEquals("available", result.getString("status"))
        assertEquals(tag, result.getString("version"))
        assertEquals(23456789L, result.getLong("size"))
        assertFalse(result.getBoolean("dev"))
        assertThrows(PublicUpdates.NoOffer::class.java) { updates.download("v1.0.0", queue::add) }
        assertThrows(PublicUpdates.NoOffer::class.java) { updates.download(downloadUrl, queue::add) }
        assertTrue(queue.isEmpty())
        updates.download(tag, queue::add)
        assertThrows(PublicUpdates.NoOffer::class.java) { updates.download(tag, queue::add) }
        assertEquals(listOf(downloadUrl), queue)
    }

    @Test
    fun stableVersionsCompareNumericallyWithoutBuildNumbers() {
        for ((newest, expected) in mapOf("v0.9.10" to "available", "v1.0.0" to "available",
            "v0.9.9" to "current", "v0.8.12" to "current")) {
            val updates = fixture(release(newest))
            val result = updates.check()
            assertEquals(expected, result.getString("status"))
            assertEquals(newest, result.getString("version"))
            if (expected == "current") {
                assertThrows(PublicUpdates.NoOffer::class.java) { updates.download(newest) {} }
            }
        }
        val dev = fixture(release("v0.1.0"), "0.1.0+dev").check()
        assertTrue(dev.getBoolean("dev"))
        assertEquals("available", dev.getString("status"))
        assertEquals("current", fixture(release("v0.1.0"), "0.2.0+dev").check().getString("status"))
    }

    @Test
    fun noReleaseAndNoAndroidAssetAreNotNetworkErrors() {
        val missing = PublicUpdates(installed) { Response(it, 404, "Not Found") }
        val desktop = fixture(release { put("name", "desktop.zip") })
        for (updates in listOf(missing, desktop)) {
            assertEquals("none", updates.check().getString("status"))
            assertThrows(PublicUpdates.NoOffer::class.java) { updates.download(tag) {} }
        }
    }

    @Test
    fun untrustedReleaseAndAssetDetailsNeverReachTheDownloader() {
        val duplicate = release()
        val assets = duplicate.getJSONArray("assets")
        assets.put(assets.getJSONObject(1))
        val bad = listOf(
            release().put("draft", true), release().put("prerelease", true),
            release().put("html_url", "https://github.com/example/other/releases/tag/$tag"),
            release("v0.10.0-rc.1"), release("v0.010.0"), release("v0.10.0/../file"),
            release { put("state", "starter") }, release { put("size", 0) },
            release { put("size", 600000000) }, release { put("size", "123") }, duplicate,
        ) + listOf(
            "$downloadUrl?x=1", "$downloadUrl#fragment", "$downloadUrl.exe",
            downloadUrl.replace("https:", "http:"), downloadUrl.replace("github.com", "github.com@invalid.example"),
            downloadUrl.replace(repo, "example/other"), downloadUrl.replace(tag, "v0.11.0"),
        ).map { url -> release { put("browser_download_url", url) } }
        for (payload in bad) {
            val updates = fixture(payload)
            assertThrows(payload.toString(), Exception::class.java) { updates.check() }
            assertThrows(PublicUpdates.NoOffer::class.java) { updates.download(tag) {} }
        }
    }

    @Test
    fun rateLimitsAndNetworkFailuresAreDistinctAndInvalidateOldOffers() {
        for (code in listOf(301, 302, 401, 403, 429, 500)) {
            var status = 200
            val updates = PublicUpdates(installed) { Response(it, status, release().toString()) }
            updates.check()
            status = code
            val error = assertThrows(IOException::class.java) { updates.check() }
            assertEquals(code == 403 || code == 429, error is PublicUpdates.RateLimited)
            assertThrows(PublicUpdates.NoOffer::class.java) { updates.download(tag) {} }
        }
        val offline = PublicUpdates(installed) { throw IOException() }
        assertThrows(IOException::class.java) { offline.check() }
    }

    @Test
    fun oversizedAndMalformedMetadataCannotOfferFiles() {
        for (body in listOf("invalid json", " ".repeat(512 * 1024) + release())) {
            val updates = PublicUpdates(installed) { Response(it, 200, body) }
            assertThrows(Exception::class.java) { updates.check() }
            assertThrows(PublicUpdates.NoOffer::class.java) { updates.download(tag) {} }
        }
    }

    @Test
    fun aFailedQueueRequestCanBeRetried() {
        val updates = fixture(release())
        updates.check()
        assertThrows(IOException::class.java) { updates.download(tag) { throw IOException() } }
        val queue = mutableListOf<String>()
        updates.download(tag, queue::add)
        assertEquals(listOf(downloadUrl), queue)
    }
}
