package dev.ubuntu.desktop

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Intent
import android.os.Build
import android.os.IBinder
import android.util.Log
import java.io.File
import java.util.concurrent.Executors

/**
 * Persistent Foreground Service supervising DroidLinux's native runtime processes:
 *  - `wayland-bridge` + `aaudio.sock` + `vaapi.sock` (hosted via `NativeBridge`)
 *  - `liblogindshim.so` (`org.freedesktop.login1`)
 *  - `libgpuhost.so` (Vulkan Venus/PanVK proxy & GPU selector)
 *  - `libubuntushim.so` (nested `gnome-shell --nested --wayland` or single-app Seamless mode)
 *
 * Exposes *Open* and *Shut Down* notification actions to resist Android LMKD/Doze.
 */
class DesktopService : Service() {
    private val executor = Executors.newSingleThreadExecutor()
    private val childProcs = mutableListOf<Process>()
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
                val width = intent.getIntExtra(EXTRA_WIDTH, 1920)
                val height = intent.getIntExtra(EXTRA_HEIGHT, 1080)
                val refresh = intent.getIntExtra(EXTRA_REFRESH_HZ, 60)
                val seamless = intent.getBooleanExtra(EXTRA_SEAMLESS, false)
                val appCmd = intent.getStringExtra(EXTRA_APP_CMD)
                startForeground(NOTIFICATION_ID, buildNotification("Starting Ubuntu 26.04.1 LTS (GNOME)..."))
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
            val nativeDir = File(applicationInfo.nativeLibraryDir)
            val runDir = rootfs.runDir.absolutePath
            val powerMarker = File(rootfs.runDir, "power_action").apply { delete() }

            // 1. Start in-process Wayland compositor + AAudio + VA-API bridges
            val hostOk = runCatching {
                NativeBridge.nativeStartHost(runDir, width, height, refreshHz, seamless)
            }.getOrDefault(false)
            if (!hostOk) {
                Log.e(TAG, "Failed to start NativeBridge host")
                running = false
                return@execute
            }

            // 2. Launch gpu-host proxy if staged
            val gpuBin = File(nativeDir, "libgpuhost.so")
            if (gpuBin.exists()) {
                spawn("gpu-host", listOf(gpuBin.absolutePath, "--run-dir", runDir))
            }

            // 3. Launch logind-shim when system D-Bus socket exists or standalone socket
            val logindBin = File(nativeDir, "liblogindshim.so")
            if (logindBin.exists()) {
                val busSock = File(rootfs.lowerDir, "run/dbus/system_bus_socket")
                val args = if (busSock.exists()) {
                    listOf(
                        logindBin.absolutePath,
                        "--bus-socket", busSock.absolutePath,
                        "--uid", "1000",
                        "--user", "ubuntu",
                        "--shutdown-file", powerMarker.absolutePath,
                    )
                } else {
                    listOf(
                        logindBin.absolutePath,
                        "--listen", File(rootfs.runDir, "logind.sock").absolutePath,
                        "--uid", "1000",
                        "--user", "ubuntu",
                        "--shutdown-file", powerMarker.absolutePath,
                    )
                }
                spawn("logind-shim", args)
            }

            // 4. Launch Ubuntu 26.04.1 LTS desktop or single app inside ubuntushim
            val shimBin = File(nativeDir, "libubuntushim.so")
            if (shimBin.exists() && rootfs.isRootfsReady()) {
                val guestCmd = if (seamless && !appCmd.isNullOrBlank()) {
                    listOf("/bin/bash", "-lc", appCmd)
                } else {
                    listOf("/usr/local/bin/droidlinux-gnome-session")
                }
                val cmd = buildList {
                    add(shimBin.absolutePath)
                    add("--overlay-lower"); add(rootfs.lowerDir.absolutePath)
                    add("--overlay-upper"); add(rootfs.activeUpperDir().absolutePath)
                    add("--run-dir"); add(runDir)
                    add("--android-dir"); add(rootfs.savedAndroidFolderPath())
                    add("--fakeroot-file"); add(rootfs.fakerootFile.absolutePath)
                    add("--sync-dns")
                    add("--")
                    addAll(guestCmd)
                }
                spawn("ubuntushim", cmd)
            } else {
                Log.w(TAG, "Rootfs or libubuntushim.so missing; Wayland host running in standby")
            }

            val nm = getSystemService(NotificationManager::class.java)
            nm.notify(
                NOTIFICATION_ID,
                buildNotification(if (seamless) "Ubuntu Seamless Mode running" else "Ubuntu GNOME Desktop running"),
            )

            // Watch GNOME PowerOff/Reboot marker written by logind-shim
            while (running) {
                if (powerMarker.exists()) {
                    val action = powerMarker.readText().trim()
                    Log.i(TAG, "Received power action from logind-shim: $action")
                    stopDesktop()
                    stopSelf()
                    break
                }
                runCatching { Thread.sleep(500) }
            }
        }
    }

    private fun spawn(tag: String, cmd: List<String>) {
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
                proc.inputStream.bufferedReader().forEachLine { Log.i("$TAG/$tag", it) }
            }.start()
        }.onFailure { Log.e(TAG, "Failed to spawn $tag", it) }
    }

    private fun stopDesktop() {
        running = false
        synchronized(childProcs) {
            childProcs.forEach { runCatching { it.destroy() } }
            childProcs.clear()
        }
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
