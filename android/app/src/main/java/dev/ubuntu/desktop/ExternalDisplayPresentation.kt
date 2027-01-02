package dev.ubuntu.desktop

import android.app.Presentation
import android.content.Context
import android.os.Bundle
import android.util.DisplayMetrics
import android.view.Display
import android.view.SurfaceHolder
import android.view.SurfaceView
import android.view.WindowManager
import kotlin.math.roundToInt

/**
 * External USB-C/HDMI display mode using Android's `Presentation` API.
 * Moves the desktop `SurfaceView` to the external display at its native mode
 * while `DesktopActivity` turns the phone touchscreen into a multi-touch trackpad.
 */
class ExternalDisplayPresentation(
    outerContext: Context,
    display: Display,
    private val inputHandler: InputHandler,
    private val onSurfaceReady: () -> Unit = {},
    private val onSurfaceLost: () -> Unit = {},
) : Presentation(outerContext, display), SurfaceHolder.Callback {

    private lateinit var surfaceView: SurfaceView

    private fun refreshHz(): Int = display.refreshRate.roundToInt().coerceAtLeast(30)

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        window?.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        surfaceView = SurfaceView(context)
        setContentView(surfaceView)
        surfaceView.holder.addCallback(this)

        val metrics = DisplayMetrics()
        @Suppress("DEPRECATION")
        display.getRealMetrics(metrics)
        val hz = refreshHz()
        // Phone cutout/safe-area insets do not apply to an external monitor.
        NativeBridge.nativeSetSafeArea(0, 0, 0, 0)
        NativeBridge.nativeSetNotch(0, 0, 0, 0)
        inputHandler.setOutputBounds(metrics.widthPixels, metrics.heightPixels)
        NativeBridge.nativeUpdateOutput(metrics.widthPixels, metrics.heightPixels, hz)
    }

    override fun surfaceCreated(holder: SurfaceHolder) {
        NativeBridge.nativeAttachSurface(holder.surface)
        onSurfaceReady()
    }

    override fun surfaceChanged(holder: SurfaceHolder, format: Int, width: Int, height: Int) {
        val hz = refreshHz()
        NativeBridge.nativeSetSafeArea(0, 0, 0, 0)
        NativeBridge.nativeSetNotch(0, 0, 0, 0)
        inputHandler.setOutputBounds(width, height)
        NativeBridge.nativeUpdateOutput(width, height, hz)
    }

    override fun surfaceDestroyed(holder: SurfaceHolder) {
        onSurfaceLost()
        NativeBridge.nativeDetachSurface()
    }
}
