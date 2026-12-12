package app.ecrancomun

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class WebMenuTest {
    @Test
    fun onlyTheMenuPagesAreOurs() {
        assertTrue(WebMenu.isOurs("https://appassets.androidplatform.net/assets/ui/index.html"))
        assertTrue(WebMenu.isOurs("https://appassets.androidplatform.net/assets/ui/quick.html#x"))
        for (url in listOf(
            null,
            "",
            "about:blank",
            "file:///android_asset/ui/index.html",
            "http://appassets.androidplatform.net/assets/ui/index.html",
            "https://appassets.androidplatform.net/assets/other/index.html",
            "https://appassets.androidplatform.net/assets/ui/../../x.html",
            "https://appassets.androidplatform.net.example.com/assets/ui/index.html",
            "https://appassets.androidplatform.net@example.com/assets/ui/index.html",
            "https://user@appassets.androidplatform.net/assets/ui/index.html",
            "https://appassets.androidplatform.net:443/assets/ui/index.html",
            "https://appassets.androidplatform.net/assets/ui/%2e%2e/%2E%2E/x.html",
            "https://appassets.androidplatform.net/assets/ui/%2E%2e/index.html",
            "https://appassets.androidplatform.net/assets/ui/./../ui/index.html",
            "https://appassets.androidplatform.net/assets/ui\\..\\x.html",
            "https://APPASSETS.androidplatform.net/assets/ui/index.html",
            "https://appassets.androidplatform.net/assets/uiother/index.html",
            "https://appassets.androidplatform.net/assets/ui",
            "javascript:alert(1)",
            "not a url at all",
        )) {
            assertFalse(url.toString(), WebMenu.isOurs(url))
        }
    }

    @Test
    fun repliesAreSafeJavaScriptStrings() {
        assertEquals("\"plain\"", WebMenu.quote("plain"))
        assertEquals("\"a\\\"b\\\\c\\nd\"", WebMenu.quote("a\"b\\c\nd"))
        assertEquals("\"\\u003c/script\\u003e\\u2028\\u0001\"", WebMenu.quote("</script>\u2028\u0001"))
        assertEquals("\"ț\"", WebMenu.quote("ț"))
        assertEquals("backend._resolve(7, \"{\\\"value\\\":null}\")", WebMenu.resolve(7, "{\"value\":null}"))
        assertEquals("backend._emit(\"state\", \"{}\")", WebMenu.emit("state", "{}"))
    }
}
