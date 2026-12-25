package dev.ubuntu.desktop

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Intent
import android.hardware.display.DisplayManager
import android.os.Build
import android.os.IBinder
import android.util.DisplayMetrics
import android.util.Log
import android.view.Display
import android.view.WindowManager
import java.io.File
import java.io.FileOutputStream
import java.util.concurrent.Executors

/**
 * Persistent Foreground Service supervising DroidLinux's native runtime processes:
 *  - `wayland-bridge` + `aaudio.sock` + `vaapi.sock` (hosted via `NativeBridge`)
 *  - `liblogindshim.so` (`org.freedesktop.login1`)
 *  - `libgpuhost.so` (Vulkan Venus/PanVK proxy & GPU selector)
 *  - `libubuntushim.so` (`--clean-env --trace-exec`, nested `gnome-shell --devkit/--nested --wayland`)
 *
 * Streams all stdout/stderr into `files/run/session.log` so boot issues are immediately visible.
 */
class DesktopService : Service() {
    private val executor = Executors.newSingleThreadExecutor()
    private val childProcs = mutableListOf<Process>()
    private val logLock = Any()
    private lateinit var rootfs: RootfsManager
    @Volatile
    private var running = false

    override fun onCreate() {
        super.onCreate()
        rootfs = RootfsManager(this)
        createNotificationChannel()
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        when (intent?.action) {
            ACTION_SHUTDOWN -> {
                stopDesktop()
                stopSelf()
                return START_NOT_STICKY
            }
            ACTION_START -> {
                val (fallbackW, fallbackH, fallbackHz) = resolveActiveDisplayMode()
                val width = intent.getIntExtra(EXTRA_WIDTH, 0).takeIf { it > 0 } ?: fallbackW
                val height = intent.getIntExtra(EXTRA_HEIGHT, 0).takeIf { it > 0 } ?: fallbackH
                val refresh = intent.getIntExtra(EXTRA_REFRESH_HZ, 0).takeIf { it > 0 } ?: fallbackHz
                val seamless = intent.getBooleanExtra(EXTRA_SEAMLESS, false)
                val appCmd = intent.getStringExtra(EXTRA_APP_CMD)
                startForeground(NOTIFICATION_ID, buildNotification("Starting Ubuntu 26.04.1 LTS…"))
                startDesktop(width, height, refresh, seamless, appCmd)
            }
        }
        return START_STICKY
    }

    override fun onDestroy() {
        stopDesktop()
        executor.shutdownNow()
        super.onDestroy()
    }

    override fun onBind(intent: Intent?): IBinder? = null

    private fun appendLog(line: String) {
        val raw = line.trimEnd()
        if (raw.isEmpty()) return
        synchronized(logLock) {
            runCatching {
                FileOutputStream(File(rootfs.runDir, "session-raw.log"), true).use {
                    it.write("$raw\n".toByteArray())
                }
            }
            val compact = categorizeAndFilter(raw) ?: return
            Log.i(TAG, compact)
            runCatching {
                FileOutputStream(rootfs.sessionLogFile, true).use {
                    it.write("$compact\n".toByteArray())
                }
            }
        }
    }

    private fun categorizeAndFilter(line: String): String? {
        if (line.startsWith("[ubuntushim] [ubuntushim exec ok]") ||
            line.startsWith("[ubuntushim] [ubuntushim exec err=") ||
            line.startsWith("[ubuntushim] [sys nr=") ||
            line.startsWith("[ubuntushim]   openat:") ||
            line.contains("mod.rt") ||
            line.contains("Activating service name=") ||
            line.contains("Successfully activated service") ||
            line.contains("org.gnome.DisplayManager") ||
            line.contains("org.freedesktop.PolicyKit1") ||
            line.contains("org.freedesktop.GeoClue2") ||
            line.contains("libvulkan_powervr_mesa.so") ||
            line.contains("pvr_instance.c") ||
            line.contains("snapd: No such file") ||
            line.contains("api.libcamera.enum.manager") ||
            line.contains("PipeWire's libcamera") ||
            line.contains("BlueZ system service") ||
            line.contains("percentage from UPower") ||
            line.contains("libwireplumber-module-logind") ||
            line.contains("monitor.bluez.seat-monitoring") ||
            line.contains("Failed to initialize launch environment") ||
            line.contains("Unknown experimental feature")
        ) {
            return null
        }

        val (cat, body) = when {
            line.startsWith("[service] ") -> "SERVICE" to line.removePrefix("[service] ")
            line.startsWith("[pkg-setup] ") -> "PACKAGES" to line.removePrefix("[pkg-setup] ").removePrefix("[packages] ")
            line.startsWith("[gpu-host] ") -> "GPU" to line.removePrefix("[gpu-host] ").removePrefix("gpu-host: ")
            line.startsWith("[logind-shim] ") -> "LOGIND" to line.removePrefix("[logind-shim] ").removePrefix("logind-shim: ")
            line.startsWith("[wayland] ") -> "WAYLAND" to line.removePrefix("[wayland] ")
            line.startsWith("[ubuntushim] ") -> "DESKTOP" to line.removePrefix("[ubuntushim] ").removePrefix("[session] ")
            else -> "DESKTOP" to line
        }

        val severity = when {
            body.contains("ERROR", ignoreCase = true) ||
                body.contains("Segmentation fault") ||
                body.contains("CRITICAL") ||
                body.contains("fatal", ignoreCase = true) ||
                body.contains("panic", ignoreCase = true) ||
                (body.contains("exited with code=") && !body.endsWith("code=0")) -> "ERROR"
            body.contains("WARNING", ignoreCase = true) ||
                body.contains(" WARN ") ||
                body.contains("This may indicate") -> "WARN"
            else -> cat
        }
        return if (severity != cat) "[$severity][$cat] $body" else "[$cat] $body"
    }

    private fun resolveActiveDisplayMode(): Triple<Int, Int, Int> {
        val wm = getSystemService(WindowManager::class.java)
        val dm = getSystemService(DisplayManager::class.java)
        val defaultDisplay = dm?.getDisplay(Display.DEFAULT_DISPLAY)
        val (w, h) = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R && wm != null) {
            runCatching {
                val bounds = wm.currentWindowMetrics.bounds
                bounds.width().coerceAtLeast(320) to bounds.height().coerceAtLeast(240)
            }.getOrElse {
                if (defaultDisplay != null) {
                    val metrics = DisplayMetrics()
                    @Suppress("DEPRECATION")
                    defaultDisplay.getRealMetrics(metrics)
                    metrics.widthPixels.coerceAtLeast(320) to metrics.heightPixels.coerceAtLeast(240)
                } else {
                    val metrics = resources.displayMetrics
                    metrics.widthPixels.coerceAtLeast(320) to metrics.heightPixels.coerceAtLeast(240)
                }
            }
        } else if (defaultDisplay != null) {
            val metrics = DisplayMetrics()
            @Suppress("DEPRECATION")
            defaultDisplay.getRealMetrics(metrics)
            metrics.widthPixels.coerceAtLeast(320) to metrics.heightPixels.coerceAtLeast(240)
        } else {
            val metrics = resources.displayMetrics
            metrics.widthPixels.coerceAtLeast(320) to metrics.heightPixels.coerceAtLeast(240)
        }
        val hz = kotlin.math.round(defaultDisplay?.refreshRate ?: 60f).toInt().coerceIn(30, 240)
        return Triple(w, h, hz)
    }

    private fun startDesktop(
        width: Int,
        height: Int,
        refreshHz: Int,
        seamless: Boolean,
        appCmd: String?,
    ) {
        if (running) return
        running = true
        executor.execute {
            rootfs.ensureRuntimeDirs()
            rootfs.sessionLogFile.writeText("")
            File(rootfs.runDir, "session-raw.log").writeText("")
            appendLog("[service] DroidLinux session starting (${width}x${height} @ ${refreshHz}Hz, seamless=$seamless)")
            rootfs.applyMinimalGuestPrep(width, height)

            val nativeDir = File(applicationInfo.nativeLibraryDir)
            val runDir = rootfs.runDir.absolutePath
            val powerMarker = File(rootfs.runDir, "power_action").apply { delete() }
            val systemBusSock = File(rootfs.runDir, "system_bus_socket").apply { delete() }
            val waylandTrace = File(rootfs.runDir, "wayland.log").apply { delete() }

            // 1. Start in-process Wayland compositor + AAudio + VA-API bridges
            val hostOk = runCatching {
                NativeBridge.nativeStartHost(runDir, width, height, refreshHz, seamless)
            }.getOrDefault(false)
            if (!hostOk) {
                appendLog("[service] ERROR: NativeBridge.nativeStartHost failed")
                running = false
                return@execute
            }
            appendLog("[service] Wayland compositor listening at $runDir/wayland-0")

            // 2. Launch gpu-host proxy if staged
            val gpuBin = File(nativeDir, "libgpuhost.so")
            if (gpuBin.exists()) {
                spawn("gpu-host", listOf(gpuBin.absolutePath, "--run-dir", runDir))
            }

            // 3. Launch Ubuntu guest inside ubuntushim with clean Linux env & exec trace
            val shimBin = File(nativeDir, "libubuntushim.so")
            val bashExists = File(rootfs.lowerDir, "bin/bash").exists() ||
                File(rootfs.lowerDir, "usr/bin/bash").exists()
            val guestCmd = if (seamless && !appCmd.isNullOrBlank()) {
                listOf("/bin/bash", "-lc", appCmd)
            } else if (bashExists) {
                listOf("/bin/bash", "/usr/local/bin/droidlinux-gnome-session")
            } else {
                listOf("/bin/sh", "/usr/local/bin/droidlinux-gnome-session")
            }

            if (shimBin.exists() && rootfs.isRootfsReady()) {
                // Pre-flight check & install missing Ubuntu packages (e.g. mutter-dev-bin, dbus-x11)
                // as virtual root before launching the non-root GNOME session.
                val pkgScript = File(rootfs.lowerDir, "usr/local/bin/droidlinux-check-packages")
                if (!seamless && pkgScript.exists()) {
                    appendLog("[service] Checking required Ubuntu packages…")
                    val pkgCmd = listOf(
                        shimBin.absolutePath,
                        "--root",
                        "--overlay-lower", rootfs.lowerDir.absolutePath,
                        "--overlay-upper", rootfs.activeUpperDir().absolutePath,
                        "--run-dir", runDir,
                        "--android-dir", rootfs.savedAndroidFolderPath(),
                        "--fakeroot-file", rootfs.fakerootFile.absolutePath,
                        "--clean-env",
                        "--sync-dns",
                        "--",
                        "/bin/bash",
                        "/usr/local/bin/droidlinux-check-packages",
                    )
                    val pkgRc = runBlockingProcess("pkg-setup", pkgCmd)
                    if (!running) return@execute
                    if (pkgRc != 0) {
                        appendLog("[service] WARNING: droidlinux-check-packages exited with code=$pkgRc")
                    }
                }

                val cmd = buildList {
                    add(shimBin.absolutePath)
                    add("--overlay-lower"); add(rootfs.lowerDir.absolutePath)
                    add("--overlay-upper"); add(rootfs.activeUpperDir().absolutePath)
                    add("--run-dir"); add(runDir)
                    add("--android-dir"); add(rootfs.savedAndroidFolderPath())
                    add("--fakeroot-file"); add(rootfs.fakerootFile.absolutePath)
                    add("--clean-env")
                    add("--sync-dns")
                    add("--")
                    addAll(guestCmd)
                }
                appendLog("[service] Spawning guest: ${guestCmd.joinToString(" ")}")
                spawn("ubuntushim", cmd, trackExit = true)
            } else {
                appendLog("[service] ERROR: missing libubuntushim.so (${shimBin.exists()}) or rootfs (${rootfs.isRootfsReady()})")
            }

            // 4. Attach logind-shim once guest dbus-daemon creates files/run/system_bus_socket
            // (passing --auth-uid 1000 so SASL EXTERNAL matches ubuntushim's virtual SO_PEERCRED).
            val logindBin = File(nativeDir, "liblogindshim.so")
            if (logindBin.exists()) {
                Thread({
                    var attempts = 0
                    while (running && attempts < 200) {
                        if (systemBusSock.exists()) {
                            runCatching { Thread.sleep(100) }
                            if (!running) return@Thread
                            appendLog("[service] Attaching logind-shim to ${systemBusSock.absolutePath}")
                            spawn(
                                "logind-shim",
                                listOf(
                                    logindBin.absolutePath,
                                    "--bus-socket", systemBusSock.absolutePath,
                                    "--uid", "1000",
                                    "--auth-uid", "1000",
                                    "--user", "ubuntu",
                                    "--shutdown-file", powerMarker.absolutePath,
                                ),
                            )
                            return@Thread
                        }
                        attempts++
                        runCatching { Thread.sleep(100) }
                    }
                    if (running) {
                        appendLog("[service] WARNING: system_bus_socket not found after 20s; starting logind-shim standalone")
                        spawn(
                            "logind-shim",
                            listOf(
                                logindBin.absolutePath,
                                "--listen", File(rootfs.runDir, "logind.sock").absolutePath,
                                "--uid", "1000",
                                "--user", "ubuntu",
                                "--shutdown-file", powerMarker.absolutePath,
                            ),
                        )
                    }
                }, "logind-watcher").start()
            }

            val nm = getSystemService(NotificationManager::class.java)
            nm.notify(
                NOTIFICATION_ID,
                buildNotification(if (seamless) "Ubuntu Seamless Mode running" else "Ubuntu GNOME Desktop running"),
            )

            var loggedClient = false
            var loggedFrame = false
            var waylandLinesSeen = 0
            while (running) {
                if (waylandTrace.exists()) {
                    val wlLines = runCatching { waylandTrace.readLines() }.getOrDefault(emptyList())
                    if (wlLines.size > waylandLinesSeen) {
                        wlLines.drop(waylandLinesSeen).forEach { appendLog("[wayland] $it") }
                        waylandLinesSeen = wlLines.size
                    }
                }
                if (!loggedClient) {
                    val c = runCatching { NativeBridge.nativeGetClientCount() }.getOrDefault(0L)
                    if (c > 0L) {
                        loggedClient = true
                        appendLog("[service] Wayland client connected (clients=$c)")
                    }
                }
                if (!loggedFrame) {
                    val f = runCatching { NativeBridge.nativeGetFrameCount() }.getOrDefault(0L)
                    if (f > 0L) {
                        loggedFrame = true
                        appendLog("[service] First Wayland frame committed (frames=$f)")
                    }
                }
                if (powerMarker.exists()) {
                    val action = powerMarker.readText().trim()
                    appendLog("[service] Power action from logind-shim: $action")
                    stopDesktop()
                    stopSelf()
                    break
                }
                runCatching { Thread.sleep(500) }
            }
        }
    }

    private fun runBlockingProcess(tag: String, cmd: List<String>): Int {
        return runCatching {
            val pb = ProcessBuilder(cmd).redirectErrorStream(true)
            val proc = pb.start()
            synchronized(childProcs) { childProcs.add(proc) }
            try {
                proc.inputStream.bufferedReader().forEachLine { appendLog("[$tag] $it") }
                proc.waitFor()
            } finally {
                synchronized(childProcs) { childProcs.remove(proc) }
            }
        }.onFailure { appendLog("[$tag] ERROR failed to spawn: ${it.message}") }
            .getOrDefault(-1)
    }

    private fun spawn(tag: String, cmd: List<String>, trackExit: Boolean = false) {
        if (!running) return
        runCatching {
            val pb = ProcessBuilder(cmd).redirectErrorStream(true)
            pb.environment()["WAYLAND_DISPLAY"] = "/run/android-bridge/wayland-0"
            pb.environment()["XDG_RUNTIME_DIR"] = "/run/user/1000"
            pb.environment()["DROIDLINUX_ROOTFS"] = rootfs.lowerDir.absolutePath
            pb.environment()["DROIDLINUX_RUN_DIR"] = rootfs.runDir.absolutePath
            pb.environment()["DROIDLINUX_UID"] = "1000"
            pb.environment()["DROIDLINUX_GID"] = "1000"
            val proc = pb.start()
            synchronized(childProcs) { childProcs.add(proc) }
            Thread {
                proc.inputStream.bufferedReader().forEachLine { appendLog("[$tag] $it") }
                if (trackExit) {
                    val code = runCatching { proc.waitFor() }.getOrDefault(-1)
                    appendLog("[$tag] exited with code=$code")
                }
            }.start()
        }.onFailure { appendLog("[$tag] ERROR failed to spawn: ${it.message}") }
    }

    private fun stopDesktop() {
        running = false
        synchronized(childProcs) {
            childProcs.forEach { runCatching { it.destroy() } }
            childProcs.clear()
        }
        runCatching { File(rootfs.runDir, "system_bus_socket").delete() }
        runCatching { NativeBridge.nativeStopHost() }
    }

    private fun createNotificationChannel() {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            val ch = NotificationChannel(
                CHANNEL_ID,
                "DroidLinux Desktop Session",
                NotificationManager.IMPORTANCE_LOW,
            )
            getSystemService(NotificationManager::class.java).createNotificationChannel(ch)
        }
    }

    private fun buildNotification(status: String): Notification {
        val openIntent = Intent(this, DesktopActivity::class.java)
        val openPending = PendingIntent.getActivity(
            this, 0, openIntent, PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
        )
        val stopIntent = Intent(this, DesktopService::class.java).apply { action = ACTION_SHUTDOWN }
        val stopPending = PendingIntent.getService(
            this, 1, stopIntent, PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
        )
        return Notification.Builder(this, CHANNEL_ID)
            .setContentTitle("DroidLinux")
            .setContentText(status)
            .setSmallIcon(android.R.drawable.sym_def_app_icon)
            .setContentIntent(openPending)
            .addAction(Notification.Action.Builder(null, "Open", openPending).build())
            .addAction(Notification.Action.Builder(null, "Shut Down", stopPending).build())
            .setOngoing(true)
            .build()
    }

    companion object {
        private const val TAG = "DroidLinuxService"
        private const val CHANNEL_ID = "droidlinux_session"
        private const val NOTIFICATION_ID = 1001

        const val ACTION_START = "dev.ubuntu.desktop.action.START"
        const val ACTION_SHUTDOWN = "dev.ubuntu.desktop.action.SHUTDOWN"
        const val EXTRA_WIDTH = "width"
        const val EXTRA_HEIGHT = "height"
        const val EXTRA_REFRESH_HZ = "refresh_hz"
        const val EXTRA_SEAMLESS = "seamless"
        const val EXTRA_APP_CMD = "app_cmd"
    }
}
