package app.ecrancomun

import android.content.Context
import android.text.InputType
import android.util.AttributeSet
import android.view.KeyEvent
import android.view.View
import android.view.inputmethod.BaseInputConnection
import android.view.inputmethod.EditorInfo
import android.view.inputmethod.InputConnection

/**
 * An invisible view the soft keyboard types into. The IME is asked for plain characters
 * (visible-password input, no suggestions), and everything goes to [bridge].
 */
class KeyInputView @JvmOverloads constructor(context: Context, attrs: AttributeSet? = null) : View(context, attrs) {
    var bridge: KeyboardBridge? = null

    init {
        isFocusable = true
        isFocusableInTouchMode = true
    }

    override fun onCheckIsTextEditor(): Boolean = true

    override fun onCreateInputConnection(outAttrs: EditorInfo): InputConnection {
        outAttrs.inputType = InputType.TYPE_CLASS_TEXT or
            InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS or
            InputType.TYPE_TEXT_VARIATION_VISIBLE_PASSWORD
        outAttrs.imeOptions = EditorInfo.IME_ACTION_NONE or
            EditorInfo.IME_FLAG_NO_EXTRACT_UI or
            EditorInfo.IME_FLAG_NO_FULLSCREEN
        return object : BaseInputConnection(this, false) {
            // No super: in this (non-editor) mode it would send the text again as key events.
            override fun commitText(text: CharSequence?, newCursorPosition: Int): Boolean {
                if (!text.isNullOrEmpty()) bridge?.commitText(text.toString())
                return true
            }

            override fun deleteSurroundingText(beforeLength: Int, afterLength: Int): Boolean {
                val b = bridge ?: return true
                if (beforeLength > 0) b.backspace(beforeLength)
                repeat(afterLength.coerceIn(0, 64)) { b.tap(KeyMap.VK_DELETE) }
                return true
            }

            override fun sendKeyEvent(event: KeyEvent): Boolean {
                handleKey(event)
                return true
            }

            override fun performEditorAction(actionCode: Int): Boolean {
                bridge?.tap(KeyMap.VK_RETURN)
                return true
            }
        }
    }

    /** A key event from the IME or a hardware keyboard; false when it was not used. */
    fun handleKey(event: KeyEvent): Boolean {
        val b = bridge ?: return false
        return when (event.action) {
            KeyEvent.ACTION_DOWN -> b.keyEvent(event.keyCode, true, event.metaState) || typeChar(b, event)
            KeyEvent.ACTION_UP -> b.keyEvent(event.keyCode, false, event.metaState)
            KeyEvent.ACTION_MULTIPLE -> {
                @Suppress("DEPRECATION")
                val chars = event.characters
                if (chars != null) b.commitText(chars)
                chars != null
            }
            else -> false
        }
    }

    /** An unmapped key that still produces a character goes as text. */
    private fun typeChar(b: KeyboardBridge, event: KeyEvent): Boolean {
        val code = event.unicodeChar
        if (code == 0 || Character.isISOControl(code)) return false
        b.commitText(String(Character.toChars(code)))
        return true
    }
}
