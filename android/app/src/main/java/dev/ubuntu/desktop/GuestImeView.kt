package dev.ubuntu.desktop

import android.content.Context
import android.text.InputType
import android.util.AttributeSet
import android.view.KeyEvent
import android.view.View
import android.view.inputmethod.BaseInputConnection
import android.view.inputmethod.EditorInfo
import android.view.inputmethod.InputConnection

/**
 * Minimal invisible text-editor view bridging Android's soft keyboard (IME)
 * directly to DroidLinux's Wayland seat without drawing an overlay text box.
 */
class GuestImeView @JvmOverloads constructor(
    context: Context,
    attrs: AttributeSet? = null,
    defStyleAttr: Int = 0,
) : View(context, attrs, defStyleAttr) {
    var inputHandler: InputHandler? = null
    var accessoryBar: KeyboardAccessoryBar? = null

    override fun onCheckIsTextEditor(): Boolean = true

    override fun onCreateInputConnection(outAttrs: EditorInfo): InputConnection {
        outAttrs.inputType = InputType.TYPE_CLASS_TEXT or
            InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS or
            InputType.TYPE_TEXT_VARIATION_VISIBLE_PASSWORD
        outAttrs.imeOptions = EditorInfo.IME_FLAG_NO_EXTRACT_UI or EditorInfo.IME_ACTION_SEND
        return object : BaseInputConnection(this, false) {
            override fun commitText(text: CharSequence?, newCursorPosition: Int): Boolean {
                if (!text.isNullOrEmpty()) {
                    val bar = accessoryBar
                    if (bar != null && bar.hasActiveModifier()) {
                        bar.commitTextWithModifiers(text)
                    } else {
                        NativeBridge.nativeCommitText(text.toString())
                    }
                }
                return true
            }

            override fun deleteSurroundingText(beforeLength: Int, afterLength: Int): Boolean {
                repeat(beforeLength.coerceIn(0, 64)) {
                    NativeBridge.nativeKey(EVDEV_BACKSPACE, true)
                    NativeBridge.nativeKey(EVDEV_BACKSPACE, false)
                }
                if (beforeLength > 0) accessoryBar?.consumeLatched()
                return true
            }

            override fun performEditorAction(actionCode: Int): Boolean {
                NativeBridge.nativeKey(EVDEV_ENTER, true)
                NativeBridge.nativeKey(EVDEV_ENTER, false)
                accessoryBar?.consumeLatched()
                return true
            }

            override fun sendKeyEvent(event: KeyEvent): Boolean {
                return inputHandler?.onKeyEvent(event) ?: super.sendKeyEvent(event)
            }
        }
    }

    companion object {
        private const val EVDEV_BACKSPACE = 14
        private const val EVDEV_ENTER = 28
    }
}
