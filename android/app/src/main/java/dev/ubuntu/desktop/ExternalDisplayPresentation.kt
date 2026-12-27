package dev.ubuntu.desktop

import android.app.Presentation
import android.content.Context
import android.os.Bundle
import android.util.DisplayMetrics
import android.view.Display
import android.view.SurfaceHolder
import android.view.SurfaceView
import android.view.WindowManager

/**
 * Phase 5 external USB-C/HDMI DroidLinux Desktop Mode using Android's `Presentation` API.
 * Moves the desktop `SurfaceView` to the external display at its native 1080p/4K mode
 * while `DesktopActivity` turns the phone touchscreen into a multi-touch trackpad.
 */
class ExternalDisplayPresentation(
    outerContext: Context,
    display: Display,
    private val inputHandler: InputHandler,
) : Presentation(outerContext, display), SurfaceHolder.Callback {

    private lateinit var surfaceView: SurfaceView

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        window?.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        surfaceView = SurfaceView(context)
        setContentView(surfaceView)
        surfaceView.holder.addCallback(this)

        val metrics = DisplayMetrics()
        @Suppress("DEPRECATION")
        display.getRealMetrics(metrics)
        val refresh = display.refreshRate.toInt().coerceAtLeast(30)
        inputHandler.setOutputBounds(metrics.widthPixels, metrics.heightPixels)
        NativeBridge.nativeUpdateOutput(metrics.widthPixels, metrics.heightPixels, refresh)
    }

    override fun surfaceCreated(holder: SurfaceHolder) {
        NativeBridge.nativeAttachSurface(holder.surface)
    }

    override fun surfaceChanged(holder: SurfaceHolder, format: Int, width: Int, height: Int) {
        val refresh = display.refreshRate.toInt().coerceAtLeast(30)
        inputHandler.setOutputBounds(width, height)
        NativeBridge.nativeUpdateOutput(width, height, refresh)
    }

    override fun surfaceDestroyed(holder: SurfaceHolder) {
        NativeBridge.nativeDetachSurface()
    }
}
