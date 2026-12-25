package dev.ubuntu.desktop

import android.view.InputDevice
import android.view.KeyEvent
import android.view.MotionEvent
import kotlin.math.abs
import kotlin.math.hypot
import kotlin.math.roundToInt

/**
 * Translates Android pointer-capture mouse events, multi-touch touchscreen events,
 * trackpad gestures (during external HDMI `Presentation` or Mouse chip mode), and
 * hardware keyboard `KeyEvent`s into Wayland input calls on `NativeBridge`.
 */
class InputHandler {
    private var cursorX = 640.0
    private var cursorY = 360.0
    private var maxW = 1920.0
    private var maxH = 1080.0
    private var viewW = 1920.0
    private var viewH = 1080.0

    // Trackpad state
    private var lastTouchX = 0f
    private var lastTouchY = 0f
    private var downTimeMs = 0L
    private var lastTapUpMs = 0L
    private var movedDist = 0f
    private var dragging = false
    private var twoFingerDown = false
    private var twoFingerMoved = false
    private var lastScrollX = 0f
    private var lastScrollY = 0f
    private var scrollingActive = false

    // Direct multi-touch state
    private val activeTouches = mutableSetOf<Int>()

    fun setOutputBounds(width: Int, height: Int) {
        maxW = width.coerceAtLeast(1).toDouble()
        maxH = height.coerceAtLeast(1).toDouble()
        cursorX = cursorX.coerceIn(0.0, maxW - 1.0)
        cursorY = cursorY.coerceIn(0.0, maxH - 1.0)
    }

    fun setViewBounds(width: Int, height: Int) {
        viewW = width.coerceAtLeast(1).toDouble()
        viewH = height.coerceAtLeast(1).toDouble()
    }

    /** Cleanly release any active touches, drags, or scroll gestures when switching input modes. */
    fun resetActiveState() {
        if (activeTouches.isNotEmpty()) {
            NativeBridge.nativeTouch(0, TOUCH_CANCEL, 0.0, 0.0)
            activeTouches.clear()
        }
        if (dragging) {
            NativeBridge.nativePointerButton(BTN_LEFT, false)
            dragging = false
        }
        if (scrollingActive) {
            NativeBridge.nativePointerAxisStop(true, true)
            scrollingActive = false
        }
        twoFingerDown = false
        twoFingerMoved = false
    }

    private fun mapX(rawX: Float): Double = (rawX.toDouble() / viewW * maxW).coerceIn(0.0, maxW - 1.0)
    private fun mapY(rawY: Float): Double = (rawY.toDouble() / viewH * maxH).coerceIn(0.0, maxH - 1.0)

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
            MotionEvent.ACTION_SCROLL -> emitWheelScroll(event)
            else -> return false
        }
        return true
    }

    /**
     * Handles phone touchscreen input:
     *  - `trackpadMode = false` (default on phone): native multi-touch (`wl_touch`) so
     *    single-finger swipe scrolling, pinch-to-zoom, long-press right-click, and OSK
     *    auto-popup work natively across GNOME/GTK4/Qt/Chromium/Wayland apps.
     *  - `trackpadMode = true` (HDMI display or user toggled `Mouse` chip): relative cursor
     *    with acceleration, tap=left-click, double-tap-hold=drag, 2-finger tap=right-click,
     *    and 2-finger natural scroll with `axis_source=finger` + `axis_stop` kinetic fling.
     */
    fun onTouchEvent(event: MotionEvent, trackpadMode: Boolean): Boolean {
        if ((event.source and InputDevice.SOURCE_MOUSE) == InputDevice.SOURCE_MOUSE && !trackpadMode) {
            return onMouseEvent(event)
        }
        return if (trackpadMode) {
            onTrackpadEvent(event)
        } else {
            onDirectTouchEvent(event)
        }
    }

    private fun onDirectTouchEvent(event: MotionEvent): Boolean {
        when (event.actionMasked) {
            MotionEvent.ACTION_DOWN, MotionEvent.ACTION_POINTER_DOWN -> {
                val idx = event.actionIndex
                val id = event.getPointerId(idx)
                activeTouches.add(id)
                NativeBridge.nativeTouch(id, TOUCH_DOWN, mapX(event.getX(idx)), mapY(event.getY(idx)))
            }
            MotionEvent.ACTION_MOVE -> {
                for (i in 0 until event.pointerCount) {
                    val id = event.getPointerId(i)
                    NativeBridge.nativeTouch(id, TOUCH_MOTION, mapX(event.getX(i)), mapY(event.getY(i)))
                }
            }
            MotionEvent.ACTION_POINTER_UP, MotionEvent.ACTION_UP -> {
                val idx = event.actionIndex
                val id = event.getPointerId(idx)
                activeTouches.remove(id)
                NativeBridge.nativeTouch(id, TOUCH_UP, mapX(event.getX(idx)), mapY(event.getY(idx)))
            }
            MotionEvent.ACTION_CANCEL -> {
                activeTouches.clear()
                NativeBridge.nativeTouch(0, TOUCH_CANCEL, 0.0, 0.0)
            }
            else -> return false
        }
        return true
    }

    private fun onMouseEvent(event: MotionEvent): Boolean {
        cursorX = mapX(event.x)
        cursorY = mapY(event.y)
        NativeBridge.nativePointerMotion(cursorX, cursorY)
        when (event.actionMasked) {
            MotionEvent.ACTION_DOWN -> NativeBridge.nativePointerButton(BTN_LEFT, true)
            MotionEvent.ACTION_UP -> NativeBridge.nativePointerButton(BTN_LEFT, false)
            MotionEvent.ACTION_HOVER_MOVE -> {}
            MotionEvent.ACTION_SCROLL -> emitWheelScroll(event)
        }
        return true
    }

    private fun emitWheelScroll(event: MotionEvent) {
        val rawV = event.getAxisValue(MotionEvent.AXIS_VSCROLL)
        val rawH = event.getAxisValue(MotionEvent.AXIS_HSCROLL)
        if (rawV == 0f && rawH == 0f) return
        val dv = if (rawV != 0f) (-rawV).roundToInt().let { if (it == 0) (if (rawV > 0f) -1 else 1) else it } else 0
        val dh = if (rawH != 0f) rawH.roundToInt().let { if (it == 0) (if (rawH > 0f) 1 else -1) else it } else 0
        NativeBridge.nativePointerAxisEx(
            -rawV.toDouble() * WHEEL_STEP_PX,
            rawH.toDouble() * WHEEL_STEP_PX,
            AXIS_SOURCE_WHEEL,
            dv,
            dh,
        )
    }

    /** Multi-touch trackpad mode (external HDMI or user-toggled `Mouse` chip). */
    private fun onTrackpadEvent(event: MotionEvent): Boolean {
        when (event.actionMasked) {
            MotionEvent.ACTION_DOWN -> {
                lastTouchX = event.x
                lastTouchY = event.y
                downTimeMs = event.eventTime
                movedDist = 0f
                twoFingerDown = false
                twoFingerMoved = false
                // Double-tap-and-hold enters drag mode cleanly for moving windows/scrollbars.
                if (event.eventTime - lastTapUpMs < DOUBLE_TAP_WINDOW_MS) {
                    dragging = true
                    NativeBridge.nativePointerButton(BTN_LEFT, true)
                }
            }
            MotionEvent.ACTION_POINTER_DOWN -> {
                if (event.pointerCount >= 2) {
                    if (dragging) {
                        NativeBridge.nativePointerButton(BTN_LEFT, false)
                        dragging = false
                    }
                    twoFingerDown = true
                    twoFingerMoved = false
                    lastScrollX = (event.getX(0) + event.getX(1)) * 0.5f
                    lastScrollY = (event.getY(0) + event.getY(1)) * 0.5f
                }
            }
            MotionEvent.ACTION_MOVE -> {
                if (twoFingerDown && event.pointerCount >= 2) {
                    val midX = (event.getX(0) + event.getX(1)) * 0.5f
                    val midY = (event.getY(0) + event.getY(1)) * 0.5f
                    val dx = midX - lastScrollX
                    val dy = midY - lastScrollY
                    lastScrollX = midX
                    lastScrollY = midY
                    movedDist += abs(dx) + abs(dy)
                    if (movedDist > TAP_SLOP_PX) {
                        twoFingerMoved = true
                    }
                    if (twoFingerMoved && (dx != 0f || dy != 0f)) {
                        scrollingActive = true
                        // Natural scrolling with finger source (axis_stop fires on lift for fling).
                        NativeBridge.nativePointerAxisEx(
                            -dy.toDouble() * SCROLL_GAIN,
                            -dx.toDouble() * SCROLL_GAIN,
                            AXIS_SOURCE_FINGER,
                            0,
                            0,
                        )
                    }
                } else if (!twoFingerDown) {
                    val rawDx = event.x - lastTouchX
                    val rawDy = event.y - lastTouchY
                    lastTouchX = event.x
                    lastTouchY = event.y
                    val step = hypot(rawDx, rawDy)
                    movedDist += step
                    // Gentle acceleration: precise 1.1x slow nudges, brisk 2.4x sweeps.
                    val accel = (1.1f + (step / 28f)).coerceIn(1.1f, 2.4f)
                    cursorX = (cursorX + (rawDx * accel).toDouble()).coerceIn(0.0, maxW - 1.0)
                    cursorY = (cursorY + (rawDy * accel).toDouble()).coerceIn(0.0, maxH - 1.0)
                    NativeBridge.nativePointerMotion(cursorX, cursorY)
                }
            }
            MotionEvent.ACTION_POINTER_UP -> {
                if (event.pointerCount <= 2) {
                    if (scrollingActive) {
                        NativeBridge.nativePointerAxisStop(true, true)
                        scrollingActive = false
                    } else if (twoFingerDown && !twoFingerMoved && movedDist < TAP_SLOP_PX) {
                        NativeBridge.nativePointerButton(BTN_RIGHT, true)
                        NativeBridge.nativePointerButton(BTN_RIGHT, false)
                    }
                    twoFingerDown = false
                    // Re-anchor remaining finger so cursor doesn't jump after lifting second finger.
                    val keepIdx = if (event.actionIndex == 0) 1 else 0
                    if (keepIdx < event.pointerCount) {
                        lastTouchX = event.getX(keepIdx)
                        lastTouchY = event.getY(keepIdx)
                    }
                }
            }
            MotionEvent.ACTION_UP -> {
                if (scrollingActive) {
                    NativeBridge.nativePointerAxisStop(true, true)
                    scrollingActive = false
                }
                if (dragging) {
                    NativeBridge.nativePointerButton(BTN_LEFT, false)
                    dragging = false
                    lastTapUpMs = 0L
                } else if (!twoFingerDown && movedDist < TAP_SLOP_PX && (event.eventTime - downTimeMs) < TAP_MAX_MS) {
                    NativeBridge.nativePointerButton(BTN_LEFT, true)
                    NativeBridge.nativePointerButton(BTN_LEFT, false)
                    lastTapUpMs = event.eventTime
                }
                twoFingerDown = false
                twoFingerMoved = false
            }
            MotionEvent.ACTION_CANCEL -> resetActiveState()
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
        private const val TOUCH_DOWN = 0
        private const val TOUCH_UP = 1
        private const val TOUCH_MOTION = 2
        private const val TOUCH_CANCEL = 3
        private const val AXIS_SOURCE_WHEEL = 0
        private const val AXIS_SOURCE_FINGER = 1
        private const val WHEEL_STEP_PX = 15.0
        private const val SCROLL_GAIN = 1.0
        private const val TAP_SLOP_PX = 16f
        private const val TAP_MAX_MS = 220L
        private const val DOUBLE_TAP_WINDOW_MS = 280L
    }
}
