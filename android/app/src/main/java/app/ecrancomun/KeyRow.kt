package app.ecrancomun

/**
 * The key row shown with the soft keyboard (design `M-Viewer-Keys`): sticky Ctrl, Alt,
 * Shift and Win (Cmd on a Mac host); Fn opens F1-F12; a scrolling row of more keys
 * (navigation, arrows, Ctrl+C/V/S, Cmd on a Mac); a pin keeps the row without the
 * keyboard. Plain values, unit tested.
 */
object KeyRow {
    /** One key: [vk] pressed with [mods] on top of the sticky modifiers. */
    data class Key(val label: String, val vk: Int, val mods: Int = 0)

    /** The row is shown with the keyboard, when pinned, or while a modifier is on. */
    fun visible(keyboard: Boolean, pinned: Boolean, sticky: Int): Boolean =
        keyboard || pinned || sticky != 0

    /** The sticky modifiers as (label, bit). */
    fun modifiers(mac: Boolean): List<Pair<String, Int>> = listOf(
        "Ctrl" to KeyMap.MOD_CTRL,
        "Alt" to KeyMap.MOD_ALT,
        "Shift" to KeyMap.MOD_SHIFT,
        (if (mac) "Cmd" else "Win") to KeyMap.MOD_META,
    )

    fun functionKeys(): List<Key> = (1..12).map { Key("F$it", KeyMap.VK_F1 + it - 1) }

    /**
     * The scrolling row of more keys, in the design's order. PrtScr, ScrLk, Pause and Menu
     * only for Windows and Linux hosts; the shortcuts use Cmd on a Mac host.
     */
    fun moreKeys(mac: Boolean): List<Key> {
        val keys = mutableListOf(
            Key("Esc", KeyMap.VK_ESCAPE),
            Key("Tab", KeyMap.VK_TAB),
            Key("←", KeyMap.VK_LEFT),
            Key("↑", KeyMap.VK_UP),
            Key("↓", KeyMap.VK_DOWN),
            Key("→", KeyMap.VK_RIGHT),
            Key("Enter", KeyMap.VK_RETURN),
            Key("Del", KeyMap.VK_DELETE),
            Key("Home", KeyMap.VK_HOME),
            Key("End", KeyMap.VK_END),
            Key("PgUp", KeyMap.VK_PRIOR),
            Key("PgDn", KeyMap.VK_NEXT),
            Key("Ins", KeyMap.VK_INSERT),
        )
        if (!mac) {
            keys += Key("PrtScr", KeyMap.VK_SNAPSHOT)
            keys += Key("ScrLk", KeyMap.VK_SCROLL)
            keys += Key("Pause", KeyMap.VK_PAUSE)
            keys += Key("Menu", KeyMap.VK_APPS)
        }
        val command = if (mac) KeyMap.MOD_META else KeyMap.MOD_CTRL
        val prefix = if (mac) "Cmd" else "Ctrl"
        keys += Key("$prefix+C", KeyMap.VK_C, command)
        keys += Key("$prefix+V", KeyMap.VK_V, command)
        keys += Key("$prefix+S", KeyMap.VK_S, command)
        return keys
    }

    /** Ctrl+Alt+Del as plain keys. */
    val CTRL_ALT_DEL = Key("Ctrl+Alt+Del", KeyMap.VK_DELETE, KeyMap.MOD_CTRL or KeyMap.MOD_ALT)

    /** Lock the session: Win+L on Windows, Ctrl+Cmd+Q on macOS. */
    fun lockKeys(mac: Boolean): Key =
        if (mac) Key("Ctrl+Cmd+Q", KeyMap.VK_Q, KeyMap.MOD_CTRL or KeyMap.MOD_META) else Key("Win+L", KeyMap.VK_L, KeyMap.MOD_META)

    /** A guess when the host never said: its name mentions a Mac. */
    fun looksLikeMac(hostName: String): Boolean {
        val n = hostName.lowercase()
        return n.contains("mac") || n.contains("imac")
    }
}
