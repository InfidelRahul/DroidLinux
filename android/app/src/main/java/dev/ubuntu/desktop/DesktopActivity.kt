package dev.ubuntu.desktop

import android.annotation.SuppressLint
import android.app.Activity
import android.app.AlertDialog
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.content.Intent
import android.hardware.display.DisplayManager
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.os.PowerManager
import android.provider.Settings
import android.view.Display
import android.view.KeyEvent
import android.view.MotionEvent
import android.view.RoundedCorner
import android.view.SurfaceHolder
import android.view.SurfaceView
import android.view.View
import android.view.WindowInsets
import android.view.WindowInsetsController
import android.view.WindowManager
import android.widget.Button
import android.widget.CheckBox
import android.widget.EditText
import android.widget.FrameLayout
import android.widget.LinearLayout
import android.widget.ProgressBar
import android.widget.ScrollView
import android.widget.TextView
import android.widget.Toast
import android.window.OnBackInvokedCallback
import android.window.OnBackInvokedDispatcher
import java.io.File
import java.util.concurrent.Executors

/**
 * Clean DroidLinux launcher and full-bleed Wayland desktop host:
 *  - Minimal startup view (logo, title, status pill, single primary action, Settings sheet)
 *  - Live boot console overlay showing `session.log` until the first Wayland frame arrives
 *  - One-tap Session Log viewer (with Copy) inside the floating Menu chip
 *  - Automatic external USB-C/HDMI `ExternalDisplayPresentation` + phone trackpad mode
 */
class DesktopActivity : Activity(), SurfaceHolder.Callback, DisplayManager.DisplayListener {
    private val io = Executors.newSingleThreadExecutor()
    private val handler = Handler(Looper.getMainLooper())
    private val inputHandler = InputHandler()
    private lateinit var rootfs: RootfsManager
    private lateinit var displayManager: DisplayManager
    private lateinit var surfaceContainer: FrameLayout
    private lateinit var surfaceView: SurfaceView
    private lateinit var guestImeView: GuestImeView
    private lateinit var imeAccessoryBar: KeyboardAccessoryBar
    private var softKeyboardVisible = false
    private lateinit var startupOverlay: LinearLayout
    private lateinit var bootOverlay: LinearLayout
    private lateinit var bootSpinner: ProgressBar
    private lateinit var bootStatusText: TextView
    private lateinit var bootLogText: TextView
    private lateinit var floatingChip: LinearLayout
    private lateinit var statusText: TextView
    private lateinit var progressContainer: LinearLayout
    private lateinit var progressDetail: TextView
    private lateinit var btnPrimary: Button
    private lateinit var btnSettings: Button
    private lateinit var trackpadBanner: TextView

    private var presentation: ExternalDisplayPresentation? = null
    private var seamlessMode = false
    private var trackpadMode = false
    private var mouseChipActive = false
    private var importing = false
    private var sessionActive = false
    private var useDlCompositor = false
    private var surfaceAlive = false
    private var vsyncRunning = false
    private var activeOsName = "Linux"
    private var startRequestedAtMs = 0L
    private var backCallback: Any? = null
    private var lastBaseW = 0
    private var lastBaseH = 0
    private var lastA11yGen = Long.MIN_VALUE
    private var a11yProvider: ShellA11yProvider? = null
    private var activePreferredModeId = 0
    private var pendingExportFile: File? = null
    private var syncedHostSessionSeq = 0L
    private var lastPushedClip = ""
    private var lastPulledClip = ""
    private val displayPrefs by lazy { getSharedPreferences("droidlinux", MODE_PRIVATE) }
    private val relaxRefreshRunnable = Runnable { applySurfaceFrameRate(boost = false) }
    private val vsyncCallback = object : android.view.Choreographer.FrameCallback {
        override fun doFrame(frameTimeNanos: Long) {
            if (!vsyncRunning || !sessionActive || !surfaceAlive || trackpadMode || !useDlCompositor) {
                vsyncRunning = false
                return
            }
            NativeBridge.nativeVsyncNs(frameTimeNanos)
            android.view.Choreographer.getInstance().postFrameCallback(this)
        }
    }
    private val clipboardPollRunnable = object : Runnable {
        override fun run() {
            if (!sessionActive) return
            ensureClipboardSessionSynced()
            pullGuestClipboardToAndroid(showToast = false)
            checkDisplayModeRequest()
            checkA11yTreeUpdate()
            handler.postDelayed(this, 700L)
        }
    }

    private fun checkA11yTreeUpdate() {
        if (!useDlCompositor || !surfaceAlive) return
        val gen = runCatching { NativeBridge.nativeGetA11yGeneration() }.getOrDefault(0L)
        if (gen != lastA11yGen) {
            lastA11yGen = gen
            a11yProvider?.invalidateSnapshot()
            surfaceView.sendAccessibilityEvent(android.view.accessibility.AccessibilityEvent.TYPE_WINDOW_CONTENT_CHANGED)
        }
    }

    /**
     * Hierarchical Android `AccessibilityNodeProvider` wrapping the live DLKit
     * shell tree with collision-safe 64-bit→32-bit virtual view IDs, generation-
     * cached snapshots (no per-node JNI/JSON churn), full actions, and focus events.
     */
    private inner class ShellA11yProvider : android.view.accessibility.AccessibilityNodeProvider() {
        private var cachedGen = Long.MIN_VALUE
        private var nodesById = HashMap<Long, org.json.JSONObject>()
        private var rootIds = ArrayList<Long>()
        private val longToVid = HashMap<Long, Int>()
        private val vidToLong = HashMap<Int, Long>()
        private var nextVid = 1
        private var a11yFocusedVid = View.NO_ID

        fun invalidateSnapshot() {
            cachedGen = Long.MIN_VALUE
        }

        private fun vidFor(id: Long): Int {
            longToVid[id]?.let { return it }
            val vid = nextVid++
            if (nextVid == Int.MAX_VALUE) nextVid = 1
            longToVid[id] = vid
            vidToLong[vid] = id
            return vid
        }

        private fun ensureFresh() {
            if (!surfaceAlive || !useDlCompositor) {
                nodesById.clear()
                rootIds.clear()
                a11yFocusedVid = View.NO_ID
                cachedGen = Long.MIN_VALUE
                return
            }
            val currentGen = runCatching { NativeBridge.nativeGetA11yGeneration() }.getOrDefault(0L)
            if (currentGen == cachedGen) return
            cachedGen = currentGen
            val payload = runCatching {
                org.json.JSONObject(NativeBridge.nativeGetA11yNodes())
            }.getOrNull() ?: return
            val arr = payload.optJSONArray("nodes") ?: return
            val nextNodes = HashMap<Long, org.json.JSONObject>(arr.length())
            val nextRoots = ArrayList<Long>()
            val liveIds = HashSet<Long>(arr.length())
            for (i in 0 until arr.length()) {
                val obj = arr.optJSONObject(i) ?: continue
                val id = obj.optLong("id", -1L)
                if (id < 0L) continue
                liveIds.add(id)
                vidFor(id)
                nextNodes[id] = obj
                if (obj.isNull("parent")) nextRoots.add(id)
            }
            // Drop stale virtual view IDs removed from the live tree.
            val staleLongs = longToVid.keys.filter { it !in liveIds }
            for (stale in staleLongs) {
                val removedVid = longToVid.remove(stale)
                if (removedVid != null) {
                    vidToLong.remove(removedVid)
                    if (a11yFocusedVid == removedVid) a11yFocusedVid = View.NO_ID
                }
            }
            nodesById = nextNodes
            rootIds = nextRoots
        }

        private fun emitEvent(vid: Int, eventType: Int) {
            val parent = surfaceView.parent ?: return
            val ev = android.view.accessibility.AccessibilityEvent.obtain(eventType)
            ev.setSource(surfaceView, vid)
            ev.packageName = packageName
            parent.requestSendAccessibilityEvent(surfaceView, ev)
        }

        override fun createAccessibilityNodeInfo(virtualViewId: Int): android.view.accessibility.AccessibilityNodeInfo? {
            ensureFresh()
            if (virtualViewId == View.NO_ID) {
                val root = android.view.accessibility.AccessibilityNodeInfo.obtain(surfaceView)
                surfaceView.onInitializeAccessibilityNodeInfo(root)
                for (rid in rootIds) {
                    root.addChild(surfaceView, vidFor(rid))
                }
                return root
            }
            val nodeId = vidToLong[virtualViewId] ?: return null
            val obj = nodesById[nodeId] ?: return null
            val info = android.view.accessibility.AccessibilityNodeInfo.obtain(surfaceView, virtualViewId)
            val parentId = if (obj.isNull("parent")) null else obj.optLong("parent", -1L).takeIf { it >= 0L && it in nodesById }
            if (parentId != null) {
                info.setParent(surfaceView, vidFor(parentId))
            } else {
                info.setParent(surfaceView)
            }
            val children = obj.optJSONArray("children")
            if (children != null) {
                for (ci in 0 until children.length()) {
                    val cid = children.optLong(ci, -1L)
                    if (cid >= 0L && cid in nodesById) {
                        info.addChild(surfaceView, vidFor(cid))
                    }
                }
            }
            val label = obj.optString("label")
            val desc = obj.optString("desc")
            val value = obj.optString("value")
            info.contentDescription = when {
                desc.isNotEmpty() && label.isNotEmpty() -> "$label, $desc"
                label.isNotEmpty() -> label
                else -> desc
            }
            info.text = if (value.isNotEmpty()) value else label
            info.className = when (obj.optString("role")) {
                "Button", "Tab", "MenuItem" -> "android.widget.Button"
                "Switch", "Checkbox" -> "android.widget.CheckBox"
                "Radio" -> "android.widget.RadioButton"
                "TextInput", "TextArea" -> "android.widget.EditText"
                "Slider" -> "android.widget.SeekBar"
                "Heading" -> "android.widget.TextView"
                else -> "android.view.View"
            }
            val loc = IntArray(2)
            surfaceView.getLocationOnScreen(loc)
            val x = obj.optInt("x")
            val y = obj.optInt("y")
            val w = obj.optInt("w")
            val h = obj.optInt("h")
            info.setBoundsInParent(android.graphics.Rect(x, y, x + w, y + h))
            info.setBoundsInScreen(android.graphics.Rect(loc[0] + x, loc[1] + y, loc[0] + x + w, loc[1] + y + h))
            val enabled = !obj.optBoolean("disabled", false)
            info.isEnabled = enabled
            info.isVisibleToUser = w > 0 && h > 0
            info.isFocusable = enabled
            info.isFocused = obj.optBoolean("focused", false)
            info.isAccessibilityFocused = (a11yFocusedVid == virtualViewId)
            info.addAction(
                if (info.isAccessibilityFocused) android.view.accessibility.AccessibilityNodeInfo.ACTION_CLEAR_ACCESSIBILITY_FOCUS
                else android.view.accessibility.AccessibilityNodeInfo.ACTION_ACCESSIBILITY_FOCUS
            )
            if (!obj.isNull("checked")) {
                info.isCheckable = true
                info.isChecked = obj.optBoolean("checked", false)
            }
            if (obj.optBoolean("actionable", false) && enabled) {
                info.isClickable = true
                info.isLongClickable = true
                info.addAction(android.view.accessibility.AccessibilityNodeInfo.ACTION_CLICK)
                info.addAction(android.view.accessibility.AccessibilityNodeInfo.ACTION_LONG_CLICK)
            }
            if (obj.optBoolean("editable", false) && enabled) {
                info.isEditable = true
                info.addAction(android.view.accessibility.AccessibilityNodeInfo.ACTION_SET_TEXT)
                info.addAction(android.view.accessibility.AccessibilityNodeInfo.ACTION_SET_SELECTION)
            }
            if (obj.optBoolean("scrollable", false) && enabled) {
                info.isScrollable = true
                info.addAction(android.view.accessibility.AccessibilityNodeInfo.ACTION_SCROLL_FORWARD)
                info.addAction(android.view.accessibility.AccessibilityNodeInfo.ACTION_SCROLL_BACKWARD)
            }
            return info
        }

        override fun performAction(virtualViewId: Int, action: Int, arguments: android.os.Bundle?): Boolean {
            if (virtualViewId == View.NO_ID) return false
            ensureFresh()
            val nodeId = vidToLong[virtualViewId] ?: return false
            if (nodeId !in nodesById) return false
            when (action) {
                android.view.accessibility.AccessibilityNodeInfo.ACTION_ACCESSIBILITY_FOCUS -> {
                    a11yFocusedVid = virtualViewId
                    emitEvent(virtualViewId, android.view.accessibility.AccessibilityEvent.TYPE_VIEW_ACCESSIBILITY_FOCUSED)
                    return true
                }
                android.view.accessibility.AccessibilityNodeInfo.ACTION_CLEAR_ACCESSIBILITY_FOCUS -> {
                    if (a11yFocusedVid == virtualViewId) a11yFocusedVid = View.NO_ID
                    emitEvent(virtualViewId, android.view.accessibility.AccessibilityEvent.TYPE_VIEW_ACCESSIBILITY_FOCUS_CLEARED)
                    return true
                }
                android.view.accessibility.AccessibilityNodeInfo.ACTION_SET_TEXT -> {
                    val txt = arguments?.getCharSequence(
                        android.view.accessibility.AccessibilityNodeInfo.ACTION_ARGUMENT_SET_TEXT_CHARSEQUENCE
                    )?.toString() ?: ""
                    val ok = runCatching { NativeBridge.nativePerformA11yAction(nodeId, action, txt) }.getOrDefault(false)
                    if (ok) {
                        invalidateSnapshot()
                        surfaceView.sendAccessibilityEvent(android.view.accessibility.AccessibilityEvent.TYPE_WINDOW_CONTENT_CHANGED)
                    }
                    return ok
                }
                android.view.accessibility.AccessibilityNodeInfo.ACTION_SET_SELECTION -> {
                    // Selection is acknowledged cleanly; text input edits flow via ACTION_SET_TEXT.
                    return true
                }
                android.view.accessibility.AccessibilityNodeInfo.ACTION_CLICK,
                android.view.accessibility.AccessibilityNodeInfo.ACTION_LONG_CLICK,
                android.view.accessibility.AccessibilityNodeInfo.ACTION_SCROLL_FORWARD,
                android.view.accessibility.AccessibilityNodeInfo.ACTION_SCROLL_BACKWARD -> {
                    val ok = runCatching { NativeBridge.nativePerformA11yAction(nodeId, action, null) }.getOrDefault(false)
                    if (ok) {
                        invalidateSnapshot()
                        surfaceView.sendAccessibilityEvent(android.view.accessibility.AccessibilityEvent.TYPE_WINDOW_CONTENT_CHANGED)
                    }
                    return ok
                }
                else -> return false
            }
        }
    }

    private val bootPollRunnable = object : Runnable {
        override fun run() {
            if (!sessionActive) return
            val frames = runCatching { NativeBridge.nativeGetFrameCount() }.getOrDefault(0L)
            val clients = runCatching { NativeBridge.nativeGetClientCount() }.getOrDefault(0L)
            if (frames > 0L) {
                bootOverlay.visibility = View.GONE
                return
            }
            val tail = rootfs.readSessionLogTail(14)
            bootLogText.text = if (tail.isNotEmpty()) tail else "Initializing runtime…"
            val exited = tail.contains("exited with code=") || tail.contains("ERROR:")
            if (exited) {
                bootSpinner.visibility = View.GONE
                bootStatusText.text = "Desktop failed to start — see log below"
            } else if (clients > 0L) {
                bootSpinner.visibility = View.VISIBLE
                bootStatusText.text = "Display connected · waiting for first frame…"
            } else {
                bootSpinner.visibility = View.VISIBLE
                bootStatusText.text = "Booting $activeOsName…"
            }
            handler.postDelayed(this, 400L)
        }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        setContentView(R.layout.activity_desktop)

        rootfs = RootfsManager(this)
        rootfs.ensureRuntimeDirs()
        displayManager = getSystemService(DisplayManager::class.java)
        val vc = android.view.ViewConfiguration.get(this)
        inputHandler.configureTouchThresholds(
            touchSlop = vc.scaledTouchSlop.toFloat(),
            doubleTapSlop = vc.scaledDoubleTapSlop.toFloat(),
            doubleTapTimeoutMs = android.view.ViewConfiguration.getDoubleTapTimeout().toLong(),
        )

        surfaceContainer = findViewById(R.id.surfaceContainer)
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU &&
            checkSelfPermission(android.Manifest.permission.POST_NOTIFICATIONS) !=
                android.content.pm.PackageManager.PERMISSION_GRANTED
        ) {
            requestPermissions(arrayOf(android.Manifest.permission.POST_NOTIFICATIONS), 1001)
        }
        surfaceView = findViewById(R.id.desktopSurface)
        surfaceView.contentDescription = "DLDesktop Wayland desktop display surface"
        val provider = ShellA11yProvider()
        a11yProvider = provider
        surfaceView.accessibilityDelegate = object : View.AccessibilityDelegate() {
            override fun getAccessibilityNodeProvider(host: View): android.view.accessibility.AccessibilityNodeProvider = provider
        }
        guestImeView = findViewById(R.id.guestImeView)
        imeAccessoryBar = findViewById(R.id.imeAccessoryBar)
        guestImeView.inputHandler = inputHandler
        guestImeView.accessoryBar = imeAccessoryBar
        inputHandler.onNonModifierKeySent = { imeAccessoryBar.consumeLatched() }
        useDlCompositor = runCatching { NativeBridge.nativeIsDlCompositor() }.getOrDefault(false)
        inputHandler.useNativeTouch = useDlCompositor
        startupOverlay = findViewById(R.id.startupOverlay)
        bootOverlay = findViewById(R.id.bootOverlay)
        bootSpinner = findViewById(R.id.bootSpinner)
        bootStatusText = findViewById(R.id.bootStatusText)
        bootLogText = findViewById(R.id.bootLogText)
        floatingChip = findViewById(R.id.floatingChip)
        statusText = findViewById(R.id.statusText)
        progressContainer = findViewById(R.id.progressContainer)
        progressDetail = findViewById(R.id.progressDetail)
        btnPrimary = findViewById(R.id.btnPrimary)
        btnSettings = findViewById(R.id.btnSettings)
        trackpadBanner = findViewById(R.id.trackpadBanner)

        surfaceView.holder.addCallback(this)
        surfaceView.setOnCapturedPointerListener { _, event -> inputHandler.onCapturedPointerEvent(event) }
        surfaceView.setOnTouchListener { _, event ->
            if (event.actionMasked == android.view.MotionEvent.ACTION_DOWN ||
                event.actionMasked == android.view.MotionEvent.ACTION_MOVE
            ) {
                boostRefreshRate()
            }
            inputHandler.onTouchEvent(event, trackpadMode || mouseChipActive)
        }

        btnPrimary.setOnClickListener {
            if (importing) return@setOnClickListener
            if (rootfs.isRootfsReady()) {
                startDesktopService()
            } else {
                pickRootfsTarball()
            }
        }
        btnSettings.setOnClickListener { showSettingsDialog() }

        val chipMouse = findViewById<TextView>(R.id.chipMouse)
        fun updateModeChip() {
            val inMouse = trackpadMode || mouseChipActive
            chipMouse.setText(if (inMouse) R.string.chip_mouse else R.string.chip_touch)
            chipMouse.alpha = if (inMouse) 1.0f else 0.9f
        }
        updateModeChip()
        chipMouse.setOnClickListener {
            val hasMouse = android.view.InputDevice.getDeviceIds().any { id ->
                val dev = android.view.InputDevice.getDevice(id)
                dev != null && !dev.isVirtual &&
                    (dev.sources and android.view.InputDevice.SOURCE_MOUSE) == android.view.InputDevice.SOURCE_MOUSE
            }
            if (hasMouse && !trackpadMode && hasWindowFocus()) {
                surfaceView.requestPointerCapture()
            } else if (!trackpadMode) {
                inputHandler.resetActiveState()
                mouseChipActive = !mouseChipActive
                updateModeChip()
                Toast.makeText(
                    this,
                    if (mouseChipActive) "Trackpad mode: tap click · double-tap-hold drag · 2-finger scroll"
                    else "Touch mode: 1-finger drag · 2-finger scroll · hold right-click",
                    Toast.LENGTH_SHORT,
                ).show()
            }
        }
        findViewById<TextView>(R.id.chipKeys).setOnClickListener {
            toggleSoftKeyboard()
        }
        findViewById<TextView>(R.id.chipMenu).setOnClickListener {
            showSettingsDialog()
        }
        setupDraggableFloatingChip()

        applyEdgeToEdgeInsets()
        syncClipboardToGuest()
        preloadWallpapers()
        refreshExternalDisplay()
        displayManager.registerDisplayListener(this, null)
        if (DesktopService.isRunning) {
            restoreActiveSessionUi()
        } else {
            refreshStartupState()
        }
    }

    override fun onResume() {
        super.onResume()
        DesktopService.onStateChanged = {
            runOnUiThread {
                if (!DesktopService.isRunning && sessionActive) {
                    restoreStartupUi()
                    val code = DesktopService.lastExitCode
                    val msg = if (code != null && code != 0) {
                        "Desktop exited (code=$code) — see Session Log"
                    } else {
                        "Desktop session ended"
                    }
                    Toast.makeText(this, msg, Toast.LENGTH_SHORT).show()
                }
            }
        }
        if (importing) return
        if (DesktopService.isRunning) {
            restoreActiveSessionUi()
            ensureClipboardSessionSynced()
            pushAndroidClipboardToGuest(showToast = false)
        } else if (sessionActive && System.currentTimeMillis() - startRequestedAtMs > 2500L) {
            restoreStartupUi()
        } else if (!sessionActive) {
            refreshStartupState()
        }
    }

    override fun onPause() {
        DesktopService.onStateChanged = null
        stopVsync()
        handler.removeCallbacks(clipboardPollRunnable)
        handler.removeCallbacks(bootPollRunnable)
        imeAccessoryBar.releaseAll()
        super.onPause()
    }

    override fun onDestroy() {
        stopVsync()
        updateBackHandler(false)
        handler.removeCallbacks(bootPollRunnable)
        handler.removeCallbacks(clipboardPollRunnable)
        displayManager.unregisterDisplayListener(this)
        presentation?.dismiss()
        presentation = null
        io.shutdownNow()
        super.onDestroy()
    }

    @Deprecated("Fallback for API < 33; API 33+ uses OnBackInvokedDispatcher")
    override fun onBackPressed() {
        if (sessionActive) {
            moveTaskToBack(true)
        } else {
            @Suppress("DEPRECATION")
            super.onBackPressed()
        }
    }

    override fun onWindowFocusChanged(hasFocus: Boolean) {
        super.onWindowFocusChanged(hasFocus)
        if (hasFocus && sessionActive) {
            setImmersiveFullscreen(true)
            ensureClipboardSessionSynced()
            pushAndroidClipboardToGuest(showToast = false)
        }
    }

    override fun onKeyDown(keyCode: Int, event: KeyEvent): Boolean =
        if (inputHandler.onKeyEvent(event)) true else super.onKeyDown(keyCode, event)

    override fun onKeyUp(keyCode: Int, event: KeyEvent): Boolean =
        if (inputHandler.onKeyEvent(event)) true else super.onKeyUp(keyCode, event)

    override fun onGenericMotionEvent(event: MotionEvent): Boolean {
        boostRefreshRate()
        return if (inputHandler.onTouchEvent(event, trackpadMode || mouseChipActive)) true else super.onGenericMotionEvent(event)
    }

    override fun surfaceCreated(holder: SurfaceHolder) {
        surfaceAlive = true
        if (!trackpadMode) {
            runCatching { NativeBridge.nativeAttachSurface(holder.surface) }
            applySurfaceFrameRate(boost = false)
            startVsync()
        }
    }

    override fun surfaceChanged(holder: SurfaceHolder, format: Int, width: Int, height: Int) {
        lastBaseW = width.coerceAtLeast(320)
        lastBaseH = height.coerceAtLeast(240)
        inputHandler.setViewBounds(lastBaseW, lastBaseH)
        if (!trackpadMode) {
            // In dl-compositor mode, lock output dimensions directly to the live Surface size
            // so rotation never stretches against a stale/downscaled resolution preference.
            val (outW, outH) = if (useDlCompositor) lastBaseW to lastBaseH else resolveSelectedOutputSize(lastBaseW, lastBaseH)
            writeHardwareDisplayModes(lastBaseW, lastBaseH)
            inputHandler.setOutputBounds(outW, outH)
            runCatching { NativeBridge.nativeUpdateOutput(outW, outH, targetGuestHz()) }
            applySurfaceFrameRate(boost = false)
            surfaceContainer.requestApplyInsets()
            a11yProvider?.invalidateSnapshot()
            surfaceView.sendAccessibilityEvent(android.view.accessibility.AccessibilityEvent.TYPE_WINDOW_CONTENT_CHANGED)
        }
    }

    override fun surfaceDestroyed(holder: SurfaceHolder) {
        surfaceAlive = false
        a11yProvider?.invalidateSnapshot()
        stopVsync()
        handler.removeCallbacks(relaxRefreshRunnable)
        if (!trackpadMode) {
            runCatching { NativeBridge.nativeDetachSurface() }
        }
    }

    override fun onDisplayAdded(displayId: Int) = refreshExternalDisplay()
    override fun onDisplayRemoved(displayId: Int) = refreshExternalDisplay()
    override fun onDisplayChanged(displayId: Int) = refreshExternalDisplay()

    private fun refreshStartupState() {
        val ready = rootfs.isRootfsReady()
        btnPrimary.isEnabled = !importing
        btnSettings.isEnabled = !importing
        if (ready) {
            btnPrimary.setText(R.string.btn_start_desktop)
            val boot = rootfs.resolveBootConfig()
            val (rw, rh) = currentOutputSize()
            val mode = if (seamlessMode) " · seamless" else ""
            statusText.text = "${boot.name} · ${rw}×${rh} · ${refreshSummaryLabel()}$mode"
        } else {
            btnPrimary.setText(R.string.btn_import_rootfs)
            statusText.setText(R.string.status_no_rootfs)
        }
    }

    private fun showSessionLogDialog() {
        val fullLog = rootfs.readFullSessionLog()
        val lines = fullLog.lines()
        val categories = listOf(
            "All" to "",
            "Errors" to "[ERROR]",
            "Warn" to "[WARN]",
            "Desktop" to "[DESKTOP]",
            "Wayland" to "[WAYLAND]",
            "Services" to "[SERVICE]",
            "Packages" to "[PACKAGES]",
        )
        var activeText = fullLog

        val root = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(24, 16, 24, 8)
        }
        val chipsRow = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
        }
        val chipsScroll = android.widget.HorizontalScrollView(this).apply {
            isHorizontalScrollBarEnabled = false
            addView(chipsRow)
        }
        val tv = TextView(this).apply {
            text = fullLog
            typeface = android.graphics.Typeface.MONOSPACE
            textSize = 10.5f
            setTextColor(0xFFD0D7DE.toInt())
            setTextIsSelectable(true)
            setPadding(8, 16, 8, 16)
        }
        val logScroll = ScrollView(this).apply {
            addView(tv)
        }

        val chipViews = mutableListOf<TextView>()
        fun selectFilter(index: Int) {
            val tag = categories[index].second
            activeText = if (tag.isEmpty()) {
                fullLog
            } else {
                val filtered = lines.filter { it.contains(tag) }
                if (filtered.isEmpty()) "No ${categories[index].first.lowercase()} entries." else filtered.joinToString("\n")
            }
            tv.text = activeText
            chipViews.forEachIndexed { i, chip ->
                chip.setBackgroundColor(if (i == index) 0xFF1F6FEB.toInt() else 0xFF21262D.toInt())
                chip.setTextColor(if (i == index) 0xFFFFFFFF.toInt() else 0xFFC9D1D9.toInt())
            }
        }
        categories.forEachIndexed { i, (label, _) ->
            val chip = TextView(this).apply {
                text = label
                textSize = 12f
                setPadding(24, 12, 24, 12)
                layoutParams = LinearLayout.LayoutParams(
                    LinearLayout.LayoutParams.WRAP_CONTENT,
                    LinearLayout.LayoutParams.WRAP_CONTENT,
                ).apply { rightMargin = 10 }
                setOnClickListener { selectFilter(i) }
            }
            chipViews.add(chip)
            chipsRow.addView(chip)
        }
        selectFilter(0)

        root.addView(chipsScroll)
        root.addView(
            logScroll,
            LinearLayout.LayoutParams(
                LinearLayout.LayoutParams.MATCH_PARENT,
                (resources.displayMetrics.heightPixels * 0.55).toInt(),
            ),
        )
        AlertDialog.Builder(this, android.R.style.Theme_DeviceDefault_Dialog_Alert)
            .setTitle("Session Log")
            .setView(root)
            .setPositiveButton("Copy") { _, _ ->
                val cm = getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
                cm.setPrimaryClip(ClipData.newPlainText("DroidLinux session log", activeText))
                Toast.makeText(this, "Copied session log", Toast.LENGTH_SHORT).show()
            }
            .setNegativeButton("Close", null)
            .show()
    }

    private fun showRunCommandDialog() {
        if (!rootfs.isRootfsReady()) {
            Toast.makeText(this, "Import a rootfs first", Toast.LENGTH_SHORT).show()
            return
        }
        val shimBin = File(applicationInfo.nativeLibraryDir, "liblinuxshim.so")
        if (!shimBin.exists()) {
            Toast.makeText(this, "liblinuxshim.so missing", Toast.LENGTH_SHORT).show()
            return
        }

        var activeProc: Process? = null
        val root = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(24, 16, 24, 8)
        }
        val input = EditText(this).apply {
            hint = "Command (e.g. ls /usr/share/applications)"
            setTextColor(0xFFF0F6FC.toInt())
            setHintTextColor(0xFF8B949E.toInt())
            textSize = 13f
            typeface = android.graphics.Typeface.MONOSPACE
            setSingleLine(false)
            maxLines = 4
        }
        val rootCheck = CheckBox(this).apply {
            text = "Run as virtual root (--root)"
            setTextColor(0xFFC9D1D9.toInt())
            textSize = 13f
        }
        val outputView = TextView(this).apply {
            text = "Output will appear here…"
            typeface = android.graphics.Typeface.MONOSPACE
            textSize = 10.5f
            setTextColor(0xFFD0D7DE.toInt())
            setTextIsSelectable(true)
            setPadding(8, 16, 8, 16)
        }
        val outScroll = ScrollView(this).apply { addView(outputView) }
        root.addView(input)
        root.addView(rootCheck)
        root.addView(
            outScroll,
            LinearLayout.LayoutParams(
                LinearLayout.LayoutParams.MATCH_PARENT,
                (resources.displayMetrics.heightPixels * 0.42).toInt(),
            ),
        )

        val dialog = AlertDialog.Builder(this, android.R.style.Theme_DeviceDefault_Dialog_Alert)
            .setTitle("Run Shell Command")
            .setView(root)
            .setPositiveButton("Run", null)
            .setNeutralButton("Copy") { _, _ ->
                val cm = getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
                cm.setPrimaryClip(ClipData.newPlainText("DroidLinux command output", outputView.text.toString()))
                Toast.makeText(this, "Copied output", Toast.LENGTH_SHORT).show()
            }
            .setNegativeButton("Close", null)
            .create()

        dialog.setOnDismissListener {
            runCatching { activeProc?.destroy() }
            activeProc = null
        }
        dialog.show()
        dialog.getButton(AlertDialog.BUTTON_POSITIVE).setOnClickListener {
            val command = input.text.toString().trim()
            if (command.isEmpty()) return@setOnClickListener
            runCatching { activeProc?.destroy() }
            outputView.text = "$ $command\n"
            val asRoot = rootCheck.isChecked
            val boot = rootfs.resolveBootConfig()
            rootfs.ensureRuntimeDirs(boot.uid)
            val cmd = buildList {
                add(shimBin.absolutePath)
                if (asRoot) add("--root")
                add("--uid"); add(boot.uid.toString())
                add("--gid"); add(boot.gid.toString())
                add("--user"); add(boot.user)
                add("--home"); add(boot.home)
                add("--shell"); add(boot.shell)
                boot.extraEnv.forEach { kv ->
                    add("--env"); add(kv)
                }
                add("--rootfs"); add(rootfs.rootfsDir.absolutePath)
                add("--run-dir"); add(rootfs.runDir.absolutePath)
                add("--android-dir"); add(rootfs.savedAndroidFolderPath())
                add("--fakeroot-file"); add(rootfs.fakerootFile.absolutePath)
                add("--clean-env")
                add("--")
                add(boot.shell); add("-lc"); add(command)
            }
            Thread {
                val sb = StringBuilder("$ $command\n")
                runCatching {
                    val pb = ProcessBuilder(cmd).redirectErrorStream(true)
                    val proc = pb.start()
                    activeProc = proc
                    proc.inputStream.bufferedReader().forEachLine { line ->
                        sb.append(line).append('\n')
                        if (sb.length > 32768) sb.delete(0, sb.length - 32768)
                        val snap = sb.toString()
                        runOnUiThread {
                            outputView.text = snap
                            outScroll.post { outScroll.fullScroll(View.FOCUS_DOWN) }
                        }
                    }
                    val rc = runCatching { proc.waitFor() }.getOrDefault(-1)
                    sb.append("\n[exit=$rc]")
                    val finalText = sb.toString()
                    runOnUiThread {
                        outputView.text = finalText
                        outScroll.post { outScroll.fullScroll(View.FOCUS_DOWN) }
                    }
                }.onFailure { err ->
                    runOnUiThread { outputView.text = "ERROR: ${err.message}" }
                }
            }.start()
        }
    }

    private fun showSettingsDialog() {
        val seamlessLabel = if (seamlessMode) "Seamless App Mode: ON" else "Seamless App Mode: OFF"
        val (curW, curH) = currentOutputSize()
        val resLabel = "Display Resolution: ${curW}×${curH} (${resolutionLabelShort()})"
        val hzLabel = "Refresh Rate: ${refreshSummaryLabel()}"
        val items = mutableListOf(
            resLabel,
            hzLabel,
            "Files & Clipboard",
            "Import Rootfs (.tar.xz / .tar.gz / .tar)",
            seamlessLabel,
            "Clear Rootfs (Re-import Needed)",
            "Battery Optimization",
            "Host Probe Diagnostics",
            "GPU Diagnostics",
            "Run Shell Command",
            "View Session Log",
        )
        if (sessionActive) items.add("Shut Down Desktop")

        AlertDialog.Builder(this, android.R.style.Theme_DeviceDefault_Dialog_Alert)
            .setTitle("DroidLinux")
            .setItems(items.toTypedArray()) { _, which ->
                when (items[which]) {
                    resLabel -> showResolutionPicker()
                    hzLabel -> showRefreshPicker()
                    "Files & Clipboard" -> showFilesAndClipboardDialog()
                    "Import Rootfs (.tar.xz / .tar.gz / .tar)" -> pickRootfsTarball()
                    seamlessLabel -> {
                        seamlessMode = !seamlessMode
                        refreshStartupState()
                        Toast.makeText(this, "Seamless mode: ${if (seamlessMode) "ON" else "OFF"}", Toast.LENGTH_SHORT).show()
                    }
                    "Clear Rootfs (Re-import Needed)" -> confirmClearRootfs()
                    "Battery Optimization" -> requestBatteryOptimizationExemption()
                    "Host Probe Diagnostics" -> startActivity(Intent(this, HostProbeActivity::class.java))
                    "GPU Diagnostics" -> {
                        val json = runCatching { NativeBridge.nativeGetGpuDiagnostics() }
                            .getOrElse { "ERROR: ${it.message}" }
                        AlertDialog.Builder(this, android.R.style.Theme_DeviceDefault_Dialog_Alert)
                            .setTitle("GPU Diagnostics")
                            .setMessage(json.ifBlank { "Unavailable (host compositor not started)" })
                            .setPositiveButton("Close", null)
                            .show()
                    }
                    "Run Shell Command" -> showRunCommandDialog()
                    "View Session Log" -> showSessionLogDialog()
                    "Shut Down Desktop" -> shutdownDesktopSession()
                }
            }
            .setNegativeButton("Close", null)
            .show()
    }

    private fun refreshExternalDisplay() {
        val extDisplay = displayManager
            .getDisplays(DisplayManager.DISPLAY_CATEGORY_PRESENTATION)
            .firstOrNull { it.displayId != Display.DEFAULT_DISPLAY }

        if (extDisplay != null && presentation == null) {
            trackpadMode = true
            stopVsync()
            // Detach phone surface cleanly before attaching external display surface.
            runCatching { NativeBridge.nativeDetachSurface() }
            runCatching { File(rootfs.runDir, "display-count.txt").writeText("2\n") }
            if (sessionActive) trackpadBanner.visibility = View.VISIBLE
            presentation = ExternalDisplayPresentation(
                this,
                extDisplay,
                inputHandler,
                onSurfaceReady = { runOnUiThread { startVsync() } },
                onSurfaceLost = { runOnUiThread { stopVsync() } },
            ).also { it.show() }
        } else if (extDisplay == null && presentation != null) {
            stopVsync()
            presentation?.dismiss()
            presentation = null
            trackpadMode = false
            trackpadBanner.visibility = View.GONE
            runCatching { File(rootfs.runDir, "display-count.txt").writeText("1\n") }
            val (w, h) = currentOutputSize()
            val hz = targetGuestHz()
            inputHandler.setOutputBounds(w, h)
            runCatching { NativeBridge.nativeUpdateOutput(w, h, hz) }
            surfaceView.requestApplyInsets()
            if (surfaceView.holder.surface.isValid) {
                runCatching { NativeBridge.nativeAttachSurface(surfaceView.holder.surface) }
                startVsync()
            }
        }
    }

    private fun rawDisplayBounds(): Pair<Int, Int> {
        if (lastBaseW >= 320 && lastBaseH >= 240) {
            return lastBaseW to lastBaseH
        }
        if (surfaceView.width > 0 && surfaceView.height > 0) {
            return surfaceView.width.coerceAtLeast(320) to surfaceView.height.coerceAtLeast(240)
        }
        return if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            val bounds = windowManager.currentWindowMetrics.bounds
            bounds.width().coerceAtLeast(320) to bounds.height().coerceAtLeast(240)
        } else {
            val dm = resources.displayMetrics
            dm.widthPixels.coerceAtLeast(320) to dm.heightPixels.coerceAtLeast(240)
        }
    }

    private fun evenClamp(value: Int, minVal: Int): Int = (value.coerceAtLeast(minVal) and 1.inv()).coerceAtLeast(minVal)

    private fun resolutionPresets(baseW: Int, baseH: Int): List<Triple<String, Int, Int>> {
        val list = mutableListOf<Triple<String, Int, Int>>()
        fun addUnique(label: String, w: Int, h: Int) {
            val ew = evenClamp(w, 320)
            val eh = evenClamp(h, 240)
            if (list.none { it.second == ew && it.third == eh }) {
                list.add(Triple(label, ew, eh))
            }
        }
        // Only expose real hardware-supported panel modes; desktop sizing is managed by Retina scaling.
        val portrait = baseH >= baseW
        val disp = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) display else @Suppress("DEPRECATION") windowManager.defaultDisplay
        disp?.supportedModes
            ?.map { m ->
                val mw = m.physicalWidth
                val mh = m.physicalHeight
                if ((mh >= mw) == portrait) mw to mh else mh to mw
            }
            ?.filter { (w, h) -> w >= 320 && h >= 240 }
            ?.distinct()
            ?.sortedByDescending { it.first.toLong() * it.second.toLong() }
            ?.forEachIndexed { idx, (w, h) ->
                val tag = if (idx == 0) "Native" else "Hardware"
                addUnique(tag, w, h)
            }
        if (list.isEmpty()) {
            addUnique("Native", baseW, baseH)
        }
        return list
    }

    private fun writeHardwareDisplayModes(baseW: Int, baseH: Int) {
        val disp = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) display else @Suppress("DEPRECATION") windowManager.defaultDisplay
        DesktopService.writeHardwareDisplayModes(disp, rootfs.runDir, baseW, baseH)
    }

    private fun applyHardwareModeBySize(reqW: Int, reqH: Int) {
        val disp = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) display else @Suppress("DEPRECATION") windowManager.defaultDisplay
        val portrait = reqH >= reqW
        val best = disp?.supportedModes
            ?.filter { m ->
                val (mw, mh) = if ((m.physicalHeight >= m.physicalWidth) == portrait) {
                    m.physicalWidth to m.physicalHeight
                } else {
                    m.physicalHeight to m.physicalWidth
                }
                evenClamp(mw, 320) == evenClamp(reqW, 320) && evenClamp(mh, 240) == evenClamp(reqH, 240)
            }
            ?.maxByOrNull { it.refreshRate }
        if (best != null) {
            activePreferredModeId = best.modeId
            val lp = window.attributes
            lp.preferredDisplayModeId = best.modeId
            window.attributes = lp
            displayPrefs.edit()
                .putInt(KEY_OUT_W, evenClamp(reqW, 320))
                .putInt(KEY_OUT_H, evenClamp(reqH, 240))
                .apply()
            val hz = if (refreshMode() == REFRESH_60) 60 else kotlin.math.round(best.refreshRate).toInt().coerceIn(30, 240)
            if (sessionActive && !trackpadMode) {
                inputHandler.setOutputBounds(evenClamp(reqW, 320), evenClamp(reqH, 240))
                runCatching { NativeBridge.nativeUpdateOutput(evenClamp(reqW, 320), evenClamp(reqH, 240), hz) }
            }
        }
    }

    private fun checkDisplayModeRequest() {
        val reqFile = File(rootfs.runDir, "display-mode.req")
        if (!reqFile.exists()) return
        val raw = runCatching { reqFile.readText().trim() }.getOrDefault("")
        runCatching { reqFile.delete() }
        val parts = raw.split("x")
        if (parts.size != 2) return
        val rw = parts[0].toIntOrNull() ?: return
        val rh = parts[1].toIntOrNull() ?: return
        if (rw >= 320 && rh >= 240) {
            applyHardwareModeBySize(rw, rh)
        }
    }

    private fun resolveSelectedOutputSize(baseW: Int, baseH: Int): Pair<Int, Int> {
        val savedW = displayPrefs.getInt(KEY_OUT_W, 0)
        val savedH = displayPrefs.getInt(KEY_OUT_H, 0)
        val presets = resolutionPresets(baseW, baseH)
        if (savedW >= 320 && savedH >= 240) {
            val matched = presets.firstOrNull { it.second == evenClamp(savedW, 320) && it.third == evenClamp(savedH, 240) }
            if (matched != null) return matched.second to matched.third
        }
        return evenClamp(baseW, 320) to evenClamp(baseH, 240)
    }

    private fun resolutionLabelShort(): String {
        val (w, h) = currentOutputSize()
        return "${w}×${h}"
    }

    private fun currentOutputSize(): Pair<Int, Int> {
        val (baseW, baseH) = rawDisplayBounds()
        return resolveSelectedOutputSize(baseW, baseH)
    }

    private fun maxDisplayHz(): Int {
        val disp = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) display else @Suppress("DEPRECATION") windowManager.defaultDisplay
        val active = disp?.refreshRate ?: 60f
        val peak = disp?.supportedModes?.maxOfOrNull { it.refreshRate } ?: active
        return kotlin.math.round(maxOf(active, peak)).toInt().coerceIn(60, 240)
    }

    private fun refreshMode(): String = displayPrefs.getString(KEY_REFRESH_MODE, REFRESH_ADAPTIVE) ?: REFRESH_ADAPTIVE

    private fun targetGuestHz(): Int = when (refreshMode()) {
        REFRESH_60 -> 60
        else -> maxDisplayHz()
    }

    private fun refreshSummaryLabel(): String = when (refreshMode()) {
        REFRESH_60 -> "60Hz"
        REFRESH_MAX -> "${maxDisplayHz()}Hz"
        else -> "LTPO 1–${maxDisplayHz()}Hz"
    }

    private fun applySurfaceFrameRate(boost: Boolean) {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.R) return
        val surf = surfaceView.holder.surface
        if (!surf.isValid) return
        val maxHz = maxDisplayHz().toFloat()
        val rate = when (refreshMode()) {
            REFRESH_60 -> 60f
            REFRESH_MAX -> maxHz
            else -> if (boost) maxHz else 0f // 0f lets Android LTPO governor scale freely 1–120Hz+
        }
        val strategy = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
            android.view.Surface.CHANGE_FRAME_RATE_ONLY_IF_SEAMLESS
        } else {
            0
        }
        runCatching {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
                surf.setFrameRate(rate, android.view.Surface.FRAME_RATE_COMPATIBILITY_DEFAULT, strategy)
            } else {
                surf.setFrameRate(rate, android.view.Surface.FRAME_RATE_COMPATIBILITY_DEFAULT)
            }
        }
        // Preserve an explicit user-selected hardware mode ID while letting LTPO scale refresh freely otherwise.
        val lp = window.attributes
        if (lp.preferredDisplayModeId != activePreferredModeId || lp.preferredRefreshRate != 0f) {
            lp.preferredDisplayModeId = activePreferredModeId
            lp.preferredRefreshRate = 0f
            window.attributes = lp
        }
    }

    private fun boostRefreshRate() {
        if (refreshMode() != REFRESH_ADAPTIVE) return
        handler.removeCallbacks(relaxRefreshRunnable)
        applySurfaceFrameRate(boost = true)
        handler.postDelayed(relaxRefreshRunnable, 1200L)
    }

    private fun showResolutionPicker() {
        val (baseW, baseH) = rawDisplayBounds()
        val presets = resolutionPresets(baseW, baseH)
        val (curW, curH) = resolveSelectedOutputSize(baseW, baseH)
        val checked = presets.indexOfFirst { it.second == curW && it.third == curH }.coerceAtLeast(0)
        val labels = presets.map { (name, w, h) -> "$name  (${w}×${h})" }.toTypedArray()
        AlertDialog.Builder(this, android.R.style.Theme_DeviceDefault_Dialog_Alert)
            .setTitle("Hardware Display Mode")
            .setSingleChoiceItems(labels, checked) { dialog, idx ->
                val (_, w, h) = presets[idx]
                applyHardwareModeBySize(w, h)
                refreshStartupState()
                Toast.makeText(this, "Hardware Mode: ${w}×${h}", Toast.LENGTH_SHORT).show()
                dialog.dismiss()
            }
            .setNegativeButton("Cancel", null)
            .show()
    }

    private fun showRefreshPicker() {
        val maxHz = maxDisplayHz()
        val modes = listOf(
            REFRESH_ADAPTIVE to "Adaptive LTPO (1–${maxHz}Hz, recommended)",
            REFRESH_60 to "60Hz (Battery Saver)",
            REFRESH_MAX to "Max (${maxHz}Hz)",
        )
        val cur = refreshMode()
        val checked = modes.indexOfFirst { it.first == cur }.coerceAtLeast(0)
        AlertDialog.Builder(this, android.R.style.Theme_DeviceDefault_Dialog_Alert)
            .setTitle("Refresh Rate")
            .setSingleChoiceItems(modes.map { it.second }.toTypedArray(), checked) { dialog, idx ->
                val mode = modes[idx].first
                displayPrefs.edit().putString(KEY_REFRESH_MODE, mode).apply()
                applySurfaceFrameRate(boost = false)
                if (sessionActive && !trackpadMode) {
                    val (w, h) = currentOutputSize()
                    runCatching { NativeBridge.nativeUpdateOutput(w, h, targetGuestHz()) }
                }
                refreshStartupState()
                Toast.makeText(this, "Refresh: ${refreshSummaryLabel()}", Toast.LENGTH_SHORT).show()
                dialog.dismiss()
            }
            .setNegativeButton("Cancel", null)
            .show()
    }

    private fun currentRefreshHz(): Int = targetGuestHz()

    private fun updateBackHandler(minimizeOnBack: Boolean) {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.TIRAMISU) return
        val existing = backCallback as? OnBackInvokedCallback
        if (minimizeOnBack && existing == null) {
            val cb = OnBackInvokedCallback { moveTaskToBack(true) }
            onBackInvokedDispatcher.registerOnBackInvokedCallback(
                OnBackInvokedDispatcher.PRIORITY_DEFAULT,
                cb,
            )
            backCallback = cb
        } else if (!minimizeOnBack && existing != null) {
            onBackInvokedDispatcher.unregisterOnBackInvokedCallback(existing)
            backCallback = null
        }
    }

    private fun startVsync() {
        if (!useDlCompositor || vsyncRunning || !sessionActive || !surfaceAlive || trackpadMode) return
        vsyncRunning = true
        android.view.Choreographer.getInstance().postFrameCallback(vsyncCallback)
    }

    private fun stopVsync() {
        vsyncRunning = false
        android.view.Choreographer.getInstance().removeFrameCallback(vsyncCallback)
    }

    private fun restoreActiveSessionUi() {
        sessionActive = true
        useDlCompositor = runCatching { NativeBridge.nativeIsDlCompositor() }.getOrDefault(false)
        inputHandler.useNativeTouch = useDlCompositor
        activeOsName = DesktopService.activeOsName.ifBlank { rootfs.resolveBootConfig().name }
        seamlessMode = DesktopService.activeSeamless
        updateBackHandler(true)
        setImmersiveFullscreen(true)
        startupOverlay.visibility = View.GONE
        floatingChip.visibility = View.VISIBLE
        trackpadBanner.visibility = if (trackpadMode) View.VISIBLE else View.GONE
        val frames = runCatching { NativeBridge.nativeGetFrameCount() }.getOrDefault(0L)
        if (frames > 0L) {
            handler.removeCallbacks(bootPollRunnable)
            bootOverlay.visibility = View.GONE
        } else {
            bootSpinner.visibility = View.VISIBLE
            bootStatusText.text = "Booting $activeOsName…"
            bootOverlay.visibility = View.VISIBLE
            handler.removeCallbacks(bootPollRunnable)
            handler.postDelayed(bootPollRunnable, 300L)
        }
        startVsync()
        if (useDlCompositor && lastBaseW >= 320 && lastBaseH >= 240) {
            writeHardwareDisplayModes(lastBaseW, lastBaseH)
            inputHandler.setViewBounds(lastBaseW, lastBaseH)
            inputHandler.setOutputBounds(lastBaseW, lastBaseH)
            runCatching { NativeBridge.nativeUpdateOutput(lastBaseW, lastBaseH, targetGuestHz()) }
            surfaceContainer.requestApplyInsets()
        }
        handler.removeCallbacks(clipboardPollRunnable)
        ensureClipboardSessionSynced()
        handler.postDelayed(clipboardPollRunnable, 700L)
    }

    private fun restoreStartupUi() {
        stopVsync()
        handler.removeCallbacks(bootPollRunnable)
        handler.removeCallbacks(clipboardPollRunnable)
        imeAccessoryBar.releaseAll()
        imeAccessoryBar.visibility = View.GONE
        softKeyboardVisible = false
        lastPushedClip = ""
        lastPulledClip = ""
        sessionActive = false
        updateBackHandler(false)
        setImmersiveFullscreen(false)
        floatingChip.visibility = View.GONE
        bootOverlay.visibility = View.GONE
        trackpadBanner.visibility = View.GONE
        startupOverlay.visibility = View.VISIBLE
        refreshStartupState()
    }

    private fun startDesktopService() {
        useDlCompositor = runCatching { NativeBridge.nativeIsDlCompositor() }.getOrDefault(false)
        inputHandler.useNativeTouch = useDlCompositor
        // Always pass real live Surface dimensions to dl-compositor so touch mapping,
        // notch cutout math, and rendering share the exact same scale_120 from frame 1.
        val (outWidth, outHeight) = if (useDlCompositor) rawDisplayBounds() else currentOutputSize()
        inputHandler.setViewBounds(outWidth, outHeight)
        inputHandler.setOutputBounds(outWidth, outHeight)
        val refreshHz = currentRefreshHz()
        val intent = Intent(this, DesktopService::class.java).apply {
            action = DesktopService.ACTION_START
            putExtra(DesktopService.EXTRA_WIDTH, outWidth)
            putExtra(DesktopService.EXTRA_HEIGHT, outHeight)
            putExtra(DesktopService.EXTRA_REFRESH_HZ, refreshHz)
            putExtra(DesktopService.EXTRA_SEAMLESS, seamlessMode)
        }
        startForegroundService(intent)
        startRequestedAtMs = System.currentTimeMillis()
        sessionActive = true
        updateBackHandler(true)
        setImmersiveFullscreen(true)
        surfaceContainer.requestApplyInsets()
        startupOverlay.visibility = View.GONE
        activeOsName = rootfs.resolveBootConfig().name
        bootSpinner.visibility = View.VISIBLE
        bootStatusText.text = "Booting $activeOsName…"
        bootLogText.text = "Preparing runtime…"
        bootOverlay.visibility = View.VISIBLE
        floatingChip.visibility = View.VISIBLE
        if (trackpadMode) {
            trackpadBanner.visibility = View.VISIBLE
        }
        startVsync()
        handler.removeCallbacks(bootPollRunnable)
        handler.postDelayed(bootPollRunnable, 300L)
        lastPushedClip = ""
        lastPulledClip = ""
        handler.removeCallbacks(clipboardPollRunnable)
        handler.postDelayed(clipboardPollRunnable, 700L)
    }

    private fun shutdownDesktopSession() {
        val intent = Intent(this, DesktopService::class.java).apply {
            action = DesktopService.ACTION_SHUTDOWN
        }
        startService(intent)
        restoreStartupUi()
    }

    private fun confirmClearRootfs() {
        AlertDialog.Builder(this, android.R.style.Theme_DeviceDefault_Dialog_Alert)
            .setTitle("Clear Rootfs?")
            .setMessage("This permanently deletes the deployed Linux rootfs on disk. You will need to import a .tar.xz rootfs archive again.")
            .setPositiveButton("Clear") { _, _ ->
                statusText.text = "Clearing rootfs…"
                io.execute {
                    val ok = rootfs.clearRootfs()
                    runOnUiThread {
                        Toast.makeText(
                            this,
                            if (ok) "Rootfs cleared" else "Failed to clear rootfs",
                            Toast.LENGTH_SHORT,
                        ).show()
                        refreshStartupState()
                    }
                }
            }
            .setNegativeButton("Cancel", null)
            .show()
    }

    private fun pickRootfsTarball() {
        val intent = Intent(Intent.ACTION_OPEN_DOCUMENT).apply {
            addCategory(Intent.CATEGORY_OPENABLE)
            type = "*/*"
        }
        @Suppress("DEPRECATION")
        startActivityForResult(intent, REQ_IMPORT_TARBALL)
    }

    private fun pickSafAndroidFolder() {
        val intent = Intent(Intent.ACTION_OPEN_DOCUMENT_TREE)
        @Suppress("DEPRECATION")
        startActivityForResult(intent, REQ_PICK_SAF)
    }

    private fun showFilesAndClipboardDialog() {
        val items = arrayOf(
            "Import File to Linux (~/Downloads)",
            "Export File from Linux",
            "Push Android Clipboard → Linux",
            "Pull Linux Clipboard → Android",
            "Link ~/Android Folder (SAF)",
        )
        AlertDialog.Builder(this, android.R.style.Theme_DeviceDefault_Dialog_Alert)
            .setTitle("Files & Clipboard")
            .setItems(items) { _, which ->
                when (which) {
                    0 -> pickImportFiles()
                    1 -> {
                        if (!rootfs.isRootfsReady()) {
                            Toast.makeText(this, "Import a rootfs first", Toast.LENGTH_SHORT).show()
                        } else {
                            runCatching { rootfs.guestHomeDir() }
                                .onSuccess { showExportFileBrowser(it) }
                                .onFailure { e -> Toast.makeText(this, "Unsafe guest home: ${e.message}", Toast.LENGTH_LONG).show() }
                        }
                    }
                    2 -> pushAndroidClipboardToGuest(showToast = true)
                    3 -> pullGuestClipboardToAndroid(showToast = true)
                    4 -> pickSafAndroidFolder()
                }
            }
            .setNegativeButton("Close", null)
            .show()
    }

    private fun pickImportFiles() {
        if (!rootfs.isRootfsReady()) {
            Toast.makeText(this, "Import a rootfs first", Toast.LENGTH_SHORT).show()
            return
        }
        val intent = Intent(Intent.ACTION_OPEN_DOCUMENT).apply {
            addCategory(Intent.CATEGORY_OPENABLE)
            type = "*/*"
            putExtra(Intent.EXTRA_ALLOW_MULTIPLE, true)
        }
        @Suppress("DEPRECATION")
        startActivityForResult(intent, REQ_IMPORT_FILE)
    }

    private fun showExportFileBrowser(startDir: File) {
        val homeDir = rootfs.guestHomeDir()
        val sharedDir = File(rootfs.savedAndroidFolderPath())
        val shortcuts = listOf(
            "Home" to homeDir,
            "Downloads" to File(homeDir, "Downloads"),
            "Documents" to File(homeDir, "Documents"),
            "Android" to sharedDir,
            "/tmp" to File(rootfs.rootfsDir, "tmp"),
        )
        var currentDir = if (startDir.isDirectory && rootfs.isAllowedExportPath(startDir)) startDir else homeDir
        val root = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(24, 16, 24, 8)
        }
        val pathText = TextView(this).apply {
            textSize = 11.5f
            typeface = android.graphics.Typeface.MONOSPACE
            setTextColor(0xFF8B949E.toInt())
            setPadding(4, 0, 4, 8)
        }
        val chipsRow = LinearLayout(this).apply { orientation = LinearLayout.HORIZONTAL }
        val chipsScroll = android.widget.HorizontalScrollView(this).apply {
            isHorizontalScrollBarEnabled = false
            addView(chipsRow)
        }
        val listLayout = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL }
        val listScroll = ScrollView(this).apply { addView(listLayout) }
        lateinit var dialog: AlertDialog

        fun renderDir(dir: File) {
            if (runCatching { android.system.Os.lstat(dir.absolutePath) }.isFailure) {
                dir.mkdirs()
            }
            if (!rootfs.isAllowedExportPath(dir)) {
                Toast.makeText(this, "Blocked path outside guest storage", Toast.LENGTH_SHORT).show()
                return
            }
            currentDir = dir
            pathText.text = rootfs.toGuestPath(currentDir)
            listLayout.removeAllViews()
            val entries = mutableListOf<Pair<String, () -> Unit>>()
            val parent = currentDir.parentFile
            if (parent != null && rootfs.isAllowedExportPath(parent)) {
                entries.add("..  (Parent folder)" to { renderDir(parent) })
            }
            val children = currentDir.listFiles().orEmpty()
                .filter { rootfs.isAllowedExportPath(it) }
                .sortedWith(compareBy<File>({ !it.isDirectory }, { it.name.lowercase() }))
            for (child in children) {
                val label = if (child.isDirectory) "📁 ${child.name}/" else "📄 ${child.name}  (${child.length() / 1024} KB)"
                entries.add(label to {
                    if (child.isDirectory) {
                        renderDir(child)
                    } else {
                        pendingExportFile = child
                        val ext = child.extension.lowercase()
                        val mime = android.webkit.MimeTypeMap.getSingleton()
                            .getMimeTypeFromExtension(ext) ?: "application/octet-stream"
                        val intent = Intent(Intent.ACTION_CREATE_DOCUMENT).apply {
                            addCategory(Intent.CATEGORY_OPENABLE)
                            type = mime
                            putExtra(Intent.EXTRA_TITLE, child.name)
                        }
                        dialog.dismiss()
                        @Suppress("DEPRECATION")
                        startActivityForResult(intent, REQ_EXPORT_FILE)
                    }
                })
            }
            if (entries.isEmpty()) {
                listLayout.addView(TextView(this).apply {
                    text = "(Empty directory)"
                    setTextColor(0xFF8B949E.toInt())
                    setPadding(12, 24, 12, 24)
                })
            } else {
                for ((label, action) in entries) {
                    listLayout.addView(TextView(this).apply {
                        text = label
                        textSize = 14f
                        setTextColor(0xFFE6EDF3.toInt())
                        setPadding(16, 20, 16, 20)
                        setOnClickListener { action() }
                    })
                }
            }
        }

        shortcuts.forEach { (label, dir) ->
            chipsRow.addView(TextView(this).apply {
                text = label
                textSize = 12f
                setPadding(22, 12, 22, 12)
                setBackgroundColor(0xFF21262D.toInt())
                setTextColor(0xFFC9D1D9.toInt())
                layoutParams = LinearLayout.LayoutParams(
                    LinearLayout.LayoutParams.WRAP_CONTENT,
                    LinearLayout.LayoutParams.WRAP_CONTENT,
                ).apply { rightMargin = 8 }
                setOnClickListener { renderDir(dir) }
            })
        }
        root.addView(pathText)
        root.addView(chipsScroll)
        root.addView(
            listScroll,
            LinearLayout.LayoutParams(
                LinearLayout.LayoutParams.MATCH_PARENT,
                (resources.displayMetrics.heightPixels * 0.45).toInt(),
            ),
        )
        dialog = AlertDialog.Builder(this, android.R.style.Theme_DeviceDefault_Dialog_Alert)
            .setTitle("Export File from Linux")
            .setView(root)
            .setNegativeButton("Cancel", null)
            .create()
        renderDir(currentDir)
        dialog.show()
    }

    @Deprecated("Using framework Activity result callback to keep zero AndroidX dependencies")
    override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
        super.onActivityResult(requestCode, resultCode, data)
        if (resultCode != RESULT_OK || data == null) return
        when (requestCode) {
            REQ_IMPORT_TARBALL -> data.data?.let { startTarballImport(it) }
            REQ_PICK_SAF -> data.data?.let { uri ->
                contentResolver.takePersistableUriPermission(
                    uri,
                    Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_GRANT_WRITE_URI_PERMISSION,
                )
                rootfs.saveAndroidFolderUri(uri)
                Toast.makeText(this, "Linked ~/Android folder", Toast.LENGTH_SHORT).show()
            }
            REQ_IMPORT_FILE -> {
                val uris = mutableListOf<Uri>()
                data.clipData?.let { cd ->
                    for (i in 0 until cd.itemCount) {
                        cd.getItemAt(i).uri?.let { uris.add(it) }
                    }
                } ?: data.data?.let { uris.add(it) }
                if (uris.isEmpty()) return
                io.execute {
                    val imported = mutableListOf<String>()
                    var failed = 0
                    for (u in uris) {
                        rootfs.importFileFromUri(u)
                            .onSuccess { imported.add(it) }
                            .onFailure { failed++ }
                    }
                    runOnUiThread {
                        val msg = when {
                            imported.size == 1 && failed == 0 -> "Imported to ${imported[0]}"
                            imported.isNotEmpty() -> "Imported ${imported.size} file(s) to ~/Downloads" + if (failed > 0) " ($failed failed)" else ""
                            else -> "Import failed"
                        }
                        Toast.makeText(this, msg, Toast.LENGTH_LONG).show()
                    }
                }
            }
            REQ_EXPORT_FILE -> {
                val uri = data.data ?: return
                val src = pendingExportFile ?: return
                pendingExportFile = null
                io.execute {
                    val res = rootfs.exportFileToUri(src, uri)
                    runOnUiThread {
                        val msg = res.fold(
                            onSuccess = { bytes -> "Exported ${src.name} (${bytes / 1024} KB)" },
                            onFailure = { e -> "Export failed: ${e.message}" },
                        )
                        Toast.makeText(this, msg, Toast.LENGTH_LONG).show()
                    }
                }
            }
        }
    }

    private fun startTarballImport(uri: Uri) {
        importing = true
        btnPrimary.isEnabled = false
        btnSettings.isEnabled = false
        progressContainer.visibility = View.VISIBLE
        progressDetail.text = ""
        statusText.text = "Preparing import…"

        io.execute {
            val res = rootfs.importRootfsTarball(
                uri = uri,
                onStatus = { msg -> runOnUiThread { statusText.text = msg } },
                onProgress = { detail -> runOnUiThread { progressDetail.text = detail } },
            )
            runOnUiThread {
                importing = false
                progressContainer.visibility = View.GONE
                if (res.isSuccess) {
                    Toast.makeText(this, "Rootfs imported", Toast.LENGTH_SHORT).show()
                    refreshStartupState()
                } else {
                    btnPrimary.isEnabled = true
                    btnSettings.isEnabled = true
                    statusText.text = "Import failed: ${res.exceptionOrNull()?.message}"
                }
            }
        }
    }

    @SuppressLint("BatteryLife")
    private fun requestBatteryOptimizationExemption() {
        val pm = getSystemService(PowerManager::class.java)
        if (!pm.isIgnoringBatteryOptimizations(packageName)) {
            val intent = Intent(Settings.ACTION_REQUEST_IGNORE_BATTERY_OPTIMIZATIONS).apply {
                data = Uri.parse("package:$packageName")
            }
            runCatching { startActivity(intent) }
        } else {
            Toast.makeText(this, "Already exempt from battery optimization", Toast.LENGTH_SHORT).show()
        }
    }

    private fun setImmersiveFullscreen(enabled: Boolean) {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            val controller = window.insetsController ?: return
            if (enabled) {
                controller.systemBarsBehavior =
                    WindowInsetsController.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
                controller.hide(WindowInsets.Type.statusBars() or WindowInsets.Type.navigationBars())
            } else {
                controller.show(WindowInsets.Type.statusBars() or WindowInsets.Type.navigationBars())
            }
        } else {
            @Suppress("DEPRECATION")
            window.decorView.systemUiVisibility = if (enabled) {
                View.SYSTEM_UI_FLAG_IMMERSIVE_STICKY or
                    View.SYSTEM_UI_FLAG_FULLSCREEN or
                    View.SYSTEM_UI_FLAG_HIDE_NAVIGATION or
                    View.SYSTEM_UI_FLAG_LAYOUT_STABLE or
                    View.SYSTEM_UI_FLAG_LAYOUT_FULLSCREEN or
                    View.SYSTEM_UI_FLAG_LAYOUT_HIDE_NAVIGATION
            } else {
                View.SYSTEM_UI_FLAG_VISIBLE
            }
        }
    }

    private fun toggleSoftKeyboard() {
        val imm = getSystemService(android.view.inputmethod.InputMethodManager::class.java) ?: return
        val currentlyVisible = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            window.decorView.rootWindowInsets?.isVisible(WindowInsets.Type.ime()) ?: softKeyboardVisible
        } else {
            softKeyboardVisible
        }
        if (currentlyVisible) {
            imm.hideSoftInputFromWindow(guestImeView.windowToken, 0)
            softKeyboardVisible = false
        } else {
            guestImeView.requestFocus()
            imm.showSoftInput(guestImeView, android.view.inputmethod.InputMethodManager.SHOW_IMPLICIT)
            softKeyboardVisible = true
        }
    }

    @SuppressLint("ClickableViewAccessibility")
    private fun setupDraggableFloatingChip() {
        val prefs = getSharedPreferences("droidlinux", Context.MODE_PRIVATE)
        val touchSlop = android.view.ViewConfiguration.get(this).scaledTouchSlop.toFloat()
        var downRawX = 0f
        var downRawY = 0f
        var startChipX = 0f
        var startChipY = 0f
        var dragging = false
        var activeBounds = intArrayOf(0, 0, 0, 0)

        fun clampChip(targetX: Float, targetY: Float): Pair<Float, Float> {
            val parent = floatingChip.parent as? View ?: return targetX to targetY
            val pad = (6 * resources.displayMetrics.density)
            val minX = activeBounds[0] + pad
            val minY = activeBounds[1] + pad
            val maxX = (parent.width - floatingChip.width - activeBounds[2] - pad).coerceAtLeast(minX)
            val maxY = (parent.height - floatingChip.height - activeBounds[3] - pad).coerceAtLeast(minY)
            return targetX.coerceIn(minX, maxX) to targetY.coerceIn(minY, maxY)
        }

        val listener = View.OnTouchListener { target, event ->
            when (event.actionMasked) {
                MotionEvent.ACTION_DOWN -> {
                    downRawX = event.rawX
                    downRawY = event.rawY
                    startChipX = floatingChip.x
                    startChipY = floatingChip.y
                    dragging = false
                    true
                }
                MotionEvent.ACTION_MOVE -> {
                    val dx = event.rawX - downRawX
                    val dy = event.rawY - downRawY
                    if (!dragging && kotlin.math.hypot(dx.toDouble(), dy.toDouble()) > touchSlop) {
                        dragging = true
                    }
                    if (dragging) {
                        val (nx, ny) = clampChip(startChipX + dx, startChipY + dy)
                        floatingChip.x = nx
                        floatingChip.y = ny
                    }
                    true
                }
                MotionEvent.ACTION_UP -> {
                    if (dragging) {
                        val parent = floatingChip.parent as? View
                        if (parent != null && parent.width > 0 && parent.height > 0) {
                            prefs.edit()
                                .putFloat("chip_x_frac", floatingChip.x / parent.width.toFloat())
                                .putFloat("chip_y_frac", floatingChip.y / parent.height.toFloat())
                                .apply()
                        }
                    } else {
                        target.performClick()
                    }
                    dragging = false
                    true
                }
                MotionEvent.ACTION_CANCEL -> {
                    dragging = false
                    true
                }
                else -> false
            }
        }

        floatingChip.setOnTouchListener(listener)
        findViewById<TextView>(R.id.chipMouse).setOnTouchListener(listener)
        findViewById<TextView>(R.id.chipKeys).setOnTouchListener(listener)
        findViewById<TextView>(R.id.chipMenu).setOnTouchListener(listener)

        floatingChip.setOnApplyWindowInsetsListener { _, insets ->
            val sb = systemBarInsets(insets)
            val sa = safeAreaInsets(insets)
            activeBounds = intArrayOf(
                maxOf(sb[0], sa[0]),
                maxOf(sb[1], sa[1]),
                maxOf(sb[2], sa[2]),
                maxOf(sb[3], sa[3]),
            )
            if (!prefs.contains("chip_x_frac") && !prefs.contains("chip_y_frac")) {
                val density = resources.displayMetrics.density
                val isLandscape = resources.displayMetrics.widthPixels > resources.displayMetrics.heightPixels
                val bottomDp = if (isLandscape) 14f else 96f
                val lp = floatingChip.layoutParams as? FrameLayout.LayoutParams
                if (lp != null) {
                    lp.bottomMargin = (bottomDp * density).toInt() + activeBounds[3]
                    lp.rightMargin = (12f * density).toInt() + activeBounds[2]
                    floatingChip.layoutParams = lp
                }
            }
            insets
        }
        floatingChip.addOnLayoutChangeListener { v, _, _, _, _, _, _, _, _ ->
            if (v.width > 0 && v.height > 0 && prefs.contains("chip_x_frac") && prefs.contains("chip_y_frac")) {
                val parent = v.parent as? View ?: return@addOnLayoutChangeListener
                if (parent.width > 0 && parent.height > 0 && !dragging) {
                    val (cx, cy) = clampChip(
                        prefs.getFloat("chip_x_frac", 0.7f) * parent.width.toFloat(),
                        prefs.getFloat("chip_y_frac", 0.9f) * parent.height.toFloat(),
                    )
                    if (kotlin.math.abs(v.x - cx) > 2f || kotlin.math.abs(v.y - cy) > 2f) {
                        v.x = cx
                        v.y = cy
                    }
                }
            }
        }
    }

    private fun applyEdgeToEdgeInsets() {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            window.setDecorFitsSystemWindows(false)
            window.attributes = window.attributes.apply {
                layoutInDisplayCutoutMode =
                    WindowManager.LayoutParams.LAYOUT_IN_DISPLAY_CUTOUT_MODE_ALWAYS
            }
        }
        val density = resources.displayMetrics.density
        val basePad = (32 * density).toInt()
        val rootView = surfaceContainer.parent as? View ?: surfaceContainer
        // Full-bleed Wayland wallpaper for the dl compositor; forward cutout/corner safe areas
        // to Rust so only interactive chrome avoids punch-holes without black pillarbox bars.
        surfaceContainer.setOnApplyWindowInsetsListener { v, insets ->
            val (left, top, right, bottom) = safeAreaInsets(insets)
            if (useDlCompositor) {
                v.setPadding(0, 0, 0, 0)
                val notch = topCenterNotchRect(insets, v.width, v.height)
                if (notch != null) {
                    runCatching { NativeBridge.nativeSetNotch(notch[0], notch[1], notch[2], notch[3]) }
                    // Top Bar starts at y=0 and wraps around the punch-hole.
                    runCatching { NativeBridge.nativeSetSafeArea(left, 0, right, bottom) }
                } else {
                    runCatching { NativeBridge.nativeSetNotch(0, 0, 0, 0) }
                    runCatching { NativeBridge.nativeSetSafeArea(left, top, right, bottom) }
                }
            } else {
                v.setPadding(left, top, right, bottom)
            }
            updateImeAccessoryInsets(insets, left, right)
            insets
        }
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            rootView.setWindowInsetsAnimationCallback(
                object : android.view.WindowInsetsAnimation.Callback(DISPATCH_MODE_CONTINUE_ON_SUBTREE) {
                    override fun onProgress(
                        insets: WindowInsets,
                        runningAnimations: MutableList<android.view.WindowInsetsAnimation>,
                    ): WindowInsets {
                        val (left, _, right, _) = safeAreaInsets(insets)
                        updateImeAccessoryInsets(insets, left, right)
                        return insets
                    }

                    override fun onEnd(animation: android.view.WindowInsetsAnimation) {
                        val rootInsets = rootView.rootWindowInsets ?: return
                        val (left, _, right, _) = safeAreaInsets(rootInsets)
                        updateImeAccessoryInsets(rootInsets, left, right)
                    }
                },
            )
        }
        startupOverlay.setOnApplyWindowInsetsListener { v, insets ->
            val (left, top, right, bottom) = systemBarInsets(insets)
            v.setPadding(basePad + left, basePad + top, basePad + right, basePad + bottom)
            insets
        }
        bootOverlay.setOnApplyWindowInsetsListener { v, insets ->
            val (left, top, right, bottom) = systemBarInsets(insets)
            val p = (24 * density).toInt()
            v.setPadding(p + left, p + top, p + right, p + bottom)
            insets
        }
        surfaceContainer.requestApplyInsets()
    }

    private fun updateImeAccessoryInsets(insets: WindowInsets, safeLeft: Int, safeRight: Int) {
        val density = resources.displayMetrics.density
        val visibleRect = android.graphics.Rect()
        window.decorView.getWindowVisibleDisplayFrame(visibleRect)
        val rootHeight = (imeAccessoryBar.parent as? View)?.height?.takeIf { it > 0 }
            ?: window.decorView.height
        val frameIme = (rootHeight - visibleRect.bottom).coerceAtLeast(0)
        val minImePx = (120 * density).toInt()

        val imeBottom = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            val imeVisible = insets.isVisible(WindowInsets.Type.ime())
            val insetIme = insets.getInsets(WindowInsets.Type.ime()).bottom
            val navIgnoring = insets.getInsetsIgnoringVisibility(WindowInsets.Type.navigationBars()).bottom
            if (imeVisible || insetIme > minImePx || frameIme > minImePx) {
                val base = maxOf(insetIme, if (frameIme > minImePx) frameIme else 0)
                // Some OEM keyboards omit the navigation/gesture bar or suggestion strip from Type.ime().
                if (base > 0) base + navIgnoring.coerceAtMost((12 * density).toInt()) else 0
            } else {
                0
            }
        } else {
            @Suppress("DEPRECATION")
            val raw = maxOf(insets.systemWindowInsetBottom, frameIme)
            if (raw > minImePx) raw else 0
        }
        // Extra clearance accounting for keyboard rounded top corners & floating toolbar strips.
        val barLift = if (imeBottom > 0) imeBottom + (4 * density).toInt() else 0
        val showBar = sessionActive && barLift > 0
        softKeyboardVisible = barLift > 0
        if (showBar) {
            val lp = imeAccessoryBar.layoutParams as? FrameLayout.LayoutParams
            if (lp != null) {
                val sb = systemBarInsets(insets)
                val targetLeft = maxOf(safeLeft, sb[0])
                val targetRight = maxOf(safeRight, sb[2])
                if (lp.bottomMargin != barLift || lp.leftMargin != targetLeft || lp.rightMargin != targetRight) {
                    lp.bottomMargin = barLift
                    lp.leftMargin = targetLeft
                    lp.rightMargin = targetRight
                    imeAccessoryBar.layoutParams = lp
                    imeAccessoryBar.requestLayout()
                }
            }
            imeAccessoryBar.translationY = 0f
            if (imeAccessoryBar.visibility != View.VISIBLE) {
                imeAccessoryBar.visibility = View.VISIBLE
            }
            if (floatingChip.visibility == View.VISIBLE) {
                floatingChip.visibility = View.GONE
            }
        } else {
            if (imeAccessoryBar.visibility == View.VISIBLE) {
                imeAccessoryBar.releaseAll()
                imeAccessoryBar.visibility = View.GONE
            }
            if (sessionActive && floatingChip.visibility != View.VISIBLE) {
                floatingChip.visibility = View.VISIBLE
            }
        }
    }

    /** Finds a top-edge punch-hole cutout rect so the Top Bar flanks it symmetrically. */
    private fun topCenterNotchRect(insets: WindowInsets, viewW: Int, viewH: Int): IntArray? {
        val cutout = insets.displayCutout ?: return null
        val w = if (viewW > 0) viewW else resources.displayMetrics.widthPixels
        val h = if (viewH > 0) viewH else resources.displayMetrics.heightPixels
        val maxTop = (48 * resources.displayMetrics.density).toInt()
        for (r in cutout.boundingRects) {
            if (r.width() > 0 && r.height() > 0 && r.top <= maxTop && r.bottom <= h / 6) {
                if (r.left > w / 8 && r.right < (w * 7) / 8) {
                    return intArrayOf(r.left, r.top, r.right, r.bottom)
                }
            }
        }
        return null
    }

    /** Hardware cutout + rounded-corner safe area (active even when system bars are hidden). */
    private fun safeAreaInsets(insets: WindowInsets): IntArray {
        var left = 0
        var top = 0
        var right = 0
        var bottom = 0
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            val cutout = insets.getInsets(WindowInsets.Type.displayCutout())
            left = cutout.left
            top = cutout.top
            right = cutout.right
            bottom = cutout.bottom
        } else {
            val cutout = insets.displayCutout
            if (cutout != null) {
                left = cutout.safeInsetLeft
                top = cutout.safeInsetTop
                right = cutout.safeInsetRight
                bottom = cutout.safeInsetBottom
            }
        }
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
            val tl = insets.getRoundedCorner(RoundedCorner.POSITION_TOP_LEFT)?.radius ?: 0
            val tr = insets.getRoundedCorner(RoundedCorner.POSITION_TOP_RIGHT)?.radius ?: 0
            val bl = insets.getRoundedCorner(RoundedCorner.POSITION_BOTTOM_LEFT)?.radius ?: 0
            val br = insets.getRoundedCorner(RoundedCorner.POSITION_BOTTOM_RIGHT)?.radius ?: 0
            val topCorner = maxOf(tl, tr)
            val botCorner = maxOf(bl, br)
            val isLandscape = resources.displayMetrics.widthPixels > resources.displayMetrics.heightPixels
            if (isLandscape) {
                left = maxOf(left, maxOf(tl, bl))
                right = maxOf(right, maxOf(tr, br))
            } else {
                top = maxOf(top, topCorner)
                bottom = maxOf(bottom, botCorner)
            }
        }
        return intArrayOf(left, top, right, bottom)
    }

    private fun systemBarInsets(insets: WindowInsets): IntArray {
        return if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            val sb = insets.getInsets(WindowInsets.Type.systemBars() or WindowInsets.Type.displayCutout())
            intArrayOf(sb.left, sb.top, sb.right, sb.bottom)
        } else {
            @Suppress("DEPRECATION")
            intArrayOf(
                insets.systemWindowInsetLeft,
                insets.systemWindowInsetTop,
                insets.systemWindowInsetRight,
                insets.systemWindowInsetBottom,
            )
        }
    }

    /** Reset deduplication caches and re-seed the guest whenever a new native compositor starts. */
    private fun ensureClipboardSessionSynced() {
        val seq = DesktopService.hostSessionSeq
        if (seq != 0L && seq != syncedHostSessionSeq) {
            syncedHostSessionSeq = seq
            lastPushedClip = ""
            lastPulledClip = ""
            pushAndroidClipboardToGuest(showToast = false)
        }
    }

    private fun pushAndroidClipboardToGuest(showToast: Boolean) {
        val cm = getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
        val text = cm.primaryClip?.getItemAt(0)?.coerceToText(this)?.toString().orEmpty()
        if (text.isEmpty()) {
            if (showToast) Toast.makeText(this, "Android clipboard is empty", Toast.LENGTH_SHORT).show()
            return
        }
        if (text == lastPulledClip && !showToast) return
        if (text != lastPushedClip || showToast) {
            lastPushedClip = text
            runCatching { NativeBridge.nativeSetClipboard(text) }
            if (showToast) Toast.makeText(this, "Clipboard sent to Linux", Toast.LENGTH_SHORT).show()
        }
    }

    private fun pullGuestClipboardToAndroid(showToast: Boolean) {
        val text = runCatching { NativeBridge.nativeTakeGuestClipboard() }.getOrDefault("")
        if (text.isEmpty()) {
            if (showToast) Toast.makeText(this, "No new Linux clipboard text", Toast.LENGTH_SHORT).show()
            return
        }
        if (text == lastPushedClip && !showToast) return
        lastPulledClip = text
        val cm = getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
        cm.setPrimaryClip(ClipData.newPlainText("DroidLinux", text))
        if (showToast) Toast.makeText(this, "Copied Linux clipboard to Android", Toast.LENGTH_SHORT).show()
    }

    private fun preloadWallpapers() {
        io.execute {
            for ((dark, asset) in listOf(true to "dl/wallpaper_dark.jpg", false to "dl/wallpaper_light.jpg")) {
                runCatching {
                    assets.open(asset).use { stream ->
                        val opts = android.graphics.BitmapFactory.Options().apply {
                            inPreferredConfig = android.graphics.Bitmap.Config.ARGB_8888
                        }
                        val raw = android.graphics.BitmapFactory.decodeStream(stream, null, opts) ?: return@use
                        val maxDim = 1280
                        val bmp = if (raw.width > maxDim || raw.height > maxDim) {
                            val scale = maxDim.toFloat() / maxOf(raw.width, raw.height).toFloat()
                            val tw = (raw.width * scale).toInt().coerceAtLeast(1)
                            val th = (raw.height * scale).toInt().coerceAtLeast(1)
                            android.graphics.Bitmap.createScaledBitmap(raw, tw, th, true).also {
                                if (it !== raw) raw.recycle()
                            }
                        } else {
                            raw
                        }
                        val buf = java.nio.ByteBuffer.allocateDirect(bmp.byteCount)
                        bmp.copyPixelsToBuffer(buf)
                        val bytes = ByteArray(bmp.width * bmp.height * 4)
                        buf.rewind()
                        buf.get(bytes)
                        val w = bmp.width
                        val h = bmp.height
                        bmp.recycle()
                        NativeBridge.nativeSetWallpaper(dark, w, h, bytes)
                    }
                }
            }
        }
    }

    private fun syncClipboardToGuest() {
        val cm = getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
        cm.addPrimaryClipChangedListener {
            pushAndroidClipboardToGuest(showToast = false)
        }
    }

    companion object {
        private const val REQ_IMPORT_TARBALL = 2001
        private const val REQ_PICK_SAF = 2002
        private const val REQ_IMPORT_FILE = 2003
        private const val REQ_EXPORT_FILE = 2004
        private const val KEY_OUT_W = "output_w"
        private const val KEY_OUT_H = "output_h"
        private const val KEY_REFRESH_MODE = "refresh_mode"
        private const val REFRESH_ADAPTIVE = "adaptive"
        private const val REFRESH_60 = "60"
        private const val REFRESH_MAX = "max"
    }
}
