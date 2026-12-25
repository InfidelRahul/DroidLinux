package dev.ubuntu.desktop

import android.view.InputDevice
import android.view.KeyEvent
import android.view.MotionEvent

/**
 * Translates Android pointer-capture mouse events, touchscreen events, trackpad gestures
 * (during external HDMI `Presentation` mode), and hardware keyboard `KeyEvent`s into
 * Linux evdev/Wayland input calls on `NativeBridge`.
 */
class InputHandler {
    private var cursorX = 640.0
    private var cursorY = 360.0
    private var maxW = 1920.0
    private var maxH = 1080.0
    private var lastTouchX = 0f
    private var lastTouchY = 0f
    private var downTimeMs = 0L
    private var movedDist = 0f
    private var leftButtonDown = false
    private var scrolling = false
    private var lastScrollX = 0f
    private var lastScrollY = 0f

    fun setOutputBounds(width: Int, height: Int) {
        maxW = width.coerceAtLeast(1).toDouble()
        maxH = height.coerceAtLeast(1).toDouble()
        cursorX = cursorX.coerceIn(0.0, maxW - 1.0)
        cursorY = cursorY.coerceAtLeast(0.0).coerceAtMost(maxH - 1.0)
    }

    /** Handles captured relative mouse events (`requestPointerCapture`). */
    fun onCapturedPointerEvent(event: MotionEvent): Boolean {
        when (event.actionMasked) {
            MotionEvent.ACTION_MOVE, MotionEvent.ACTION_HOVER_MOVE -> {
                cursorX = (cursorX + event.x.toDouble()).coerceIn(0.0, maxW - 1.0)
                cursorY = (cursorY + event.y.toDouble()).coerceIn(0.0, maxH - 1.0)
                NativeBridge.nativePointerMotion(cursorX, cursorY)
            }
            MotionEvent.ACTION_BUTTON_PRESS -> {
                NativeBridge.nativePointerButton(mapMouseButton(event.actionButton), true)
            }
            MotionEvent.ACTION_BUTTON_RELEASE -> {
                NativeBridge.nativePointerButton(mapMouseButton(event.actionButton), false)
            }
            MotionEvent.ACTION_SCROLL -> {
                val v = event.getAxisValue(MotionEvent.AXIS_VSCROLL).toDouble() * -15.0
                val h = event.getAxisValue(MotionEvent.AXIS_HSCROLL).toDouble() * 15.0
                NativeBridge.nativePointerAxis(v, h)
            }
            else -> return false
        }
        return true
    }

    /** Handles direct touch on the phone SurfaceView or relative trackpad mode when HDMI is attached. */
    fun onTouchEvent(event: MotionEvent, trackpadMode: Boolean): Boolean {
        if (event.source and InputDevice.SOURCE_MOUSE == InputDevice.SOURCE_MOUSE && !trackpadMode) {
            return onMouseEvent(event)
        }
        if (trackpadMode) {
            return onTrackpadEvent(event)
        }
        // Single finger drives pointer + left button; two-finger drag scrolls via wl_pointer.axis.
        when (event.actionMasked) {
            MotionEvent.ACTION_DOWN -> {
                scrolling = false
                val x = event.x.toDouble().coerceIn(0.0, maxW - 1.0)
                val y = event.y.toDouble().coerceIn(0.0, maxH - 1.0)
                cursorX = x
                cursorY = y
                leftButtonDown = true
                NativeBridge.nativePointerMotion(x, y)
                NativeBridge.nativePointerButton(BTN_LEFT, true)
            }
            MotionEvent.ACTION_POINTER_DOWN -> {
                if (event.pointerCount >= 2) {
                    if (leftButtonDown) {
                        NativeBridge.nativePointerButton(BTN_LEFT, false)
                        leftButtonDown = false
                    }
                    scrolling = true
                    lastScrollX = (event.getX(0) + event.getX(1)) * 0.5f
                    lastScrollY = (event.getY(0) + event.getY(1)) * 0.5f
                    cursorX = lastScrollX.toDouble().coerceIn(0.0, maxW - 1.0)
                    cursorY = lastScrollY.toDouble().coerceIn(0.0, maxH - 1.0)
                    NativeBridge.nativePointerMotion(cursorX, cursorY)
                }
            }
            MotionEvent.ACTION_MOVE -> {
                if (scrolling && event.pointerCount >= 2) {
                    val midX = (event.getX(0) + event.getX(1)) * 0.5f
                    val midY = (event.getY(0) + event.getY(1)) * 0.5f
                    val dx = (midX - lastScrollX).toDouble()
                    val dy = (midY - lastScrollY).toDouble()
                    lastScrollX = midX
                    lastScrollY = midY
                    // Natural scrolling: drag up (dy < 0) sends positive vertical axis (scroll down).
                    if (dx != 0.0 || dy != 0.0) {
                        NativeBridge.nativePointerAxis(-dy * 1.4, -dx * 1.4)
                    }
                } else if (!scrolling && leftButtonDown) {
                    val x = event.x.toDouble().coerceIn(0.0, maxW - 1.0)
                    val y = event.y.toDouble().coerceIn(0.0, maxH - 1.0)
                    cursorX = x
                    cursorY = y
                    NativeBridge.nativePointerMotion(x, y)
                }
            }
            MotionEvent.ACTION_POINTER_UP -> {
                if (event.pointerCount <= 2) {
                    scrolling = false
                }
            }
            MotionEvent.ACTION_UP, MotionEvent.ACTION_CANCEL -> {
                if (leftButtonDown) {
                    val x = event.x.toDouble().coerceIn(0.0, maxW - 1.0)
                    val y = event.y.toDouble().coerceIn(0.0, maxH - 1.0)
                    cursorX = x
                    cursorY = y
                    NativeBridge.nativePointerMotion(x, y)
                    NativeBridge.nativePointerButton(BTN_LEFT, false)
                    leftButtonDown = false
                }
                scrolling = false
            }
            else -> return false
        }
        return true
    }

    private fun onMouseEvent(event: MotionEvent): Boolean {
        cursorX = event.x.toDouble().coerceIn(0.0, maxW - 1.0)
        cursorY = event.y.toDouble().coerceIn(0.0, maxH - 1.0)
        NativeBridge.nativePointerMotion(cursorX, cursorY)
        when (event.actionMasked) {
            MotionEvent.ACTION_DOWN -> NativeBridge.nativePointerButton(BTN_LEFT, true)
            MotionEvent.ACTION_UP -> NativeBridge.nativePointerButton(BTN_LEFT, false)
            MotionEvent.ACTION_HOVER_MOVE -> {}
            MotionEvent.ACTION_SCROLL -> {
                val v = event.getAxisValue(MotionEvent.AXIS_VSCROLL).toDouble() * -15.0
                val h = event.getAxisValue(MotionEvent.AXIS_HSCROLL).toDouble() * 15.0
                NativeBridge.nativePointerAxis(v, h)
            }
        }
        return true
    }

    /** Multi-touch phone trackpad driving the external HDMI GNOME cursor. */
    private fun onTrackpadEvent(event: MotionEvent): Boolean {
        when (event.actionMasked) {
            MotionEvent.ACTION_DOWN -> {
                lastTouchX = event.x
                lastTouchY = event.y
                downTimeMs = event.eventTime
                movedDist = 0f
            }
            MotionEvent.ACTION_MOVE -> {
                val dx = (event.x - lastTouchX) * 1.6f
                val dy = (event.y - lastTouchY) * 1.6f
                lastTouchX = event.x
                lastTouchY = event.y
                movedDist += kotlin.math.abs(dx) + kotlin.math.abs(dy)
                if (event.pointerCount >= 2) {
                    NativeBridge.nativePointerAxis(-dy.toDouble(), dx.toDouble())
                } else {
                    cursorX = (cursorX + dx.toDouble()).coerceIn(0.0, maxW - 1.0)
                    cursorY = (cursorY + dy.toDouble()).coerceIn(0.0, maxH - 1.0)
                    NativeBridge.nativePointerMotion(cursorX, cursorY)
                }
            }
            MotionEvent.ACTION_UP -> {
                if (movedDist < 12f && (event.eventTime - downTimeMs) < 220L) {
                    NativeBridge.nativePointerButton(BTN_LEFT, true)
                    NativeBridge.nativePointerButton(BTN_LEFT, false)
                }
            }
            MotionEvent.ACTION_POINTER_UP -> {
                if (event.pointerCount == 2 && movedDist < 12f) {
                    NativeBridge.nativePointerButton(BTN_RIGHT, true)
                    NativeBridge.nativePointerButton(BTN_RIGHT, false)
                }
            }
        }
        return true
    }

    fun onKeyEvent(event: KeyEvent): Boolean {
        val pressed = event.action == KeyEvent.ACTION_DOWN
        if (event.action != KeyEvent.ACTION_DOWN && event.action != KeyEvent.ACTION_UP) {
            return false
        }
        val evdev = androidKeyToEvdev(event.keyCode)
        if (evdev != 0) {
            NativeBridge.nativeKey(evdev, pressed)
            return true
        }
        if (pressed && event.unicodeChar != 0) {
            NativeBridge.nativeCommitText(event.unicodeChar.toChar().toString())
            return true
        }
        return false
    }

    private fun mapMouseButton(btn: Int): Int = when (btn) {
        MotionEvent.BUTTON_PRIMARY -> BTN_LEFT
        MotionEvent.BUTTON_SECONDARY -> BTN_RIGHT
        MotionEvent.BUTTON_TERTIARY -> BTN_MIDDLE
        else -> BTN_LEFT
    }

    /** Core Linux input-event-codes.h keycode mapping table. */
    private fun androidKeyToEvdev(keyCode: Int): Int = when (keyCode) {
        KeyEvent.KEYCODE_ESCAPE -> 1
        KeyEvent.KEYCODE_1 -> 2
        KeyEvent.KEYCODE_2 -> 3
        KeyEvent.KEYCODE_3 -> 4
        KeyEvent.KEYCODE_4 -> 5
        KeyEvent.KEYCODE_5 -> 6
        KeyEvent.KEYCODE_6 -> 7
        KeyEvent.KEYCODE_7 -> 8
        KeyEvent.KEYCODE_8 -> 9
        KeyEvent.KEYCODE_9 -> 10
        KeyEvent.KEYCODE_0 -> 11
        KeyEvent.KEYCODE_MINUS -> 12
        KeyEvent.KEYCODE_EQUALS -> 13
        KeyEvent.KEYCODE_DEL -> 14
        KeyEvent.KEYCODE_TAB -> 15
        KeyEvent.KEYCODE_Q -> 16
        KeyEvent.KEYCODE_W -> 17
        KeyEvent.KEYCODE_E -> 18
        KeyEvent.KEYCODE_R -> 19
        KeyEvent.KEYCODE_T -> 20
        KeyEvent.KEYCODE_Y -> 21
        KeyEvent.KEYCODE_U -> 22
        KeyEvent.KEYCODE_I -> 23
        KeyEvent.KEYCODE_O -> 24
        KeyEvent.KEYCODE_P -> 25
        KeyEvent.KEYCODE_LEFT_BRACKET -> 26
        KeyEvent.KEYCODE_RIGHT_BRACKET -> 27
        KeyEvent.KEYCODE_ENTER -> 28
        KeyEvent.KEYCODE_CTRL_LEFT -> 29
        KeyEvent.KEYCODE_A -> 30
        KeyEvent.KEYCODE_S -> 31
        KeyEvent.KEYCODE_D -> 32
        KeyEvent.KEYCODE_F -> 33
        KeyEvent.KEYCODE_G -> 34
        KeyEvent.KEYCODE_H -> 35
        KeyEvent.KEYCODE_J -> 36
        KeyEvent.KEYCODE_K -> 37
        KeyEvent.KEYCODE_L -> 38
        KeyEvent.KEYCODE_SEMICOLON -> 39
        KeyEvent.KEYCODE_APOSTROPHE -> 40
        KeyEvent.KEYCODE_GRAVE -> 41
        KeyEvent.KEYCODE_SHIFT_LEFT -> 42
        KeyEvent.KEYCODE_BACKSLASH -> 43
        KeyEvent.KEYCODE_Z -> 44
        KeyEvent.KEYCODE_X -> 45
        KeyEvent.KEYCODE_C -> 46
        KeyEvent.KEYCODE_V -> 47
        KeyEvent.KEYCODE_B -> 48
        KeyEvent.KEYCODE_N -> 49
        KeyEvent.KEYCODE_M -> 50
        KeyEvent.KEYCODE_COMMA -> 51
        KeyEvent.KEYCODE_PERIOD -> 52
        KeyEvent.KEYCODE_SLASH -> 53
        KeyEvent.KEYCODE_SHIFT_RIGHT -> 54
        KeyEvent.KEYCODE_ALT_LEFT -> 56
        KeyEvent.KEYCODE_SPACE -> 57
        KeyEvent.KEYCODE_CAPS_LOCK -> 58
        KeyEvent.KEYCODE_F1 -> 59
        KeyEvent.KEYCODE_F2 -> 60
        KeyEvent.KEYCODE_F3 -> 61
        KeyEvent.KEYCODE_F4 -> 62
        KeyEvent.KEYCODE_F5 -> 63
        KeyEvent.KEYCODE_F6 -> 64
        KeyEvent.KEYCODE_F7 -> 65
        KeyEvent.KEYCODE_F8 -> 66
        KeyEvent.KEYCODE_F9 -> 67
        KeyEvent.KEYCODE_F10 -> 68
        KeyEvent.KEYCODE_F11 -> 87
        KeyEvent.KEYCODE_F12 -> 88
        KeyEvent.KEYCODE_CTRL_RIGHT -> 97
        KeyEvent.KEYCODE_ALT_RIGHT -> 100
        KeyEvent.KEYCODE_MOVE_HOME -> 102
        KeyEvent.KEYCODE_DPAD_UP -> 103
        KeyEvent.KEYCODE_PAGE_UP -> 104
        KeyEvent.KEYCODE_DPAD_LEFT -> 105
        KeyEvent.KEYCODE_DPAD_RIGHT -> 106
        KeyEvent.KEYCODE_MOVE_END -> 107
        KeyEvent.KEYCODE_DPAD_DOWN -> 108
        KeyEvent.KEYCODE_PAGE_DOWN -> 109
        KeyEvent.KEYCODE_INSERT -> 110
        KeyEvent.KEYCODE_FORWARD_DEL -> 111
        KeyEvent.KEYCODE_META_LEFT -> 125
        else -> 0
    }

    companion object {
        const val BTN_LEFT = 0x110
        const val BTN_RIGHT = 0x111
        const val BTN_MIDDLE = 0x112
    }
}
