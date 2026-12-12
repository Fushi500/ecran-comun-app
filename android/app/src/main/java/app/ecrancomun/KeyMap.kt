package app.ecrancomun

import android.view.KeyEvent

/**
 * Android key codes to Windows virtual-key codes (the protocol's key space). Only the
 * `KeyEvent` constants are used (compile-time values), so it runs in local unit tests.
 */
object KeyMap {
    const val VK_BACK = 0x08
    const val VK_TAB = 0x09
    const val VK_RETURN = 0x0D
    const val VK_SHIFT = 0x10
    const val VK_CONTROL = 0x11
    const val VK_MENU = 0x12
    const val VK_ESCAPE = 0x1B
    const val VK_SPACE = 0x20
    const val VK_LEFT = 0x25
    const val VK_UP = 0x26
    const val VK_RIGHT = 0x27
    const val VK_DOWN = 0x28
    const val VK_DELETE = 0x2E
    const val VK_LWIN = 0x5B
    const val VK_HOME = 0x24
    const val VK_END = 0x23
    const val VK_INSERT = 0x2D
    const val VK_PRIOR = 0x21
    const val VK_NEXT = 0x22
    const val VK_SNAPSHOT = 0x2C
    const val VK_SCROLL = 0x91
    const val VK_PAUSE = 0x13
    const val VK_APPS = 0x5D
    const val VK_F1 = 0x70
    const val VK_C = 0x43
    const val VK_V = 0x56
    const val VK_S = 0x53
    const val VK_L = 0x4C
    const val VK_Q = 0x51

    /** Protocol modifier bits. */
    const val MOD_SHIFT = 0x01
    const val MOD_CTRL = 0x02
    const val MOD_ALT = 0x04
    const val MOD_META = 0x08

    /** The key that a modifier bit stands for, in press order. */
    val MODIFIER_KEYS = listOf(
        MOD_CTRL to VK_CONTROL,
        MOD_ALT to VK_MENU,
        MOD_SHIFT to VK_SHIFT,
        MOD_META to VK_LWIN,
    )

    fun vk(keyCode: Int): Int? = when (keyCode) {
        in KeyEvent.KEYCODE_A..KeyEvent.KEYCODE_Z -> 0x41 + (keyCode - KeyEvent.KEYCODE_A)
        in KeyEvent.KEYCODE_0..KeyEvent.KEYCODE_9 -> 0x30 + (keyCode - KeyEvent.KEYCODE_0)
        in KeyEvent.KEYCODE_F1..KeyEvent.KEYCODE_F12 -> 0x70 + (keyCode - KeyEvent.KEYCODE_F1)
        in KeyEvent.KEYCODE_NUMPAD_0..KeyEvent.KEYCODE_NUMPAD_9 -> 0x60 + (keyCode - KeyEvent.KEYCODE_NUMPAD_0)
        KeyEvent.KEYCODE_ENTER, KeyEvent.KEYCODE_NUMPAD_ENTER -> VK_RETURN
        KeyEvent.KEYCODE_DEL -> VK_BACK
        KeyEvent.KEYCODE_FORWARD_DEL -> VK_DELETE
        KeyEvent.KEYCODE_TAB -> VK_TAB
        KeyEvent.KEYCODE_ESCAPE -> VK_ESCAPE
        KeyEvent.KEYCODE_SPACE -> VK_SPACE
        KeyEvent.KEYCODE_DPAD_LEFT -> VK_LEFT
        KeyEvent.KEYCODE_DPAD_UP -> VK_UP
        KeyEvent.KEYCODE_DPAD_RIGHT -> VK_RIGHT
        KeyEvent.KEYCODE_DPAD_DOWN -> VK_DOWN
        KeyEvent.KEYCODE_PAGE_UP -> 0x21
        KeyEvent.KEYCODE_PAGE_DOWN -> 0x22
        KeyEvent.KEYCODE_MOVE_END -> 0x23
        KeyEvent.KEYCODE_MOVE_HOME -> 0x24
        KeyEvent.KEYCODE_INSERT -> 0x2D
        KeyEvent.KEYCODE_SHIFT_LEFT, KeyEvent.KEYCODE_SHIFT_RIGHT -> VK_SHIFT
        KeyEvent.KEYCODE_CTRL_LEFT, KeyEvent.KEYCODE_CTRL_RIGHT -> VK_CONTROL
        KeyEvent.KEYCODE_ALT_LEFT, KeyEvent.KEYCODE_ALT_RIGHT -> VK_MENU
        KeyEvent.KEYCODE_META_LEFT -> VK_LWIN
        KeyEvent.KEYCODE_META_RIGHT -> 0x5C
        KeyEvent.KEYCODE_MENU -> 0x5D
        KeyEvent.KEYCODE_CAPS_LOCK -> 0x14
        KeyEvent.KEYCODE_NUM_LOCK -> 0x90
        KeyEvent.KEYCODE_SCROLL_LOCK -> 0x91
        KeyEvent.KEYCODE_SYSRQ -> 0x2C
        KeyEvent.KEYCODE_BREAK -> 0x13
        KeyEvent.KEYCODE_NUMPAD_MULTIPLY -> 0x6A
        KeyEvent.KEYCODE_NUMPAD_ADD -> 0x6B
        KeyEvent.KEYCODE_NUMPAD_SUBTRACT -> 0x6D
        KeyEvent.KEYCODE_NUMPAD_DOT -> 0x6E
        KeyEvent.KEYCODE_NUMPAD_DIVIDE -> 0x6F
        KeyEvent.KEYCODE_SEMICOLON -> 0xBA
        KeyEvent.KEYCODE_EQUALS, KeyEvent.KEYCODE_PLUS -> 0xBB
        KeyEvent.KEYCODE_COMMA -> 0xBC
        KeyEvent.KEYCODE_MINUS -> 0xBD
        KeyEvent.KEYCODE_PERIOD -> 0xBE
        KeyEvent.KEYCODE_SLASH -> 0xBF
        KeyEvent.KEYCODE_GRAVE -> 0xC0
        KeyEvent.KEYCODE_LEFT_BRACKET -> 0xDB
        KeyEvent.KEYCODE_BACKSLASH -> 0xDC
        KeyEvent.KEYCODE_RIGHT_BRACKET -> 0xDD
        KeyEvent.KEYCODE_APOSTROPHE -> 0xDE
        else -> null
    }

    /** The VK of a typed character on a US layout, for modifier combos (Ctrl+C). */
    fun vkForChar(c: Char): Int? = when (c) {
        in 'a'..'z' -> 0x41 + (c - 'a')
        in 'A'..'Z' -> 0x41 + (c - 'A')
        in '0'..'9' -> 0x30 + (c - '0')
        ' ' -> VK_SPACE
        ';' -> 0xBA
        '=' -> 0xBB
        ',' -> 0xBC
        '-' -> 0xBD
        '.' -> 0xBE
        '/' -> 0xBF
        '`' -> 0xC0
        '[' -> 0xDB
        '\\' -> 0xDC
        ']' -> 0xDD
        '\'' -> 0xDE
        else -> null
    }

    fun isModifier(vk: Int): Boolean = vk == VK_SHIFT || vk == VK_CONTROL || vk == VK_MENU || vk == VK_LWIN || vk == 0x5C

    /** Protocol modifier bits from an Android `KeyEvent` meta state. */
    fun modifierBits(metaState: Int): Int {
        var bits = 0
        if (metaState and KeyEvent.META_SHIFT_ON != 0) bits = bits or MOD_SHIFT
        if (metaState and KeyEvent.META_CTRL_ON != 0) bits = bits or MOD_CTRL
        if (metaState and KeyEvent.META_ALT_ON != 0) bits = bits or MOD_ALT
        if (metaState and KeyEvent.META_META_ON != 0) bits = bits or MOD_META
        return bits
    }
}

/** Keyboard output of [KeyboardBridge]. */
interface KeySink {
    fun key(vk: Int, down: Boolean, modifiers: Int)
    fun text(text: String)
}

/**
 * Soft keyboard, key-row and hardware keys to protocol key events. Modifiers from the key
 * row (Ctrl, Alt, Shift, Win/Cmd) are sticky as in RustDesk: they stay on until tapped off
 * and apply to every key meanwhile, as modifier down, key down/up, modifier up. The host
 * rebuilds modifier state from key events, so the modifiers are sent as real keys.
 */
class KeyboardBridge(private val sink: KeySink, private val onStickyChanged: (Int) -> Unit = {}) {
    var sticky = 0
        private set
    private var tappedVk = -1
    /** Keys sent down by [keyEvent] and not yet up, with the modifiers they went with. */
    private val held = linkedMapOf<Int, Int>()

    fun toggleSticky(bit: Int) {
        sticky = sticky xor bit
        onStickyChanged(sticky)
    }

    fun clearSticky() {
        if (sticky != 0) {
            sticky = 0
            onStickyChanged(0)
        }
    }

    /** Text committed by the soft keyboard. */
    fun commitText(text: String) {
        if (text.isEmpty()) return
        if (text == "\n") {
            tap(KeyMap.VK_RETURN)
            return
        }
        if (sticky != 0 && text.length == 1) {
            val c = text[0]
            val vk = KeyMap.vkForChar(c)
            if (vk != null) {
                tap(vk, if (c.isUpperCase()) KeyMap.MOD_SHIFT else 0)
                return
            }
        }
        sink.text(text)
    }

    /** Press and release [vk] with the sticky modifiers plus [extra]; the sticky ones stay. */
    fun tap(vk: Int, extra: Int = 0) {
        val mods = sticky or extra
        var held = 0
        for ((bit, modVk) in KeyMap.MODIFIER_KEYS) {
            if (mods and bit != 0) {
                held = held or bit
                sink.key(modVk, true, held)
            }
        }
        sink.key(vk, true, mods)
        sink.key(vk, false, mods)
        for ((bit, modVk) in KeyMap.MODIFIER_KEYS.reversed()) {
            if (mods and bit != 0) {
                held = held and bit.inv()
                sink.key(modVk, false, held)
            }
        }
    }

    fun backspace(count: Int) {
        repeat(count.coerceIn(1, 64)) { tap(KeyMap.VK_BACK) }
    }

    /**
     * A key event from a hardware keyboard or the IME. Returns false for keys with no
     * mapping, so the caller can let the system have them.
     */
    fun keyEvent(keyCode: Int, down: Boolean, metaState: Int): Boolean {
        val vk = KeyMap.vk(keyCode) ?: return false
        if (vk == tappedVk) {
            // Its down already went out as a full sticky combo: swallow the auto-repeat
            // downs and the final up, or the host would see the key held.
            if (!down) tappedVk = -1
            return true
        }
        if (down && sticky != 0 && !KeyMap.isModifier(vk)) {
            tap(vk, KeyMap.modifierBits(metaState))
            tappedVk = vk
            return true
        }
        val mods = KeyMap.modifierBits(metaState)
        if (down) held[vk] = mods else held.remove(vk)
        sink.key(vk, down, mods)
        return true
    }

    /** Release physical keys and clear sticky modifiers before leaving a picture. */
    fun releaseAll() {
        val keys = held.toList()
        held.clear()
        tappedVk = -1
        for ((vk, mods) in keys.reversed()) sink.key(vk, false, mods)
        clearSticky()
    }
}
