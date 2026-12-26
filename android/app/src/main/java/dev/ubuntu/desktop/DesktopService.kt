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
 *  - `wayland-bridge` + `aaudio.sock` + `vaapi.sock` (hosted via `NativeBridge`)
 *  - `liblogindshim.so` (`org.freedesktop.login1`)
 *  - `libgpuhost.so` (Vulkan Venus/PanVK proxy & GPU selector)
 *  - `liblinuxshim.so` (`--clean-env`, runs guest `/etc/droidlinux/boot.conf` `INIT` or detected entrypoint)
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
                val requestedBootMode = intent.getStringExtra(EXTRA_BOOT_MODE) ?: "hybrid"
                startForeground(NOTIFICATION_ID, buildNotification("Starting Linux OS…"))
                startDesktop(width, height, refresh, seamless, appCmd, requestedBootMode)
            }
        }
        return START_STICKY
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
            (!line.startsWith("[gdm-shim] ") && !line.startsWith("[linuxshim] [systemd]") && line.contains("org.gnome.DisplayManager")) ||
            (!line.startsWith("[linuxshim] [systemd]") && line.contains("org.freedesktop.PolicyKit1")) ||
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
            line.startsWith("[gdm-shim] ") -> "GDM" to line.removePrefix("[gdm-shim] ").removePrefix("gdm-shim: ")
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
        val pct = prefs.getInt("resolution_pct", 75)
        val savedW = prefs.getInt("output_w", 0)
        val savedH = prefs.getInt("output_h", 0)
        val outW = if (savedW >= 320 && savedW <= w) (savedW and 1.inv()) else (((w * pct) / 100).coerceAtLeast(320) and 1.inv())
        val outH = if (savedH >= 240 && savedH <= h) (savedH and 1.inv()) else (((h * pct) / 100).coerceAtLeast(240) and 1.inv())
        val outHz = if (prefs.getString("refresh_mode", "adaptive") == "60") 60 else hz
        return Triple(outW, outH, outHz)
    }

    private fun startDesktop(
        width: Int,
        height: Int,
        refreshHz: Int,
        seamless: Boolean,
        appCmd: String?,
        requestedBootMode: String = "hybrid",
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
            val useSystemdPid1 = requestedBootMode == "systemd" && !seamless && rootfs.hasSystemdInit()
            val useGdm3 = useSystemdPid1 && rootfs.hasGdm3Headless()
            val bootMode = when {
                useGdm3 -> "systemd-pid1, gdm3"
                useSystemdPid1 -> "systemd-pid1"
                boot.runAsRoot && !seamless -> "os-managed"
                else -> "user=${boot.user}:${boot.uid}"
            }
            val osManaged = (boot.runAsRoot || useSystemdPid1) && !seamless
            val autoLogin = if (osManaged) rootfs.resolveAutoLoginConfig() else null
            appendLog("[service] Booting ${boot.name} (${width}x${height} @ ${refreshHz}Hz, $bootMode, disk=rw, seamless=$seamless)")
            val systemBusSock = File(rootfs.runDir, "system_bus_socket").apply { delete() }
            val systemdBusSock = File(rootfs.runDir, "guest-run/dbus/system_bus_socket")
            val systemdBootstrapLog = File(rootfs.runDir, "systemd-bootstrap.log").apply { delete() }
            val nativeDir = File(applicationInfo.nativeLibraryDir)
            val gpuBin = File(nativeDir, "libgpuhost.so")
            val (kgslRw, dmaHeapR, maliRw, gpuDeviceName) = probeGpuDevices(gpuBin)
            val gpuCfg = rootfs.prepareGpuRuntime(kgslRw, dmaHeapR, maliRw, ::appendLog)
            appendLog("[service] GPU path=${gpuCfg.path} backend=${gpuCfg.backend} (${gpuCfg.reason})")
            if (useSystemdPid1) {
                val targetUser = rootfs.resolveDefaultSessionUser()
                rootfs.prepareSystemdRuntimeOverrides(
                    defaultUser = targetUser.first,
                    defaultUid = targetUser.second,
                    defaultGid = targetUser.third,
                    autoLogin = autoLogin,
                    gpuConfig = gpuCfg,
                )
            }
            rootfs.applyMinimalGuestPrep(if (boot.runAsRoot && !seamless) 0 else boot.uid, if (boot.runAsRoot && !seamless) "" else boot.home)
            syncAndroidDns(null)
            registerDnsNetworkCallback()

            val runDir = rootfs.runDir.absolutePath
            val powerMarker = File(rootfs.runDir, "power_action").apply { delete() }
            val gdmReadyMarker = File(rootfs.runDir, "gdm-session-ready").apply { delete() }
            File(rootfs.runDir, "gdm-dbus.sock").delete()
            val waylandTrace = File(rootfs.runDir, "wayland.log").apply { delete() }
            val sandboxTrace = File(rootfs.runDir, "sandbox.log").apply { delete() }

            // 1. Start in-process Wayland compositor + AAudio + VA-API bridges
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

            // 2. Launch gpu-host proxy if staged
            if (gpuBin.exists()) {
                spawn("gpu-host", listOf(gpuBin.absolutePath, "--run-dir", runDir))
            }

            // 3. Launch Linux guest inside linuxshim — OS owns packages, login, session, and desktop.
            val shimBin = File(nativeDir, "liblinuxshim.so")
            val guestCmd = if (seamless && !appCmd.isNullOrBlank()) {
                listOf(boot.shell, "-lc", appCmd)
            } else {
                boot.initCmd
            }

            val launchUid = if (osManaged) 0 else boot.uid
            val launchGid = if (osManaged) 0 else boot.gid
            val launchUser = if (osManaged) "root" else boot.user

            val greetdRuntimeConf = File(rootfs.runDir, "greetd-runtime.toml").apply { delete() }
            val bootAutoLoginScript = File(rootfs.runDir, "boot-autologin.sh").apply { delete() }
            val effectiveGuestCmd = if (useSystemdPid1) {
                appendLog("[service] Experimental systemd PID 1 mode (container=droidlinux, multi-user.target)")
                if (autoLogin != null && autoLogin.pamService == "gdm-autologin") {
                    appendLog("[service] OS auto-login enabled for ${autoLogin.user} (from GDM custom.conf)")
                }
                listOf(
                    "/usr/lib/systemd/systemd",
                    "--system",
                    "--unit=multi-user.target",
                    "--log-target=null",
                )
            } else if (autoLogin != null && autoLogin.pamService == "gdm-autologin") {
                val esc = { s: String -> s.replace("\\", "\\\\").replace("\"", "\\\"") }
                greetdRuntimeConf.writeText(
                    """
                    [general]
                    service = "greetd"

                    [terminal]
                    vt = "none"

                    [initial_session]
                    command = "${esc(rootfs.effectiveSessionCommand(autoLogin.sessionCmd, gpuCfg.sessionWrapperReady))}"
                    user = "${esc(autoLogin.user)}"
                    service = "${esc(autoLogin.pamService)}"

                    [default_session]
                    command = "${esc(autoLogin.greeterCmd)}"
                    user = "${esc(autoLogin.greeterUser)}"
                    """.trimIndent() + "\n",
                )
                bootAutoLoginScript.writeText(
                    """
                    #!/bin/bash
                    set -u
                    export PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
                    export HOME=/root
                    export USER=root
                    export LOGNAME=root
                    export WAYLAND_DISPLAY=/run/android-bridge/wayland-0
                    export DBUS_SYSTEM_BUS_ADDRESS="unix:path=/run/android-bridge/system_bus_socket"
                    mkdir -p /run/dbus /run/android-bridge /run/user/0
                    chmod 0700 /run/user/0
                    SYS_BUS_PID=""
                    ACCT_PID=""
                    cleanup_init() {
                        [ -n "${'$'}ACCT_PID" ] && kill "${'$'}ACCT_PID" 2>/dev/null || true
                        [ -n "${'$'}SYS_BUS_PID" ] && kill "${'$'}SYS_BUS_PID" 2>/dev/null || true
                    }
                    trap cleanup_init EXIT INT TERM
                    SYS_BUS_SOCK="/run/android-bridge/system_bus_socket"
                    SYS_BUS_CONF="/run/android-bridge/system-bus.conf"
                    rm -f "${'$'}SYS_BUS_SOCK" /run/dbus/system_bus_socket /run/greetd.sock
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
                        echo "[init] system dbus-daemon ready at ${'$'}SYS_BUS_SOCK (pid=${'$'}SYS_BUS_PID)"
                        if command -v gdbus >/dev/null 2>&1; then
                            j=0
                            while [ "${'$'}j" -lt 50 ]; do
                                if gdbus call --system --dest org.freedesktop.login1 --object-path /org/freedesktop/login1 --method org.freedesktop.DBus.Peer.Ping >/dev/null 2>&1; then
                                    echo "[init] org.freedesktop.login1 ready"
                                    break
                                fi
                                sleep 0.1
                                j=${'$'}((j + 1))
                            done
                        fi
                        if [ -x /usr/libexec/accounts-daemon ]; then
                            /usr/libexec/accounts-daemon >/dev/null 2>&1 &
                            ACCT_PID=${'$'}!
                            echo "[init] accounts-daemon started (pid=${'$'}ACCT_PID)"
                        fi
                    fi
                    echo "[init] auto-login enabled for user=${autoLogin.user} (via greetd initial_session)"
                    /usr/sbin/greetd --config /run/android-bridge/greetd-runtime.toml --socket-path /run/greetd.sock
                    """.trimIndent() + "\n",
                )
                runCatching { Os.chmod(bootAutoLoginScript.absolutePath, 0x1ed) } // 0755
                appendLog("[service] OS auto-login enabled for ${autoLogin.user} (from GDM custom.conf)")
                listOf("/bin/bash", "/run/android-bridge/boot-autologin.sh")
            } else {
                guestCmd
            }

            if (shimBin.exists() && rootfs.isRootfsReady()) {
                rootfs.repairLegacySetuidModes(::appendLog)
                val cmd = buildList {
                    add(shimBin.absolutePath)
                    if (boot.runAsRoot || useSystemdPid1) add("--root")
                    if (useSystemdPid1) {
                        add("--pid1")
                        add("--env"); add("container=droidlinux")
                    }
                    if (!osManaged) {
                        add("--uid"); add(boot.uid.toString())
                        add("--gid"); add(boot.gid.toString())
                        add("--user"); add(boot.user)
                        add("--home"); add(boot.home)
                    }
                    add("--shell"); add(boot.shell)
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

            // 4. Attach logind-shim (Hybrid mode only; systemd mode runs real systemd-logind)
            //    and opt-in gdm-shim when the guest has GNOME Shell.
            val logindBin = File(nativeDir, "liblogindshim.so")
            val gdmBin = File(nativeDir, "libgdmshim.so")
            val guestHasGnome = osManaged &&
                (rootfs.guestPathExists("/usr/bin/gnome-shell") || rootfs.guestPathExists("/usr/sbin/gdm3"))
            val watchBusSock = if (useSystemdPid1) systemdBusSock else systemBusSock
            val needLogind = !useSystemdPid1 && logindBin.exists()
            val needGdm = guestHasGnome && gdmBin.exists() && (!useGdm3 || gpuCfg.path == "A")
            if (needLogind || needGdm) {
                Thread({
                    var attempts = 0
                    while (running && attempts < 200) {
                        if (watchBusSock.exists()) {
                            runCatching { Thread.sleep(100) }
                            if (!running) return@Thread
                            if (needLogind) {
                                appendLog("[service] Attaching logind-shim (auth_uid=$launchUid, mode=${if (osManaged) "dynamic" else "static"})")
                                spawn(
                                    "logind-shim",
                                    buildList {
                                        add(logindBin.absolutePath)
                                        add("--bus-socket"); add(watchBusSock.absolutePath)
                                        add("--uid"); add(launchUid.toString())
                                        add("--auth-uid"); add(launchUid.toString())
                                        add("--user"); add(launchUser)
                                        add("--run-dir"); add(runDir)
                                        add("--rootfs"); add(rootfs.rootfsDir.absolutePath)
                                        add("--shutdown-file"); add(powerMarker.absolutePath)
                                    },
                                    launchUid,
                                    launchGid,
                                )
                            }
                            if (needGdm) {
                                val switcherooOnly = useGdm3
                                appendLog(
                                    if (switcherooOnly) {
                                        "[service] Attaching SwitcherooControl helper (gdm3 owns org.gnome.DisplayManager)"
                                    } else {
                                        "[service] Attaching opt-in gdm-shim (guest has gnome-shell)"
                                    },
                                )
                                spawn(
                                    "gdm-shim",
                                    buildList {
                                        add(gdmBin.absolutePath)
                                        add("--bus-socket"); add(watchBusSock.absolutePath)
                                        if (switcherooOnly) {
                                            add("--switcheroo-only")
                                        } else if (useSystemdPid1) {
                                            add("--greetd-socket"); add("$runDir/guest-run/greetd.sock")
                                        }
                                        add("--run-dir"); add(runDir)
                                        add("--rootfs"); add(rootfs.rootfsDir.absolutePath)
                                        add("--auth-uid"); add(launchUid.toString())
                                        if (!switcherooOnly) {
                                            add("--ready-file"); add(gdmReadyMarker.absolutePath)
                                        }
                                        if (gpuCfg.path == "A" && gpuDeviceName.isNotBlank()) {
                                            add("--gpu-name"); add(gpuDeviceName)
                                        }
                                    },
                                    launchUid,
                                    launchGid,
                                )
                            }
                            return@Thread
                        }
                        attempts++
                        runCatching { Thread.sleep(100) }
                    }
                    if (running) {
                        appendLog("[service] No system_bus_socket detected; skipping bus shims")
                    }
                }, "bus-shim-watcher").start()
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
            var systemdLinesSeen = 0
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
                if (systemdBootstrapLog.exists()) {
                    val sdLines = runCatching { systemdBootstrapLog.readLines() }.getOrDefault(emptyList())
                    if (sdLines.size > systemdLinesSeen) {
                        sdLines.drop(systemdLinesSeen).forEach { appendLog("[linuxshim] $it") }
                        systemdLinesSeen = sdLines.size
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
                    appendLog("[service] Power action from logind-shim: $action")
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
        synchronized(childProcs) {
            childProcs.forEach { runCatching { it.destroy() } }
            childProcs.clear()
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
        const val EXTRA_BOOT_MODE = "boot_mode"
    }
}
