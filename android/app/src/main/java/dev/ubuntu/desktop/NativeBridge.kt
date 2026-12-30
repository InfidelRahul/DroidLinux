package dev.ubuntu.desktop

import android.view.Surface

/**
 * JNI interface to `crates/android-jni` (`libdesktop_host.so`).
 * Method names and signatures must stay strictly aligned with the Rust exports.
 */
object NativeBridge {
    init {
        System.loadLibrary("desktop_host")
    }

    external fun nativeStartHost(
        runDir: String,
        width: Int,
        height: Int,
        refreshHz: Int,
        seamless: Boolean,
    ): Boolean

    external fun nativeStopHost()

    external fun nativeAttachSurface(surface: Surface)

    external fun nativeDetachSurface()

    external fun nativeUpdateOutput(width: Int, height: Int, refreshHz: Int)

    external fun nativeSetSafeArea(left: Int, top: Int, right: Int, bottom: Int)

    external fun nativeSetNotch(left: Int, top: Int, right: Int, bottom: Int)

    external fun nativeVsync(frameTimeMs: Long)

    external fun nativeVsyncNs(frameTimeNs: Long)

    external fun nativeGetGpuDiagnostics(): String

    external fun nativeIsDlCompositor(): Boolean

    external fun nativePointerMotion(x: Double, y: Double)

    external fun nativePointerButton(button: Int, pressed: Boolean)

    external fun nativePointerAxis(vertical: Double, horizontal: Double)

    external fun nativePointerAxisEx(
        vertical: Double,
        horizontal: Double,
        source: Int,
        discreteV: Int,
        discreteH: Int,
    )

    external fun nativePointerAxisStop(vertical: Boolean, horizontal: Boolean)

    external fun nativeKey(keycode: Int, pressed: Boolean)

    external fun nativeTouch(id: Int, action: Int, x: Double, y: Double)

    external fun nativeSetClipboard(text: String)

    external fun nativeSetWallpaper(dark: Boolean, width: Int, height: Int, rgba: ByteArray)

    external fun nativeTakeGuestClipboard(): String

    external fun nativeCommitText(text: String)

    external fun nativeResetOverlay(upperDir: String): Boolean

    /**
     * Pure-Rust in-process extractor for `.tar`, `.tar.gz`, and `.tar.xz`.
     * Returns `""` on success, or a descriptive error message on failure.
     */
    external fun nativeExtractRootfs(
        archivePath: String,
        destDir: String,
        progressPath: String,
    ): String

    external fun nativeGetFrameCount(): Long

    external fun nativeGetClientCount(): Long

    external fun nativeGetA11yGeneration(): Long

    external fun nativeGetA11yNodes(): String

    external fun nativePerformA11yAction(nodeId: Long, action: Int, text: String?): Boolean
}
