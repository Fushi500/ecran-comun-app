package app.ecrancomun

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class UpdateUrlTest {
    @Test
    fun httpsAddressesAreAcceptedWithATrailingSlash() {
        assertEquals("https://releases.example.net:8446/", UpdateUrl.parse("https://releases.example.net:8446")?.base)
        assertEquals("https://releases.example.net/ec/", UpdateUrl.parse("  https://releases.example.net/ec/ ")?.base)
    }

    @Test
    fun plainHttpOnlyForThisDevice() {
        assertEquals("http://127.0.0.1:8000/", UpdateUrl.parse("http://127.0.0.1:8000")?.base)
        assertEquals("http://localhost:8000/", UpdateUrl.parse("http://localhost:8000/")?.base)
        assertNull(UpdateUrl.parse("http://[::1]:8000/"))
        assertNull(UpdateUrl.parse("http://releases.example.net/"))
        assertNull(UpdateUrl.parse("http://192.0.2.10:8000/"))
    }

    @Test
    fun otherAddressesAreRefused() {
        for (bad in listOf("", "releases.example.net", "ftp://releases.example.net/", "https:///x",
            "https://user@releases.example.net/", "https://releases.example.net/?a=1", "https://releases.example.net/#x", "not a url")) {
            assertNull(bad, UpdateUrl.parse(bad))
        }
    }

    @Test
    fun artifactPathsResolveInsideTheFolder() {
        val url = UpdateUrl.parse("https://releases.example.net/ec")!!
        assertEquals("https://releases.example.net/ec/manifest.json", url.resolve("manifest.json").toString())
        assertEquals("https://releases.example.net/ec/builds/412/ecran-comun.apk", url.resolve("builds/412/ecran-comun.apk").toString())
    }
}
