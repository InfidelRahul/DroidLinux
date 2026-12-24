package dev.ubuntu.desktop

import android.content.Context
import android.net.Uri
import android.system.Os
import java.io.File
import java.io.FileOutputStream
import java.util.concurrent.atomic.AtomicBoolean

/**
 * Manages DroidLinux app-private directories:
 *  - `files/lower/` (read-only Ubuntu 26.04.1 LTS base)
 *  - `files/profiles/<name>/upper/` (2-layer OverlayFS writable diff)
 *  - `files/run/` (`0700`: wayland-0, aaudio.sock, vaapi.sock, shm/, user-1000/)
 *  - `files/fakeroot.bin` (persisted fakeroot-shm metadata)
 *  - Scoped SAF `~/Android` folder URI preference
 */
class RootfsManager(private val context: Context) {
    val baseDir: File = context.filesDir
    val lowerDir: File = File(baseDir, "lower")
    val profilesDir: File = File(baseDir, "profiles")
    val runDir: File = File(baseDir, "run")
    val fakerootFile: File = File(baseDir, "fakeroot.bin")
    private val prefs = context.getSharedPreferences("droidlinux", Context.MODE_PRIVATE)

    fun activeProfileName(): String = prefs.getString(KEY_PROFILE, "default") ?: "default"

    fun activeUpperDir(): File = File(profilesDir, "${activeProfileName()}/upper")

    fun ensureRuntimeDirs() {
        runDir.mkdirs()
        File(runDir, "shm").mkdirs()
        val xdg = File(runDir, "user-1000")
        xdg.mkdirs()
        lowerDir.mkdirs()
        activeUpperDir().mkdirs()
        runCatching { Os.chmod(runDir.absolutePath, 0x1c0) } // 0700
        runCatching { Os.chmod(xdg.absolutePath, 0x1c0) }    // 0700
    }

    fun isRootfsReady(): Boolean = listOf(
        File(lowerDir, "bin/bash"),
        File(lowerDir, "usr/bin/bash"),
        File(lowerDir, "bin/sh"),
        File(lowerDir, "usr/bin/sh"),
    ).any { it.exists() }

    fun savedAndroidFolderUri(): String? = prefs.getString(KEY_SAF_URI, null)

    fun saveAndroidFolderUri(uri: Uri) {
        prefs.edit().putString(KEY_SAF_URI, uri.toString()).apply()
    }

    fun savedAndroidFolderPath(): String {
        return File(baseDir, "shared-android").apply { mkdirs() }.absolutePath
    }

    /**
     * Atomically reset the active OverlayFS upper layer (< 2s UX; old dir reaped asynchronously).
     */
    fun resetActiveProfile(): Boolean {
        val upper = activeUpperDir()
        return runCatching { NativeBridge.nativeResetOverlay(upper.absolutePath) }
            .getOrElse {
                upper.deleteRecursively()
                upper.mkdirs()
            }
    }

    /**
     * Stream-extract a user-supplied Ubuntu 26.04.1 LTS archive (`.tar`, `.tar.gz`, `.tar.xz`)
     * completely in-process inside `libdesktop_host.so` (pure Rust `lzma-rust2`/`flate2`/`tar`),
     * avoiding Android's `tar: exec xz: Permission denied` SELinux restriction.
     */
    fun importRootfsTarball(
        uri: Uri,
        onStatus: (String) -> Unit,
        onProgress: (String) -> Unit,
    ): Result<Unit> = runCatching {
        ensureRuntimeDirs()
        // Stage inside filesDir rather than cacheDir to avoid small ROM cache quotas.
        val stagedArchive = File(baseDir, "import-rootfs.archive.tmp")
        val progressFile = File(runDir, "extract_progress.txt").apply { delete() }

        try {
            onStatus("Copying archive…")
            var copiedBytes = 0L
            var lastUiMs = 0L
            context.contentResolver.openInputStream(uri)?.use { input ->
                FileOutputStream(stagedArchive).use { output ->
                    val buf = ByteArray(128 * 1024)
                    while (true) {
                        val n = input.read(buf)
                        if (n <= 0) break
                        output.write(buf, 0, n)
                        copiedBytes += n
                        val now = System.currentTimeMillis()
                        if (now - lastUiMs > 200L) {
                            lastUiMs = now
                            onProgress("Copied ${copiedBytes / (1024 * 1024)} MB")
                        }
                    }
                }
            } ?: error("Cannot open selected archive")

            onStatus("Extracting rootfs…")
            val polling = AtomicBoolean(true)
            val poller = Thread {
                while (polling.get()) {
                    if (progressFile.exists()) {
                        val raw = runCatching { progressFile.readText().trim() }.getOrDefault("")
                        val parts = raw.split('|')
                        if (parts.size == 2) {
                            onProgress("${parts[0]} files · ${parts[1]} MB")
                        }
                    }
                    runCatching { Thread.sleep(250L) }
                }
            }.apply { start() }

            val errMsg = try {
                NativeBridge.nativeExtractRootfs(
                    stagedArchive.absolutePath,
                    lowerDir.absolutePath,
                    progressFile.absolutePath,
                )
            } finally {
                polling.set(false)
                poller.join(1000L)
            }

            if (errMsg.isNotEmpty()) {
                error(errMsg)
            }

            onStatus("Configuring guest environment…")
            applyMinimalGuestPrep()
            onProgress("Done")
        } finally {
            stagedArchive.delete()
            progressFile.delete()
        }
    }

    /** Ensures required DroidLinux runtime dirs, DNS fallback, nosnap pin, and GNOME launcher exist. */
    private fun applyMinimalGuestPrep() {
        listOf(
            "proc",
            "sys",
            "dev/shm",
            "run/dbus",
            "run/android-bridge",
            "run/user/1000",
            "tmp",
            "home/ubuntu/Android",
            "etc/apt/preferences.d",
            "usr/local/bin",
        ).forEach { File(lowerDir, it).mkdirs() }

        val nosnap = File(lowerDir, "etc/apt/preferences.d/nosnap.pref")
        if (!nosnap.exists()) {
            nosnap.writeText("Package: snapd\nPin: release a=*\nPin-Priority: -10\n")
        }
        val resolv = File(lowerDir, "etc/resolv.conf")
        if (!resolv.exists()) {
            resolv.writeText("# Generated by DroidLinux\nnameserver 8.8.8.8\nnameserver 1.1.1.1\n")
        }
        val launcher = File(lowerDir, "usr/local/bin/droidlinux-gnome-session")
        if (!launcher.exists()) {
            launcher.writeText(
                "#!/usr/bin/env bash\n" +
                    "set -euo pipefail\n" +
                    "export XDG_RUNTIME_DIR=\"\${XDG_RUNTIME_DIR:-/run/user/1000}\"\n" +
                    "export WAYLAND_DISPLAY=\"\${WAYLAND_DISPLAY:-/run/android-bridge/wayland-0}\"\n" +
                    "export DBUS_SYSTEM_BUS_ADDRESS=\"\${DBUS_SYSTEM_BUS_ADDRESS:-unix:path=/run/dbus/system_bus_socket}\"\n" +
                    "mkdir -p \"\$XDG_RUNTIME_DIR\"\n" +
                    "chmod 0700 \"\$XDG_RUNTIME_DIR\"\n" +
                    "exec dbus-run-session -- gnome-shell --nested --wayland\n",
            )
            runCatching { Os.chmod(launcher.absolutePath, 0x1ed) } // 0755
        }
    }

    companion object {
        private const val KEY_PROFILE = "active_profile"
        private const val KEY_SAF_URI = "saf_android_uri"
    }
}
