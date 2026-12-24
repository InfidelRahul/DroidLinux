package dev.ubuntu.desktop

import android.annotation.SuppressLint
import android.app.Activity
import android.content.ClipboardManager
import android.content.Context
import android.content.Intent
import android.hardware.display.DisplayManager
import android.net.Uri
import android.os.Bundle
import android.os.PowerManager
import android.provider.Settings
import android.view.Display
import android.view.KeyEvent
import android.view.MotionEvent
import android.view.SurfaceHolder
import android.view.SurfaceView
import android.view.View
import android.widget.Button
import android.widget.TextView
import android.widget.Toast
import java.util.concurrent.Executors

/**
 * Main DroidLinux launcher & desktop host activity:
 *  - Hosts nested GNOME Shell (`SurfaceView` + `requestPointerCapture` + hardware keyboard + touch)
 *  - Imports prebuilt Ubuntu 26.04.1 LTS tarball + scoped SAF `~/Android` folder
 *  - Prompts battery optimization exemption for reliable background lifetime
 *  - Supports Phase 4 `< 2s` OverlayFS profile reset & Phase 5 Seamless single-app mode
 *  - Automatically projects onto external USB-C/HDMI displays via `ExternalDisplayPresentation`
 *    while turning the phone screen into a multi-touch trackpad.
 */
class DesktopActivity : Activity(), SurfaceHolder.Callback, DisplayManager.DisplayListener {
    private val io = Executors.newSingleThreadExecutor()
    private val inputHandler = InputHandler()
    private lateinit var rootfs: RootfsManager
    private lateinit var displayManager: DisplayManager
    private lateinit var surfaceView: SurfaceView
    private lateinit var statusText: TextView
    private lateinit var trackpadBanner: TextView
    private var presentation: ExternalDisplayPresentation? = null
    private var seamlessMode = false
    private var trackpadMode = false

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        setContentView(R.layout.activity_desktop)

        rootfs = RootfsManager(this)
        rootfs.ensureRuntimeDirs()
        displayManager = getSystemService(DisplayManager::class.java)

        surfaceView = findViewById(R.id.desktopSurface)
        statusText = findViewById(R.id.statusText)
        trackpadBanner = findViewById(R.id.trackpadBanner)

        surfaceView.holder.addCallback(this)
        surfaceView.setOnCapturedPointerListener { _, event -> inputHandler.onCapturedPointerEvent(event) }
        surfaceView.setOnTouchListener { _, event -> inputHandler.onTouchEvent(event, trackpadMode) }

        findViewById<Button>(R.id.btnStart).setOnClickListener { startDesktopService() }
        findViewById<Button>(R.id.btnImport).setOnClickListener { pickRootfsTarball() }
        findViewById<Button>(R.id.btnSaf).setOnClickListener { pickSafAndroidFolder() }
        findViewById<Button>(R.id.btnCapture).setOnClickListener { surfaceView.requestPointerCapture() }
        findViewById<Button>(R.id.btnSeamless).setOnClickListener {
            seamlessMode = !seamlessMode
            updateStatus("Seamless mode: ${if (seamlessMode) "ON" else "OFF"}")
        }
        findViewById<Button>(R.id.btnReset).setOnClickListener { resetOverlayProfile() }
        findViewById<Button>(R.id.btnProbe).setOnClickListener {
            startActivity(Intent(this, HostProbeActivity::class.java))
        }

        requestBatteryOptimizationExemption()
        syncClipboardToGuest()
        refreshExternalDisplay()
        displayManager.registerDisplayListener(this, null)

        updateStatus(
            if (rootfs.isRootfsReady()) {
                "Rootfs ready (${rootfs.activeProfileName()}). Tap Start GNOME."
            } else {
                "No rootfs imported yet. Tap Import Tarball (Ubuntu 26.04.1 LTS arm64)."
            },
        )
    }

    override fun onDestroy() {
        displayManager.unregisterDisplayListener(this)
        presentation?.dismiss()
        presentation = null
        io.shutdownNow()
        super.onDestroy()
    }

    override fun onKeyDown(keyCode: Int, event: KeyEvent): Boolean =
        if (inputHandler.onKeyEvent(event)) true else super.onKeyDown(keyCode, event)

    override fun onKeyUp(keyCode: Int, event: KeyEvent): Boolean =
        if (inputHandler.onKeyEvent(event)) true else super.onKeyUp(keyCode, event)

    override fun onGenericMotionEvent(event: MotionEvent): Boolean =
        if (inputHandler.onTouchEvent(event, trackpadMode)) true else super.onGenericMotionEvent(event)

    override fun surfaceCreated(holder: SurfaceHolder) {
        if (!trackpadMode) {
            runCatching { NativeBridge.nativeAttachSurface(holder.surface) }
        }
    }

    override fun surfaceChanged(holder: SurfaceHolder, format: Int, width: Int, height: Int) {
        if (!trackpadMode) {
            inputHandler.setOutputBounds(width, height)
            runCatching { NativeBridge.nativeUpdateOutput(width, height, 60) }
        }
    }

    override fun surfaceDestroyed(holder: SurfaceHolder) {
        if (!trackpadMode) {
            runCatching { NativeBridge.nativeDetachSurface() }
        }
    }

    override fun onDisplayAdded(displayId: Int) = refreshExternalDisplay()
    override fun onDisplayRemoved(displayId: Int) = refreshExternalDisplay()
    override fun onDisplayChanged(displayId: Int) = refreshExternalDisplay()

    private fun refreshExternalDisplay() {
        val extDisplay = displayManager
            .getDisplays(DisplayManager.DISPLAY_CATEGORY_PRESENTATION)
            .firstOrNull { it.displayId != Display.DEFAULT_DISPLAY }

        if (extDisplay != null && presentation == null) {
            trackpadMode = true
            trackpadBanner.visibility = View.VISIBLE
            presentation = ExternalDisplayPresentation(this, extDisplay, inputHandler).also { it.show() }
            updateStatus("HDMI Desktop active on ${extDisplay.name} — phone is now a trackpad")
        } else if (extDisplay == null && presentation != null) {
            presentation?.dismiss()
            presentation = null
            trackpadMode = false
            trackpadBanner.visibility = View.GONE
            if (surfaceView.holder.surface.isValid) {
                runCatching { NativeBridge.nativeAttachSurface(surfaceView.holder.surface) }
            }
            updateStatus("Returned to phone display")
        }
    }

    private fun startDesktopService() {
        val intent = Intent(this, DesktopService::class.java).apply {
            action = DesktopService.ACTION_START
            putExtra(DesktopService.EXTRA_WIDTH, surfaceView.width.coerceAtLeast(1280))
            putExtra(DesktopService.EXTRA_HEIGHT, surfaceView.height.coerceAtLeast(720))
            putExtra(DesktopService.EXTRA_REFRESH_HZ, 60)
            putExtra(DesktopService.EXTRA_SEAMLESS, seamlessMode)
        }
        startForegroundService(intent)
        findViewById<View>(R.id.controlPanel).visibility = View.GONE
        updateStatus("Starting DroidLinux desktop...")
    }

    private fun resetOverlayProfile() {
        updateStatus("Resetting OverlayFS upper layer...")
        io.execute {
            val ok = rootfs.resetActiveProfile()
            runOnUiThread {
                Toast.makeText(
                    this,
                    if (ok) "OverlayFS profile reset complete" else "Profile reset failed",
                    Toast.LENGTH_SHORT,
                ).show()
                updateStatus(if (ok) "OverlayFS profile reset cleanly" else "OverlayFS reset failed")
            }
        }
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

    @Deprecated("Using framework Activity result callback to keep zero AndroidX dependencies")
    override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
        super.onActivityResult(requestCode, resultCode, data)
        if (resultCode != RESULT_OK || data?.data == null) return
        val uri: Uri = data.data!!
        when (requestCode) {
            REQ_IMPORT_TARBALL -> {
                io.execute {
                    val res = rootfs.importRootfsTarball(uri) { msg -> updateStatus(msg) }
                    runOnUiThread {
                        if (res.isSuccess) {
                            updateStatus("Ubuntu 26.04.1 LTS imported. Tap Start GNOME.")
                        } else {
                            updateStatus("Import failed: ${res.exceptionOrNull()?.message}")
                        }
                    }
                }
            }
            REQ_PICK_SAF -> {
                contentResolver.takePersistableUriPermission(
                    uri,
                    Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_GRANT_WRITE_URI_PERMISSION,
                )
                rootfs.saveAndroidFolderUri(uri)
                updateStatus("Linked ~/Android SAF folder")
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
        }
    }

    private fun syncClipboardToGuest() {
        val cm = getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
        cm.addPrimaryClipChangedListener {
            val text = cm.primaryClip?.getItemAt(0)?.text?.toString().orEmpty()
            if (text.isNotEmpty()) {
                runCatching { NativeBridge.nativeSetClipboard(text) }
            }
        }
    }

    private fun updateStatus(msg: String) {
        runOnUiThread { statusText.text = msg }
    }

    companion object {
        private const val REQ_IMPORT_TARBALL = 2001
        private const val REQ_PICK_SAF = 2002
    }
}
