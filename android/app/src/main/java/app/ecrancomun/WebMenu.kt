package app.ecrancomun

/**
 * The menu page's origin and the JavaScript the bridge sends it. Pure: no Android, unit
 * tested. The page is served from the app's assets at [ORIGIN] (WebViewAssetLoader's
 * domain), never from a file or the network.
 */
object WebMenu {
    const val HOST = "appassets.androidplatform.net"
    const val PATH = "/assets/ui/"
    const val ORIGIN = "https://$HOST$PATH"

    /** The origin the bridge listens to (scheme and host, as WebView's origin rules want). */
    const val ORIGIN_RULE = "https://$HOST"

    /** The menu's pages load only themselves: no frames, no plugins, nothing from elsewhere. */
    const val CSP = "default-src 'self'; frame-src 'none'; object-src 'none'"

    /**
     * Whether [url] is one of the menu's pages or files: https, our host, no user info or
     * port, and a path under [PATH] that stays there (no `..`, no encoded dot, nothing that
     * normalizes elsewhere). The WebView serves and the bridge answers nothing else.
     */
    fun isOurs(url: String?): Boolean {
        if (url == null || url.contains('\\') || url.contains("%2e", ignoreCase = true)) return false
        val uri = runCatching { java.net.URI(url) }.getOrNull() ?: return false
        val path = uri.rawPath ?: return false
        return uri.scheme == "https" &&
            uri.host == HOST &&
            uri.rawUserInfo == null &&
            uri.port == -1 &&
            path.startsWith(PATH) &&
            !path.contains("..") &&
            uri.normalize().rawPath == path
    }

    /**
     * [text] as a JavaScript string literal: quotes, backslashes, control characters, the
     * two line separators JavaScript treats as newlines, and `<` are escaped.
     */
    fun quote(text: String): String {
        val out = StringBuilder(text.length + 2).append('"')
        for (c in text) {
            when (c) {
                '"' -> out.append("\\\"")
                '\\' -> out.append("\\\\")
                '\n' -> out.append("\\n")
                '\r' -> out.append("\\r")
                '\t' -> out.append("\\t")
                '<', '>', '\u2028', '\u2029' -> out.append(unicode(c))
                else -> if (c < ' ') out.append(unicode(c)) else out.append(c)
            }
        }
        return out.append('"').toString()
    }

    private fun unicode(c: Char) = "\\u" + c.code.toString(16).padStart(4, '0')

    /** `backend._resolve(id, json)` for a call's reply (`{"value"}` or `{"error"}`). */
    fun resolve(id: Long, reply: String) = "backend._resolve($id, ${quote(reply)})"

    /** `backend._emit(event, json)` for a pushed event. */
    fun emit(event: String, payload: String) = "backend._emit(${quote(event)}, ${quote(payload)})"
}
