package dev.ubuntu.desktop

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Intent
import android.hardware.display.DisplayManager
import android.net.ConnectivityManager
import android.net.LinkProperties
import android.net.Network
import android.os.Build
import android.os.IBinder
import android.system.Os
import android.util.DisplayMetrics
import android.util.Log
import android.view.Display
import android.view.WindowManager
import java.io.File
import java.io.FileOutputStream
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit

/**
 * Persistent Foreground Service supervising DroidLinux's native runtime processes:
 *  - Authoritative `dl-compositor` (`DLDesktop`) + `aaudio.sock` + `vaapi.sock` via `NativeBridge`
 *    (`wayland-bridge` retained only as non-default fallback + shared audio/VA-API bridges)
 *  - `liblogindshim.so` (`org.freedesktop.login1`)
 *  - `libgpuhost.so` (Vulkan Path A/B capability probe)
 *  - `liblinuxshim.so` (`--clean-env`, runs guest `dl-session` or configured entrypoint)
 *
 * Streams all stdout/stderr into `files/run/session.log` so boot issues are immediately visible.
 */
class DesktopService : Service() {
    private val executor = Executors.newSingleThreadExecutor()
    private val childProcs = mutableListOf<Process>()
    private val logLock = Any()
    private lateinit var rootfs: RootfsManager
    private var networkCallback: ConnectivityManager.NetworkCallback? = null
    @Volatile
    private var busShimWatcher: Thread? = null
    @Volatile
    private var running = false

    override fun onCreate() {
        super.onCreate()
        rootfs = RootfsManager(this)
        createNotificationChannel()
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (intent == null) {
            stopSelf()
            return START_NOT_STICKY
        }
        when (intent.action) {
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
                startForeground(NOTIFICATION_ID, buildNotification("Starting DroidLinux…"))
                startDesktop(width, height, refresh, seamless, appCmd)
            }
        }
        // START_NOT_STICKY: process death drops Activity/Surface context, avoiding Android 14+ FGS restart timeouts.
        return START_NOT_STICKY
    }

    override fun onDestroy() {
        appendLog("[service] Service destroyed")
        stopDesktop()
        executor.shutdownNow()
        super.onDestroy()
    }

    override fun onTaskRemoved(rootIntent: Intent?) {
        // Keep the user-controlled foreground desktop session alive when minimized or swiped.
        super.onTaskRemoved(rootIntent)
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
        if (line == "[linuxshim]" ||
            line.startsWith("[linuxshim] [linuxshim exec ok]") ||
            line.startsWith("[linuxshim] [linuxshim exec err=") ||
            line.startsWith("[linuxshim] [sys nr=") ||
            line.startsWith("[linuxshim]   openat:") ||
            line.contains("mod.rt") ||
            line.contains("Activating service name=") ||
            line.contains("Successfully activated service") ||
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
            line.startsWith("[linuxshim] ") -> "DESKTOP" to line.removePrefix("[linuxshim] ").removePrefix("[session] ")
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
        val peak = defaultDisplay?.supportedModes?.maxOfOrNull { it.refreshRate } ?: (defaultDisplay?.refreshRate ?: 60f)
        val hz = kotlin.math.round(peak).toInt().coerceIn(60, 240)
        val prefs = getSharedPreferences("droidlinux", MODE_PRIVATE)
        val savedW = prefs.getInt("output_w", 0)
        val savedH = prefs.getInt("output_h", 0)
        val portrait = h >= w
        val hwModes = defaultDisplay?.supportedModes
            ?.map { m ->
                val mw = m.physicalWidth
                val mh = m.physicalHeight
                if ((mh >= mw) == portrait) mw to mh else mh to mw
            }
            ?.distinct()
            .orEmpty()
        val matched = if (savedW >= 320 && savedH >= 240) {
            hwModes.firstOrNull { it.first == savedW && it.second == savedH }
        } else {
            null
        }
        val outW = (matched?.first ?: w) and 1.inv()
        val outH = (matched?.second ?: h) and 1.inv()
        val outHz = if (prefs.getString("refresh_mode", "adaptive") == "60") 60 else hz
        return Triple(outW.coerceAtLeast(320), outH.coerceAtLeast(240), outHz)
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
        isRunning = true
        lastExitCode = null
        activeSeamless = seamless
        if (activeOsName.isBlank()) {
            activeOsName = runCatching { rootfs.resolveBootConfig().name }.getOrDefault("Linux")
        }
        executor.execute {
            val boot = rootfs.resolveBootConfig()
            activeOsName = boot.name
            rootfs.ensureRuntimeDirs(if (boot.runAsRoot && !seamless) 0 else boot.uid)
            // Mirror tmpfs /run/user/<uid> semantics on fresh boot so stale lock/flag files
            // (e.g. gnome-shell-disable-extensions or old sockets) do not persist across sessions
            // for any guest user (greeter or logged-in account).
            rootfs.runDir.listFiles { f -> f.isDirectory && f.name.startsWith("user-") }
                ?.forEach { udir ->
                    runCatching { Os.chmod(File(udir, "systemd/inaccessible/dir").absolutePath, 0x1c0) }
                    udir.listFiles()?.forEach { child -> child.deleteRecursively() }
                }
            File(rootfs.runDir, "cgroup").deleteRecursively()
            File(rootfs.runDir, "guest-run").let { gr ->
                if (gr.exists()) {
                    runCatching { Os.chmod(File(gr, "systemd/inaccessible/dir").absolutePath, 0x1c0) }
                    gr.deleteRecursively()
                }
            }
            rootfs.sessionLogFile.writeText("")
            File(rootfs.runDir, "session-raw.log").writeText("")
            val bootMode = if (seamless) "seamless" else "dl"
            appendLog("[service] Booting ${boot.name} (${width}x${height} @ ${refreshHz}Hz, $bootMode, disk=rw)")
            val systemBusSock = File(rootfs.runDir, "system_bus_socket").apply { delete() }
            val nativeDir = File(applicationInfo.nativeLibraryDir)
            val gpuBin = File(nativeDir, "libgpuhost.so")
            val (kgslRw, dmaHeapR, maliRw, _) = probeGpuDevices(gpuBin)
            val gpuCfg = rootfs.prepareGpuRuntime(kgslRw, dmaHeapR, maliRw, ::appendLog)
            appendLog("[service] GPU path=${gpuCfg.path} backend=${gpuCfg.backend} (${gpuCfg.reason})")
            val targetUser = rootfs.resolveDefaultSessionUser()
            val launchUid = targetUser.second
            val launchGid = targetUser.third
            val launchUser = targetUser.first
            val launchHome = boot.home.ifBlank { "/home/$launchUser" }
            rootfs.applyMinimalGuestPrep(launchUid, launchHome)
            syncAndroidDns(null)
            registerDnsNetworkCallback()

            val runDir = rootfs.runDir.absolutePath
            val powerMarker = File(rootfs.runDir, "power_action").apply { delete() }
            File(rootfs.runDir, "dl-launcher.sock").delete()
            File(rootfs.runDir, "dl-session.sh").delete()
            File(rootfs.runDir, "display-mode.req").delete()
            val dm = getSystemService(DisplayManager::class.java)
            writeHardwareDisplayModes(dm?.getDisplay(Display.DEFAULT_DISPLAY), rootfs.runDir, width, height)
            val waylandTrace = File(rootfs.runDir, "wayland.log").apply { delete() }
            val sandboxTrace = File(rootfs.runDir, "sandbox.log").apply { delete() }

            // 1. Enforce DLDesktop compositor ownership — never silently boot legacy fallback in production.
            val isDlCompositor = runCatching { NativeBridge.nativeIsDlCompositor() }.getOrDefault(false)
            if (!isDlCompositor) {
                appendLog("[service] ERROR: libdesktop_host.so was not built with DLDesktop dl-compositor")
                running = false
                isRunning = false
                activeOsName = ""
                activeSeamless = false
                return@execute
            }

            // Start in-process DLDesktop Wayland compositor + AAudio + VA-API bridges
            val hostOk = runCatching {
                NativeBridge.nativeStartHost(runDir, width, height, refreshHz, seamless)
            }.getOrDefault(false)
            if (!hostOk) {
                appendLog("[service] ERROR: NativeBridge.nativeStartHost failed")
                running = false
                isRunning = false
                activeOsName = ""
                activeSeamless = false
                return@execute
            }
            hostSessionSeq++
            appendLog("[service] Wayland compositor listening at $runDir/wayland-0")

            // 2. Skip resident gpu-host daemon until Path B Vulkan proxy is implemented;
            //    --probe already runs above to detect Path A/B capabilities.

            // 3. Launch Linux guest inside linuxshim — packages are installed cleanly via dpkg on first start / upgrade.
            val shimBin = File(nativeDir, "liblinuxshim.so")
            rootfs.repairLegacySetuidModes(::appendLog)
            rootfs.ensureAdminSudoers(::appendLog)
            // Remove any leftover legacy hot-swap directory from prior APKs.
            File(rootfs.runDir, "dl").takeIf { it.exists() }?.deleteRecursively()

            val debPack = rootfs.prepareBundledDebs(::appendLog)
            if (shimBin.exists() && rootfs.isRootfsReady() && debPack != null && rootfs.needsDebInstall(debPack)) {
                appendLog("[service] Installing ${debPack.debFiles.size} bundled .deb package(s) into guest rootfs...")
                val adminRule = RootfsManager.ADMIN_SUDOERS_RULE.trimEnd('\n')
                val installScript = File(rootfs.runDir, "dl-install-debs.sh")
                installScript.writeText(
                    """
                    #!/bin/bash
                    set -euo pipefail
                    export PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
                    export DEBIAN_FRONTEND=noninteractive
                    if command -v dpkg >/dev/null 2>&1; then
                        # Preserve user-modified configuration files across APK/package upgrades.
                        if ! dpkg -i --force-confdef --force-confold /run/android-bridge/debs/*.deb; then
                            if command -v apt-get >/dev/null 2>&1; then
                                apt-get install -f -y --no-install-recommends
                            fi
                            dpkg --configure -a
                        fi
                    else
                        echo "[deb-install] ERROR: dpkg not found inside rootfs" >&2
                        exit 1
                    fi
                    if id admin >/dev/null 2>&1; then
                        mkdir -p /etc/sudoers.d
                        if ! grep -qxF '$adminRule' /etc/sudoers.d/admin 2>/dev/null; then
                            rm -f /etc/sudoers.d/admin
                            printf '$adminRule\n' > /etc/sudoers.d/admin
                            chmod 0440 /etc/sudoers.d/admin
                        fi
                    fi
                    mkdir -p /etc/dl
                    cp /run/android-bridge/debs/debs.sha256 /etc/dl/debs-stamp
                    chmod 0644 /etc/dl/debs-stamp
                    echo "[deb-install] Completed package installation"
                    """.trimIndent() + "\n",
                )
                runCatching { Os.chmod(installScript.absolutePath, 0x1ed) } // 0755
                val installCmd = listOf(
                    shimBin.absolutePath,
                    "--uid", "0",
                    "--gid", "0",
                    "--user", "root",
                    "--home", "/root",
                    "--shell", "/bin/bash",
                    "--env", "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
                    "--env", "DEBIAN_FRONTEND=noninteractive",
                    "--rootfs", rootfs.rootfsDir.absolutePath,
                    "--run-dir", runDir,
                    "--android-dir", rootfs.savedAndroidFolderPath(),
                    "--fakeroot-file", rootfs.fakerootFile.absolutePath,
                    "--clean-env",
                    "--",
                    "/bin/bash", "/run/android-bridge/dl-install-debs.sh",
                )
                val code = runCatching {
                    val pb = ProcessBuilder(installCmd).redirectErrorStream(true)
                    pb.environment()["DROIDLINUX_ROOTFS"] = rootfs.lowerDir.absolutePath
                    pb.environment()["DROIDLINUX_RUN_DIR"] = rootfs.runDir.absolutePath
                    val p = pb.start()
                    p.inputStream.bufferedReader().forEachLine { appendLog("[deb-install] $it") }
                    p.waitFor()
                }.getOrDefault(-1)
                appendLog("[service] Bundled .deb install finished (exit=$code)")
                installScript.delete()
            }

            val guestPath = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
            val sessionEnv = linkedMapOf(
                "PATH" to guestPath,
                "XDG_RUNTIME_DIR" to "/run/user/$launchUid",
                "WAYLAND_DISPLAY" to "/run/android-bridge/wayland-0",
                "XDG_SESSION_TYPE" to "wayland",
                "XDG_CURRENT_DESKTOP" to "DL",
                "XDG_DATA_DIRS" to "/usr/local/share:/usr/share",
                "GDK_BACKEND" to "wayland",
                "QT_QPA_PLATFORM" to "wayland",
                "MOZ_ENABLE_WAYLAND" to "1",
                "DBUS_SYSTEM_BUS_ADDRESS" to "unix:path=/run/android-bridge/system_bus_socket",
                "DBUS_SESSION_BUS_ADDRESS" to "unix:path=/run/user/$launchUid/bus",
                "DL_DISPLAY_BRIDGE_DIR" to "/run/android-bridge",
            )
            val sessionScript = File(rootfs.runDir, "dl-session.sh")
            val effectiveGuestCmd = if (seamless && !appCmd.isNullOrBlank()) {
                listOf(boot.shell, "-lc", appCmd)
            } else if (rootfs.guestPathExists("/usr/bin/dl-session")) {
                appendLog("[service] Using installed rootfs dl-session daemon (/usr/bin/dl-session)")
                listOf(
                    "/usr/bin/dl-session",
                    "--run-dir", "/run/android-bridge",
                    "--no-shell",
                )
            } else {
                appendLog("[service] dl-session asset not bundled; using fallback dl-session.sh")
                sessionScript.writeText(
                    """
                    #!/bin/bash
                    set -u
                    export PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
                    export HOME="${launchHome}"
                    export USER="${launchUser}"
                    export LOGNAME="${launchUser}"
                    export XDG_RUNTIME_DIR="/run/user/${launchUid}"
                    export WAYLAND_DISPLAY=/run/android-bridge/wayland-0
                    export XDG_SESSION_TYPE=wayland
                    export XDG_CURRENT_DESKTOP=DL
                    export XDG_DATA_DIRS=/usr/local/share:/usr/share
                    export GDK_BACKEND=wayland
                    export QT_QPA_PLATFORM=wayland
                    export MOZ_ENABLE_WAYLAND=1
                    export DBUS_SYSTEM_BUS_ADDRESS="unix:path=/run/android-bridge/system_bus_socket"
                    export DBUS_SESSION_BUS_ADDRESS="unix:path=${'$'}XDG_RUNTIME_DIR/bus"
                    mkdir -p /run/dbus /run/android-bridge "${'$'}XDG_RUNTIME_DIR"
                    chmod 0700 "${'$'}XDG_RUNTIME_DIR"
                    if [ -f /run/android-bridge/gpu/gpu-env.sh ]; then
                        . /run/android-bridge/gpu/gpu-env.sh
                    fi
                    SYS_BUS_PID=""; SES_BUS_PID=""; PW_PID=""; WP_PID=""
                    cleanup() {
                        [ -n "${'$'}WP_PID" ] && kill "${'$'}WP_PID" 2>/dev/null || true
                        [ -n "${'$'}PW_PID" ] && kill "${'$'}PW_PID" 2>/dev/null || true
                        [ -n "${'$'}SES_BUS_PID" ] && kill "${'$'}SES_BUS_PID" 2>/dev/null || true
                        [ -n "${'$'}SYS_BUS_PID" ] && kill "${'$'}SYS_BUS_PID" 2>/dev/null || true
                    }
                    trap cleanup EXIT INT TERM
                    SYS_BUS_SOCK="/run/android-bridge/system_bus_socket"
                    SYS_BUS_CONF="/run/android-bridge/system-bus.conf"
                    rm -f "${'$'}SYS_BUS_SOCK" /run/dbus/system_bus_socket "${'$'}XDG_RUNTIME_DIR/bus" /run/android-bridge/dl-launcher.sock
                    if command -v dbus-daemon >/dev/null 2>&1; then
                        cat > "${'$'}SYS_BUS_CONF" <<'DBUS_EOF'
                    <!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-BUS Bus Configuration 1.0//EN"
                     "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
                    <busconfig>
                      <type>system</type>
                      <listen>unix:path=/run/android-bridge/system_bus_socket</listen>
                      <auth>EXTERNAL</auth>
                      <policy context="default">
                        <allow user="*"/>
                        <allow own="*"/>
                        <allow send_destination="*"/>
                        <allow receive_sender="*"/>
                      </policy>
                    </busconfig>
                    DBUS_EOF
                        dbus-daemon --nofork --nopidfile --config-file="${'$'}SYS_BUS_CONF" &
                        SYS_BUS_PID=${'$'}!
                        i=0; while [ "${'$'}i" -lt 40 ]; do [ -S "${'$'}SYS_BUS_SOCK" ] && break; sleep 0.05; i=${'$'}((i + 1)); done
                        [ -S "${'$'}SYS_BUS_SOCK" ] && ln -sf "${'$'}SYS_BUS_SOCK" /run/dbus/system_bus_socket 2>/dev/null || true
                        echo "[session] system dbus ready (pid=${'$'}SYS_BUS_PID)"
                        dbus-daemon --session --nofork --nopidfile --address="unix:path=${'$'}XDG_RUNTIME_DIR/bus" &
                        SES_BUS_PID=${'$'}!
                        i=0; while [ "${'$'}i" -lt 40 ]; do [ -S "${'$'}XDG_RUNTIME_DIR/bus" ] && break; sleep 0.05; i=${'$'}((i + 1)); done
                        echo "[session] session dbus ready (pid=${'$'}SES_BUS_PID)"
                    fi
                    if command -v pipewire >/dev/null 2>&1; then
                        pipewire >/dev/null 2>&1 & PW_PID=${'$'}!
                        i=0; while [ "${'$'}i" -lt 20 ]; do [ -S "${'$'}XDG_RUNTIME_DIR/pipewire-0" ] && break; sleep 0.05; i=${'$'}((i + 1)); done
                        command -v wireplumber >/dev/null 2>&1 && { wireplumber >/dev/null 2>&1 & WP_PID=${'$'}!; }
                    fi
                    # Replaced by the Rust dl-session daemon from ../dl-desktop.
                    echo "[session] dl session ready (user=${launchUser}, uid=${launchUid}, wayland=${'$'}WAYLAND_DISPLAY)"
                    while [ ! -f /run/android-bridge/power_action ]; do
                        sleep 0.5
                    done
                    """.trimIndent() + "\n",
                )
                runCatching { Os.chmod(sessionScript.absolutePath, 0x1ed) } // 0755
                listOf("/bin/bash", "/run/android-bridge/dl-session.sh")
            }

            if (shimBin.exists() && rootfs.isRootfsReady()) {
                val cmd = buildList {
                    add(shimBin.absolutePath)
                    add("--uid"); add(launchUid.toString())
                    add("--gid"); add(launchGid.toString())
                    add("--user"); add(launchUser)
                    add("--home"); add(launchHome)
                    add("--shell"); add(boot.shell)
                    sessionEnv.forEach { (k, v) ->
                        add("--env"); add("$k=$v")
                    }
                    gpuCfg.env.forEach { (k, v) ->
                        add("--env"); add("$k=$v")
                    }
                    boot.extraEnv.forEach { kv ->
                        add("--env"); add(kv)
                    }
                    add("--rootfs"); add(rootfs.rootfsDir.absolutePath)
                    add("--run-dir"); add(runDir)
                    add("--android-dir"); add(rootfs.savedAndroidFolderPath())
                    add("--fakeroot-file"); add(rootfs.fakerootFile.absolutePath)
                    add("--clean-env")
                    add("--")
                    addAll(effectiveGuestCmd)
                }
                appendLog("[service] Spawning guest: ${effectiveGuestCmd.joinToString(" ")}")
                spawn("linuxshim", cmd, launchUid, launchGid, trackExit = true)
            } else {
                appendLog("[service] ERROR: missing liblinuxshim.so (${shimBin.exists()}) or rootfs (${rootfs.isRootfsReady()})")
            }

            // 4. Attach lightweight non-systemd logind-shim (org.freedesktop.login1 + systemd-scope).
            busShimWatcher?.interrupt()
            val logindBin = File(nativeDir, "liblogindshim.so")
            if (logindBin.exists()) {
                val watcher = Thread({
                    var attempts = 0
                    while (running && !Thread.currentThread().isInterrupted && attempts < 200) {
                        if (systemBusSock.exists()) {
                            try {
                                Thread.sleep(100)
                            } catch (_: InterruptedException) {
                                Thread.currentThread().interrupt()
                                return@Thread
                            }
                            if (!running || Thread.currentThread().isInterrupted) return@Thread
                            appendLog("[service] Attaching logind-shim (uid=$launchUid, user=$launchUser)")
                            spawn(
                                "logind-shim",
                                listOf(
                                    logindBin.absolutePath,
                                    "--bus-socket", systemBusSock.absolutePath,
                                    "--uid", launchUid.toString(),
                                    "--auth-uid", launchUid.toString(),
                                    "--user", launchUser,
                                    "--run-dir", runDir,
                                    "--rootfs", rootfs.rootfsDir.absolutePath,
                                    "--shutdown-file", powerMarker.absolutePath,
                                ),
                                launchUid,
                                launchGid,
                            )
                            return@Thread
                        }
                        attempts++
                        try {
                            Thread.sleep(100)
                        } catch (_: InterruptedException) {
                            Thread.currentThread().interrupt()
                            return@Thread
                        }
                    }
                    if (running && !Thread.currentThread().isInterrupted) {
                        appendLog("[service] No system_bus_socket detected; skipping logind-shim")
                    }
                }, "bus-shim-watcher")
                busShimWatcher = watcher
                watcher.start()
            } else {
                busShimWatcher = null
            }

            val nm = getSystemService(NotificationManager::class.java)
            nm.notify(
                NOTIFICATION_ID,
                buildNotification(if (seamless) "${boot.name} (seamless)" else "${boot.name} running"),
            )

            var loggedClient = false
            var loggedFrame = false
            var waylandLinesSeen = 0
            var sandboxLinesSeen = 0
            fun flushTraces() {
                if (waylandTrace.exists()) {
                    val wlLines = runCatching { waylandTrace.readLines() }.getOrDefault(emptyList())
                    if (wlLines.size > waylandLinesSeen) {
                        wlLines.drop(waylandLinesSeen).forEach { appendLog("[wayland] $it") }
                        waylandLinesSeen = wlLines.size
                    }
                }
                if (sandboxTrace.exists()) {
                    val sbLines = runCatching { sandboxTrace.readLines() }.getOrDefault(emptyList())
                    if (sbLines.size > sandboxLinesSeen) {
                        sbLines.drop(sandboxLinesSeen).forEach { appendLog("[linuxshim] sandbox $it") }
                        sandboxLinesSeen = sbLines.size
                    }
                }
            }
            while (running) {
                flushTraces()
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
                    appendLog("[service] Power action requested: $action")
                    flushTraces()
                    stopDesktop()
                    stopSelf()
                    break
                }
                runCatching { Thread.sleep(500) }
            }
            flushTraces()
        }
    }

    private data class GpuProbeResult(
        val kgslRw: Boolean,
        val dmaHeapR: Boolean,
        val maliRw: Boolean,
        val deviceName: String,
    )

    private fun probeGpuDevices(gpuBin: File): GpuProbeResult {
        if (gpuBin.exists()) {
            val probed = runCatching {
                val proc = ProcessBuilder(gpuBin.absolutePath, "--probe")
                    .redirectErrorStream(true)
                    .start()
                val done = proc.waitFor(3, TimeUnit.SECONDS)
                if (!done) {
                    proc.destroyForcibly()
                    return@runCatching null
                }
                val text = proc.inputStream.bufferedReader().readText().trim()
                if (text.isNotEmpty()) appendLog("[service] GPU probe: $text")
                val devMatch = Regex("\"device\":\"([^\"]+)\"").find(text)?.groupValues?.get(1).orEmpty()
                val cleanDev = if (devMatch == "unavailable") "" else devMatch
                GpuProbeResult(
                    text.contains("\"kgsl_rw\":true"),
                    text.contains("\"dma_heap_r\":true"),
                    text.contains("\"mali_rw\":true"),
                    cleanDev,
                )
            }.getOrNull()
            if (probed != null) return probed
        }
        val kgsl = File("/dev/kgsl-3d0")
        val dmaHeap = File("/dev/dma_heap/system")
        val mali = File("/dev/mali0")
        return GpuProbeResult(kgsl.canRead() && kgsl.canWrite(), dmaHeap.canRead(), mali.canRead() && mali.canWrite(), "")
    }

    private fun spawn(
        tag: String,
        cmd: List<String>,
        uid: Int = 1000,
        gid: Int = 1000,
        trackExit: Boolean = false,
    ) {
        if (!running) return
        runCatching {
            val pb = ProcessBuilder(cmd).redirectErrorStream(true)
            pb.environment()["WAYLAND_DISPLAY"] = "/run/android-bridge/wayland-0"
            pb.environment()["XDG_RUNTIME_DIR"] = "/run/user/$uid"
            pb.environment()["DROIDLINUX_ROOTFS"] = rootfs.lowerDir.absolutePath
            pb.environment()["DROIDLINUX_RUN_DIR"] = rootfs.runDir.absolutePath
            pb.environment()["DROIDLINUX_UID"] = uid.toString()
            pb.environment()["DROIDLINUX_GID"] = gid.toString()
            val proc = pb.start()
            synchronized(childProcs) { childProcs.add(proc) }
            Thread {
                proc.inputStream.bufferedReader().forEachLine { appendLog("[$tag] $it") }
                if (trackExit) {
                    val code = runCatching { proc.waitFor() }.getOrDefault(-1)
                    appendLog("[$tag] exited with code=$code")
                    if (running) {
                        lastExitCode = code
                        appendLog("[service] Guest session ended (code=$code); stopping service")
                        stopDesktop()
                        stopSelf()
                    }
                }
            }.start()
        }.onFailure { appendLog("[$tag] ERROR failed to spawn: ${it.message}") }
    }

    private fun stopDesktop() {
        val wasRunning = running || isRunning
        running = false
        isRunning = false
        activeOsName = ""
        activeSeamless = false
        if (wasRunning) {
            appendLog("[service] DesktopService stopped")
        }
        busShimWatcher?.interrupt()
        busShimWatcher = null
        val procs = synchronized(childProcs) {
            childProcs.toList().also { childProcs.clear() }
        }
        procs.forEach { proc -> runCatching { proc.destroy() } }
        val deadlineNanos = System.nanoTime() + TimeUnit.MILLISECONDS.toNanos(1500)
        var interrupted = false
        procs.forEach { proc ->
            try {
                val remainingMs = if (interrupted) {
                    0L
                } else {
                    TimeUnit.NANOSECONDS.toMillis(deadlineNanos - System.nanoTime()).coerceAtLeast(0L)
                }
                val exited = if (remainingMs > 0L) {
                    proc.waitFor(remainingMs, TimeUnit.MILLISECONDS)
                } else {
                    !proc.isAlive
                }
                if (!exited) {
                    proc.destroyForcibly()
                }
            } catch (_: InterruptedException) {
                interrupted = true
                if (proc.isAlive) {
                    proc.destroyForcibly()
                }
            } catch (_: Throwable) {
                // Best-effort teardown for already-exited child processes.
            }
        }
        if (interrupted) {
            Thread.currentThread().interrupt()
        }
        unregisterDnsNetworkCallback()
        runCatching { File(rootfs.runDir, "system_bus_socket").delete() }
        runCatching { NativeBridge.nativeStopHost() }
        if (wasRunning) {
            onStateChanged?.invoke()
        }
    }

    private fun syncAndroidDns(linkPropsOverride: LinkProperties?) {
        runCatching {
            val cm = getSystemService(ConnectivityManager::class.java)
            val lp = linkPropsOverride ?: cm?.activeNetwork?.let { cm.getLinkProperties(it) }
            val activeServers = lp?.dnsServers
                ?.mapNotNull { it.hostAddress?.takeIf { s -> s.isNotBlank() } }
                ?.distinct()
                .orEmpty()
            val servers = if (activeServers.isNotEmpty()) {
                activeServers
            } else {
                listOf("8.8.8.8", "1.1.1.1", "2001:4860:4860::8888", "2606:4700:4700::1111")
            }
            val etcDir = File(rootfs.rootfsDir, "etc").apply { mkdirs() }
            val resolv = File(etcDir, "resolv.conf")
            val content = buildString {
                appendLine("# Synced by DroidLinux from Android active network")
                appendLine("options timeout:2 attempts:2")
                servers.forEach { appendLine("nameserver $it") }
            }
            // Replace any guest symlink (e.g. systemd-resolved stub) with a regular file.
            runCatching { Os.remove(resolv.absolutePath) }
            resolv.writeText(content)
            runCatching { Os.chmod(resolv.absolutePath, 0x1a4) } // 0644
            val src = if (activeServers.isNotEmpty()) "android" else "fallback"
            appendLog("[service] DNS synced ($src, ${servers.size}): ${servers.joinToString(", ")}")
        }.onFailure {
            appendLog("[service] WARN DNS sync failed: ${it.message}")
        }
    }

    private fun registerDnsNetworkCallback() {
        unregisterDnsNetworkCallback()
        runCatching {
            val cm = getSystemService(ConnectivityManager::class.java) ?: return
            val cb = object : ConnectivityManager.NetworkCallback() {
                override fun onAvailable(network: Network) {
                    if (running) syncAndroidDns(cm.getLinkProperties(network))
                }

                override fun onLinkPropertiesChanged(network: Network, linkProperties: LinkProperties) {
                    if (running) syncAndroidDns(linkProperties)
                }
            }
            cm.registerDefaultNetworkCallback(cb)
            networkCallback = cb
        }.onFailure {
            appendLog("[service] WARN NetworkCallback failed: ${it.message}")
        }
    }

    private fun unregisterDnsNetworkCallback() {
        val cb = networkCallback ?: return
        networkCallback = null
        runCatching {
            getSystemService(ConnectivityManager::class.java)?.unregisterNetworkCallback(cb)
        }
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
        val openIntent = Intent(this, DesktopActivity::class.java).apply {
            flags = Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_CLEAR_TOP
        }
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

        @Volatile
        var isRunning: Boolean = false
            private set

        @Volatile
        var activeOsName: String = ""
            private set

        @Volatile
        var activeSeamless: Boolean = false
            private set

        @Volatile
        var lastExitCode: Int? = null
            private set

        @Volatile
        var hostSessionSeq: Long = 0L
            private set

        @Volatile
        var onStateChanged: (() -> Unit)? = null

        const val ACTION_START = "dev.ubuntu.desktop.action.START"
        const val ACTION_SHUTDOWN = "dev.ubuntu.desktop.action.SHUTDOWN"
        const val EXTRA_WIDTH = "width"
        const val EXTRA_HEIGHT = "height"
        const val EXTRA_REFRESH_HZ = "refresh_hz"
        const val EXTRA_SEAMLESS = "seamless"
        const val EXTRA_APP_CMD = "app_cmd"

        internal fun writeHardwareDisplayModes(
            disp: Display?,
            runDir: File,
            baseW: Int,
            baseH: Int,
        ) {
            runCatching {
                val portrait = baseH >= baseW
                val lines = LinkedHashMap<Pair<Int, Int>, Pair<Int, Int>>()
                disp?.supportedModes?.forEach { m ->
                    val mw = m.physicalWidth
                    val mh = m.physicalHeight
                    val key = if ((mh >= mw) == portrait) mw to mh else mh to mw
                    val hz = kotlin.math.round(m.refreshRate).toInt().coerceIn(30, 360)
                    val prev = lines[key]
                    if (prev == null || hz > prev.first) {
                        lines[key] = hz to m.modeId
                    }
                }
                if (lines.isEmpty()) {
                    val hz = kotlin.math.round(disp?.refreshRate ?: 60f).toInt().coerceIn(30, 360)
                    lines[baseW to baseH] = hz to 0
                }
                val text = lines.entries
                    .sortedByDescending { it.key.first.toLong() * it.key.second.toLong() }
                    .joinToString("\n") { (sz, meta) -> "${sz.first}x${sz.second}@${meta.first} ${meta.second}" } + "\n"
                val tmp = File(runDir, "display-modes.txt.tmp")
                val dst = File(runDir, "display-modes.txt")
                tmp.writeText(text)
                tmp.renameTo(dst)
            }
        }
    }
}
