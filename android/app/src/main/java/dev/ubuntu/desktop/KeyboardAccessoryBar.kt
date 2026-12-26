package dev.ubuntu.desktop

import android.annotation.SuppressLint
import android.content.Context
import android.graphics.Color
import android.graphics.Typeface
import android.graphics.drawable.GradientDrawable
import android.graphics.drawable.LayerDrawable
import android.os.Handler
import android.os.Looper
import android.util.AttributeSet
import android.util.TypedValue
import android.view.Gravity
import android.view.HapticFeedbackConstants
import android.view.MotionEvent
import android.view.View
import android.widget.FrameLayout
import android.widget.HorizontalScrollView
import android.widget.LinearLayout
import android.widget.TextView

/**
 * macOS-inspired 2-row soft-keyboard accessory bar docked above Android's IME.
 *
 * Layout:
 *  - Left Row 1 (Modifiers): `esc`, `⇥`, `⌃`, `⌥`, `⇧`, `⌘`
 *      * Tap modifier: one-shot latch (auto-releases after next key), active green dot beside glyph
 *      * Hold modifier (~380 ms): lock ON (glowing green dot + emerald border + lock bar), tap to unlock
 *  - Left Row 2 (Navigation & terminal): `home`, `end`, `pgup`, `pgdn`, `del`, `^C`, `|`, `~`, `/`, `-`, `_`, `` ` ``, `\`
 *  - Right (2-row Inverted-T arrows): `↑` centered above `← ↓ →`, with press-and-hold auto-repeat.
 */
class KeyboardAccessoryBar @JvmOverloads constructor(
    context: Context,
    attrs: AttributeSet? = null,
    defStyleAttr: Int = 0,
) : LinearLayout(context, attrs, defStyleAttr) {

    enum class ModState { OFF, LATCHED, LOCKED }

    private class ModifierKey(
        val evdev: Int,
        val container: FrameLayout,
        val labelView: TextView,
        val dotView: View,
        val lockBar: View,
        var state: ModState = ModState.OFF,
        var pressed: Boolean = false,
        var lockedThisPress: Boolean = false,
        var longPressTask: Runnable? = null,
    )

    private val handler = Handler(Looper.getMainLooper())
    private val modifiers = mutableListOf<ModifierKey>()
    private val repeatRunnables = mutableListOf<Runnable>()

    private fun dp(value: Float): Int =
        TypedValue.applyDimension(TypedValue.COMPLEX_UNIT_DIP, value, resources.displayMetrics).toInt()

    init {
        orientation = HORIZONTAL
        gravity = Gravity.CENTER_VERTICAL
        isClickable = true
        isFocusable = false
        elevation = dp(12f).toFloat()
        setPadding(dp(6f), dp(6f), dp(6f), dp(6f))
        background = buildTrayBackground()

        val leftColumn = LinearLayout(context).apply {
            orientation = VERTICAL
            layoutParams = LayoutParams(0, LayoutParams.WRAP_CONTENT, 1f)
        }

        // Row 1: macOS modifiers bar (`esc`, `⇥`, `⌃ •`, `⌥ •`, `⇧ •`, `⌘ •`)
        val modRow = LinearLayout(context).apply {
            orientation = HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            layoutParams = LayoutParams(LayoutParams.MATCH_PARENT, dp(KEY_HEIGHT_DP))
        }
        modRow.addView(buildInstantKey("esc", EVDEV_ESC, "Escape", textSp = 11f, weight = 1f, endGapDp = 3f))
        modRow.addView(buildInstantKey("⇥", EVDEV_TAB, "Tab", textSp = 14f, weight = 1f, endGapDp = 3f))
        modRow.addView(buildModifierKey("⌃", EVDEV_CTRL, "Control", endGapDp = 3f))
        modRow.addView(buildModifierKey("⌥", EVDEV_ALT, "Option Alt", endGapDp = 3f))
        modRow.addView(buildModifierKey("⇧", EVDEV_SHIFT, "Shift", endGapDp = 3f))
        modRow.addView(buildModifierKey("⌘", EVDEV_META, "Command Super", endGapDp = 0f))
        leftColumn.addView(modRow)

        // Row 2: scrollable navigation & terminal helper bar
        val navScroll = HorizontalScrollView(context).apply {
            isHorizontalScrollBarEnabled = false
            overScrollMode = View.OVER_SCROLL_NEVER
            layoutParams = LayoutParams(LayoutParams.MATCH_PARENT, dp(KEY_HEIGHT_DP)).apply {
                topMargin = dp(ROW_GAP_DP)
            }
        }
        val navRow = LinearLayout(context).apply {
            orientation = HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            layoutParams = LayoutParams(LayoutParams.WRAP_CONTENT, LayoutParams.MATCH_PARENT)
        }
        navRow.addView(buildNavKey("home", EVDEV_HOME, "Home"))
        navRow.addView(buildNavKey("end", EVDEV_END, "End"))
        navRow.addView(buildNavKey("pgup", EVDEV_PGUP, "Page Up"))
        navRow.addView(buildNavKey("pgdn", EVDEV_PGDN, "Page Down"))
        navRow.addView(buildNavKey("del", EVDEV_DELETE, "Forward Delete"))
        navRow.addView(buildCtrlMacroKey("^C", EVDEV_C, "Ctrl C"))
        for (sym in listOf("|", "~", "/", "-", "_", "`", "\\")) {
            navRow.addView(buildSymbolKey(sym))
        }
        navScroll.addView(navRow)
        leftColumn.addView(navScroll)

        addView(leftColumn)

        // Right cluster: pure macOS 2-row Inverted-T arrows (`↑` centered over `← ↓ →`)
        val arrowCluster = LinearLayout(context).apply {
            orientation = VERTICAL
            gravity = Gravity.CENTER
            layoutParams = LayoutParams(LayoutParams.WRAP_CONTENT, LayoutParams.WRAP_CONTENT).apply {
                marginStart = dp(6f)
            }
        }
        val arrowTopRow = LinearLayout(context).apply {
            orientation = HORIZONTAL
            gravity = Gravity.CENTER
            layoutParams = LayoutParams(LayoutParams.WRAP_CONTENT, dp(KEY_HEIGHT_DP))
        }
        arrowTopRow.addView(View(context).apply {
            layoutParams = LayoutParams(dp(ARROW_W_DP), LayoutParams.MATCH_PARENT).apply {
                marginEnd = dp(ARROW_GAP_DP)
            }
        })
        arrowTopRow.addView(buildArrowKey("↑", EVDEV_UP, "Up Arrow", endGapDp = ARROW_GAP_DP))
        arrowTopRow.addView(View(context).apply {
            layoutParams = LayoutParams(dp(ARROW_W_DP), LayoutParams.MATCH_PARENT)
        })

        val arrowBottomRow = LinearLayout(context).apply {
            orientation = HORIZONTAL
            gravity = Gravity.CENTER
            layoutParams = LayoutParams(LayoutParams.WRAP_CONTENT, dp(KEY_HEIGHT_DP)).apply {
                topMargin = dp(ROW_GAP_DP)
            }
        }
        arrowBottomRow.addView(buildArrowKey("←", EVDEV_LEFT, "Left Arrow", endGapDp = ARROW_GAP_DP))
        arrowBottomRow.addView(buildArrowKey("↓", EVDEV_DOWN, "Down Arrow", endGapDp = ARROW_GAP_DP))
        arrowBottomRow.addView(buildArrowKey("→", EVDEV_RIGHT, "Right Arrow", endGapDp = 0f))

        arrowCluster.addView(arrowTopRow)
        arrowCluster.addView(arrowBottomRow)
        addView(arrowCluster)
    }

    override fun onDetachedFromWindow() {
        releaseAll()
        super.onDetachedFromWindow()
    }

    fun hasActiveModifier(): Boolean = modifiers.any { it.state != ModState.OFF }

    fun isModifierActive(evdev: Int): Boolean =
        modifiers.any { it.evdev == evdev && it.state != ModState.OFF }

    /** Releases one-shot latched modifiers after a non-modifier key while keeping locked ones held. */
    fun consumeLatched() {
        var changed = false
        for (m in modifiers) {
            if (m.state == ModState.LATCHED) {
                m.state = ModState.OFF
                NativeBridge.nativeKey(m.evdev, false)
                updateModifierVisual(m)
                changed = true
            }
        }
        if (changed) invalidate()
    }

    /** Cleanly cancels pending hold timers, stops arrow repeats, and releases all Wayland modifiers. */
    fun releaseAll() {
        for (r in repeatRunnables) {
            handler.removeCallbacks(r)
        }
        repeatRunnables.clear()
        for (m in modifiers) {
            m.longPressTask?.let { handler.removeCallbacks(it) }
            m.longPressTask = null
            m.pressed = false
            if (m.state != ModState.OFF) {
                m.state = ModState.OFF
                NativeBridge.nativeKey(m.evdev, false)
            }
            updateModifierVisual(m)
        }
    }

    /**
     * Dispatches text typed on Android's soft keyboard while at least one modifier is active.
     * Uses evdev key events so Wayland/xkb applies Ctrl/Alt/Shift/Super properly.
     */
    fun commitTextWithModifiers(text: CharSequence) {
        if (!hasActiveModifier()) {
            NativeBridge.nativeCommitText(text.toString())
            return
        }
        for (ch in text) {
            val mapped = charToEvdev(ch)
            if (mapped != null) {
                val (code, needsShift) = mapped
                val shiftAlreadyHeld = isModifierActive(EVDEV_SHIFT)
                if (needsShift && !shiftAlreadyHeld) NativeBridge.nativeKey(EVDEV_SHIFT, true)
                NativeBridge.nativeKey(code, true)
                NativeBridge.nativeKey(code, false)
                if (needsShift && !shiftAlreadyHeld) NativeBridge.nativeKey(EVDEV_SHIFT, false)
            } else {
                NativeBridge.nativeCommitText(ch.toString())
            }
            consumeLatched()
        }
    }

    private fun buildTrayBackground(): LayerDrawable {
        val base = GradientDrawable(
            GradientDrawable.Orientation.TOP_BOTTOM,
            intArrayOf(Color.parseColor("#F01F1F23"), Color.parseColor("#F0161618")),
        )
        val topHairline = GradientDrawable().apply {
            shape = GradientDrawable.RECTANGLE
            setColor(Color.parseColor("#38FFFFFF"))
        }
        return LayerDrawable(arrayOf(base, topHairline)).apply {
            setLayerInset(1, 0, 0, 0, 0)
            setLayerGravity(1, Gravity.TOP)
            setLayerHeight(1, dp(1f).coerceAtLeast(1))
        }
    }

    private fun buildKeyBackground(
        pressed: Boolean,
        state: ModState = ModState.OFF,
    ): GradientDrawable {
        val fill = when {
            state == ModState.LOCKED && pressed -> "#FF264E35"
            state == ModState.LOCKED -> "#E61E3D2A"
            state == ModState.LATCHED && pressed -> "#FF444845"
            state == ModState.LATCHED -> "#E6363A38"
            pressed -> "#FF4C4C52"
            else -> "#E62D2D32"
        }
        val strokeColor = when (state) {
            ModState.LOCKED -> "#FF30D158"
            ModState.LATCHED -> "#A630D158"
            ModState.OFF -> if (pressed) "#55FFFFFF" else "#2AFFFFFF"
        }
        val strokeWidth = if (state == ModState.LOCKED) dp(1.25f).coerceAtLeast(2) else dp(0.75f).coerceAtLeast(1)
        return GradientDrawable().apply {
            shape = GradientDrawable.RECTANGLE
            cornerRadius = dp(9f).toFloat()
            setColor(Color.parseColor(fill))
            setStroke(strokeWidth, Color.parseColor(strokeColor))
        }
    }

    private fun buildDotDrawable(state: ModState): LayerDrawable {
        val outer = GradientDrawable().apply {
            shape = GradientDrawable.OVAL
            setColor(
                when (state) {
                    ModState.LOCKED -> Color.parseColor("#6630D158")
                    ModState.LATCHED -> Color.parseColor("#3330D158")
                    ModState.OFF -> Color.TRANSPARENT
                },
            )
        }
        val inner = GradientDrawable().apply {
            shape = GradientDrawable.OVAL
            setColor(
                when (state) {
                    ModState.LOCKED -> Color.parseColor("#FF30D158")
                    ModState.LATCHED -> Color.parseColor("#D930D158")
                    ModState.OFF -> Color.parseColor("#38FFFFFF")
                },
            )
        }
        val inset = dp(2f)
        return LayerDrawable(arrayOf(outer, inner)).apply {
            setLayerInset(1, inset, inset, inset, inset)
        }
    }

    private fun updateModifierVisual(m: ModifierKey) {
        m.container.background = buildKeyBackground(m.pressed, m.state)
        m.dotView.background = buildDotDrawable(m.state)
        m.labelView.setTextColor(
            when (m.state) {
                ModState.LOCKED -> Color.parseColor("#FFF2FFF5")
                ModState.LATCHED -> Color.parseColor("#FFE8F8ED")
                ModState.OFF -> Color.parseColor("#FFF2F2F7")
            },
        )
        m.lockBar.visibility = if (m.state == ModState.LOCKED) View.VISIBLE else View.INVISIBLE
    }

    @SuppressLint("ClickableViewAccessibility")
    private fun buildModifierKey(
        symbol: String,
        evdev: Int,
        description: String,
        endGapDp: Float,
    ): View {
        val container = FrameLayout(context).apply {
            contentDescription = description
            layoutParams = LayoutParams(0, LayoutParams.MATCH_PARENT, 1f).apply {
                if (endGapDp > 0f) marginEnd = dp(endGapDp)
            }
        }
        val inner = LinearLayout(context).apply {
            orientation = HORIZONTAL
            gravity = Gravity.CENTER
            layoutParams = FrameLayout.LayoutParams(
                FrameLayout.LayoutParams.MATCH_PARENT,
                FrameLayout.LayoutParams.MATCH_PARENT,
            )
        }
        val label = TextView(context).apply {
            text = symbol
            setTextSize(TypedValue.COMPLEX_UNIT_SP, 15f)
            typeface = Typeface.create("sans-serif-medium", Typeface.NORMAL)
            gravity = Gravity.CENTER
            includeFontPadding = false
        }
        val dot = View(context).apply {
            layoutParams = LayoutParams(dp(9f), dp(9f)).apply {
                marginStart = dp(2.5f)
            }
        }
        inner.addView(label)
        inner.addView(dot)
        container.addView(inner)

        val lockBar = View(context).apply {
            background = GradientDrawable().apply {
                shape = GradientDrawable.RECTANGLE
                cornerRadius = dp(1f).toFloat()
                setColor(Color.parseColor("#FF30D158"))
            }
            layoutParams = FrameLayout.LayoutParams(dp(14f), dp(2f), Gravity.BOTTOM or Gravity.CENTER_HORIZONTAL).apply {
                bottomMargin = dp(3f)
            }
            visibility = View.INVISIBLE
        }
        container.addView(lockBar)

        val mod = ModifierKey(evdev, container, label, dot, lockBar)
        modifiers.add(mod)
        updateModifierVisual(mod)

        container.setOnTouchListener { v, event ->
            when (event.actionMasked) {
                MotionEvent.ACTION_DOWN -> {
                    mod.pressed = true
                    mod.lockedThisPress = false
                    updateModifierVisual(mod)
                    v.performHapticFeedback(HapticFeedbackConstants.KEYBOARD_TAP)
                    val task = Runnable {
                        if (mod.pressed && mod.state != ModState.LOCKED) {
                            mod.lockedThisPress = true
                            val wasOff = mod.state == ModState.OFF
                            mod.state = ModState.LOCKED
                            if (wasOff) NativeBridge.nativeKey(mod.evdev, true)
                            updateModifierVisual(mod)
                            v.performHapticFeedback(HapticFeedbackConstants.LONG_PRESS)
                        }
                    }
                    mod.longPressTask = task
                    handler.postDelayed(task, LOCK_HOLD_MS)
                    true
                }
                MotionEvent.ACTION_UP -> {
                    mod.longPressTask?.let { handler.removeCallbacks(it) }
                    mod.longPressTask = null
                    mod.pressed = false
                    if (!mod.lockedThisPress) {
                        when (mod.state) {
                            ModState.OFF -> {
                                mod.state = ModState.LATCHED
                                NativeBridge.nativeKey(mod.evdev, true)
                            }
                            ModState.LATCHED, ModState.LOCKED -> {
                                mod.state = ModState.OFF
                                NativeBridge.nativeKey(mod.evdev, false)
                            }
                        }
                    }
                    updateModifierVisual(mod)
                    true
                }
                MotionEvent.ACTION_CANCEL -> {
                    mod.longPressTask?.let { handler.removeCallbacks(it) }
                    mod.longPressTask = null
                    mod.pressed = false
                    updateModifierVisual(mod)
                    true
                }
                else -> false
            }
        }
        return container
    }

    @SuppressLint("ClickableViewAccessibility")
    private fun buildInstantKey(
        label: String,
        evdev: Int,
        description: String,
        textSp: Float,
        weight: Float,
        endGapDp: Float,
    ): TextView {
        val tv = makeKeyTextView(label, description, textSp).apply {
            layoutParams = LayoutParams(0, LayoutParams.MATCH_PARENT, weight).apply {
                if (endGapDp > 0f) marginEnd = dp(endGapDp)
            }
            background = buildKeyBackground(pressed = false)
        }
        tv.setOnTouchListener { v, event ->
            when (event.actionMasked) {
                MotionEvent.ACTION_DOWN -> {
                    v.background = buildKeyBackground(pressed = true)
                    v.performHapticFeedback(HapticFeedbackConstants.KEYBOARD_TAP)
                    NativeBridge.nativeKey(evdev, true)
                    true
                }
                MotionEvent.ACTION_UP, MotionEvent.ACTION_CANCEL -> {
                    v.background = buildKeyBackground(pressed = false)
                    NativeBridge.nativeKey(evdev, false)
                    if (event.actionMasked == MotionEvent.ACTION_UP) consumeLatched()
                    true
                }
                else -> false
            }
        }
        return tv
    }

    @SuppressLint("ClickableViewAccessibility")
    private fun buildNavKey(label: String, evdev: Int, description: String): TextView {
        val tv = makeKeyTextView(label, description, 11f).apply {
            setPadding(dp(10f), 0, dp(10f), 0)
            layoutParams = LayoutParams(LayoutParams.WRAP_CONTENT, LayoutParams.MATCH_PARENT).apply {
                marginEnd = dp(3f)
            }
            background = buildKeyBackground(pressed = false)
        }
        attachRepeatingKey(tv, evdev)
        return tv
    }

    @SuppressLint("ClickableViewAccessibility")
    private fun buildArrowKey(label: String, evdev: Int, description: String, endGapDp: Float): TextView {
        val tv = makeKeyTextView(label, description, 14f).apply {
            layoutParams = LayoutParams(dp(ARROW_W_DP), LayoutParams.MATCH_PARENT).apply {
                if (endGapDp > 0f) marginEnd = dp(endGapDp)
            }
            background = buildKeyBackground(pressed = false)
        }
        attachRepeatingKey(tv, evdev)
        return tv
    }

    @SuppressLint("ClickableViewAccessibility")
    private fun attachRepeatingKey(tv: TextView, evdev: Int) {
        var repeatTask: Runnable? = null
        tv.setOnTouchListener { v, event ->
            when (event.actionMasked) {
                MotionEvent.ACTION_DOWN -> {
                    v.background = buildKeyBackground(pressed = true)
                    v.performHapticFeedback(HapticFeedbackConstants.KEYBOARD_TAP)
                    NativeBridge.nativeKey(evdev, true)
                    val task = object : Runnable {
                        override fun run() {
                            NativeBridge.nativeKey(evdev, false)
                            NativeBridge.nativeKey(evdev, true)
                            handler.postDelayed(this, REPEAT_INTERVAL_MS)
                        }
                    }
                    repeatTask = task
                    repeatRunnables.add(task)
                    handler.postDelayed(task, REPEAT_INITIAL_DELAY_MS)
                    true
                }
                MotionEvent.ACTION_UP, MotionEvent.ACTION_CANCEL -> {
                    repeatTask?.let {
                        handler.removeCallbacks(it)
                        repeatRunnables.remove(it)
                    }
                    repeatTask = null
                    v.background = buildKeyBackground(pressed = false)
                    NativeBridge.nativeKey(evdev, false)
                    if (event.actionMasked == MotionEvent.ACTION_UP) consumeLatched()
                    true
                }
                else -> false
            }
        }
    }

    @SuppressLint("ClickableViewAccessibility")
    private fun buildCtrlMacroKey(label: String, evdev: Int, description: String): TextView {
        val tv = makeKeyTextView(label, description, 11f).apply {
            setPadding(dp(10f), 0, dp(10f), 0)
            layoutParams = LayoutParams(LayoutParams.WRAP_CONTENT, LayoutParams.MATCH_PARENT).apply {
                marginEnd = dp(3f)
            }
            background = buildKeyBackground(pressed = false)
        }
        tv.setOnTouchListener { v, event ->
            when (event.actionMasked) {
                MotionEvent.ACTION_DOWN -> {
                    v.background = buildKeyBackground(pressed = true)
                    v.performHapticFeedback(HapticFeedbackConstants.KEYBOARD_TAP)
                    true
                }
                MotionEvent.ACTION_UP -> {
                    v.background = buildKeyBackground(pressed = false)
                    val ctrlHeld = isModifierActive(EVDEV_CTRL)
                    if (!ctrlHeld) NativeBridge.nativeKey(EVDEV_CTRL, true)
                    NativeBridge.nativeKey(evdev, true)
                    NativeBridge.nativeKey(evdev, false)
                    if (!ctrlHeld) NativeBridge.nativeKey(EVDEV_CTRL, false)
                    consumeLatched()
                    true
                }
                MotionEvent.ACTION_CANCEL -> {
                    v.background = buildKeyBackground(pressed = false)
                    true
                }
                else -> false
            }
        }
        return tv
    }

    @SuppressLint("ClickableViewAccessibility")
    private fun buildSymbolKey(symbol: String): TextView {
        val tv = makeKeyTextView(symbol, symbol, 13f).apply {
            minWidth = dp(30f)
            setPadding(dp(8f), 0, dp(8f), 0)
            layoutParams = LayoutParams(LayoutParams.WRAP_CONTENT, LayoutParams.MATCH_PARENT).apply {
                marginEnd = dp(3f)
            }
            background = buildKeyBackground(pressed = false)
        }
        tv.setOnTouchListener { v, event ->
            when (event.actionMasked) {
                MotionEvent.ACTION_DOWN -> {
                    v.background = buildKeyBackground(pressed = true)
                    v.performHapticFeedback(HapticFeedbackConstants.KEYBOARD_TAP)
                    true
                }
                MotionEvent.ACTION_UP -> {
                    v.background = buildKeyBackground(pressed = false)
                    commitTextWithModifiers(symbol)
                    true
                }
                MotionEvent.ACTION_CANCEL -> {
                    v.background = buildKeyBackground(pressed = false)
                    true
                }
                else -> false
            }
        }
        return tv
    }

    private fun makeKeyTextView(label: String, description: String, textSp: Float): TextView =
        TextView(context).apply {
            text = label
            contentDescription = description
            setTextColor(Color.parseColor("#FFF2F2F7"))
            setTextSize(TypedValue.COMPLEX_UNIT_SP, textSp)
            typeface = Typeface.create("sans-serif-medium", Typeface.NORMAL)
            gravity = Gravity.CENTER
            includeFontPadding = false
            maxLines = 1
        }

    /** Maps printable ASCII characters to Linux evdev keycodes and whether Shift is required. */
    private fun charToEvdev(ch: Char): Pair<Int, Boolean>? = when (ch) {
        in 'a'..'z' -> ALPHA_EVDEV[ch - 'a'] to false
        in 'A'..'Z' -> ALPHA_EVDEV[ch - 'A'] to true
        '1' -> 2 to false; '!' -> 2 to true
        '2' -> 3 to false; '@' -> 3 to true
        '3' -> 4 to false; '#' -> 4 to true
        '4' -> 5 to false; '$' -> 5 to true
        '5' -> 6 to false; '%' -> 6 to true
        '6' -> 7 to false; '^' -> 7 to true
        '7' -> 8 to false; '&' -> 8 to true
        '8' -> 9 to false; '*' -> 9 to true
        '9' -> 10 to false; '(' -> 10 to true
        '0' -> 11 to false; ')' -> 11 to true
        '-' -> 12 to false; '_' -> 12 to true
        '=' -> 13 to false; '+' -> 13 to true
        '[' -> 26 to false; '{' -> 26 to true
        ']' -> 27 to false; '}' -> 27 to true
        ';' -> 39 to false; ':' -> 39 to true
        '\'' -> 40 to false; '"' -> 40 to true
        '`' -> 41 to false; '~' -> 41 to true
        '\\' -> 43 to false; '|' -> 43 to true
        ',' -> 51 to false; '<' -> 51 to true
        '.' -> 52 to false; '>' -> 52 to true
        '/' -> 53 to false; '?' -> 53 to true
        ' ' -> 57 to false
        '\t' -> EVDEV_TAB to false
        '\n', '\r' -> EVDEV_ENTER to false
        else -> null
    }

    companion object {
        private const val KEY_HEIGHT_DP = 36f
        private const val ROW_GAP_DP = 4f
        private const val ARROW_W_DP = 35f
        private const val ARROW_GAP_DP = 3f
        private const val LOCK_HOLD_MS = 380L
        private const val REPEAT_INITIAL_DELAY_MS = 400L
        private const val REPEAT_INTERVAL_MS = 55L

        const val EVDEV_ESC = 1
        const val EVDEV_TAB = 15
        const val EVDEV_ENTER = 28
        const val EVDEV_CTRL = 29
        const val EVDEV_SHIFT = 42
        const val EVDEV_C = 46
        const val EVDEV_ALT = 56
        const val EVDEV_HOME = 102
        const val EVDEV_UP = 103
        const val EVDEV_PGUP = 104
        const val EVDEV_LEFT = 105
        const val EVDEV_RIGHT = 106
        const val EVDEV_END = 107
        const val EVDEV_DOWN = 108
        const val EVDEV_PGDN = 109
        const val EVDEV_DELETE = 111
        const val EVDEV_META = 125

        // Linux input-event-codes.h KEY_A .. KEY_Z
        private val ALPHA_EVDEV = intArrayOf(
            30, 48, 46, 32, 18, 33, 34, 35, 23, 36, 37, 38, 50,
            49, 24, 25, 16, 19, 31, 20, 22, 47, 17, 45, 21, 44,
        )
    }
}
