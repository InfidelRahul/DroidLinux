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
 *  - `files/run/` (`0700`: wayland-0, aaudio.sock, vaapi.sock, shm/, user-1000/, session.log)
 *  - `files/fakeroot.bin` (persisted fakeroot-shm metadata)
 *  - Scoped SAF `~/Android` folder URI preference
 */
class RootfsManager(private val context: Context) {
    val baseDir: File = context.filesDir
    val lowerDir: File = File(baseDir, "lower")
    val profilesDir: File = File(baseDir, "profiles")
    val runDir: File = File(baseDir, "run")
    val sessionLogFile: File = File(runDir, "session.log")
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
        val upper = activeUpperDir()
        upper.mkdirs()
        val upperTmp = File(upper, "tmp").apply { mkdirs() }
        runCatching { Os.chmod(runDir.absolutePath, 0x1c0) } // 0700
        runCatching { Os.chmod(xdg.absolutePath, 0x1c0) }    // 0700
        runCatching { Os.chmod(upperTmp.absolutePath, 0x3ff) } // 1777
        // Ensure OverlayFS upper dirs exist for DNS sync and apt/dpkg operations.
        listOf(
            "etc",
            "var/log/apt",
            "var/lib/apt/lists/partial",
            "var/cache/apt/archives/partial",
            "var/lib/dpkg/updates",
            "var/lib/dpkg/triggers",
        ).forEach { File(upper, it).mkdirs() }
    }

    fun isRootfsReady(): Boolean = hasShellIn(lowerDir)

    private fun hasShellIn(dir: File): Boolean = listOf(
        File(dir, "bin/bash"),
        File(dir, "usr/bin/bash"),
        File(dir, "bin/sh"),
        File(dir, "usr/bin/sh"),
    ).any { it.exists() || runCatching { Os.lstat(it.absolutePath) != null }.getOrDefault(false) }

    fun savedAndroidFolderUri(): String? = prefs.getString(KEY_SAF_URI, null)

    fun saveAndroidFolderUri(uri: Uri) {
        prefs.edit().putString(KEY_SAF_URI, uri.toString()).apply()
    }

    fun savedAndroidFolderPath(): String {
        return File(baseDir, "shared-android").apply { mkdirs() }.absolutePath
    }

    fun resetActiveProfile(): Boolean {
        val upper = activeUpperDir()
        return runCatching { NativeBridge.nativeResetOverlay(upper.absolutePath) }
            .getOrElse {
                upper.deleteRecursively()
                upper.mkdirs()
            }
    }

    fun readSessionLogTail(maxLines: Int = 14): String {
        if (!sessionLogFile.exists()) return ""
        return runCatching {
            sessionLogFile.readLines().takeLast(maxLines).joinToString("\n")
        }.getOrDefault("")
    }

    fun readFullSessionLog(): String {
        if (!sessionLogFile.exists()) return "No session log recorded yet."
        return runCatching { sessionLogFile.readText() }.getOrDefault("Unable to read session.log")
    }

    /**
     * Stream-extract a user-supplied Ubuntu archive (`.tar`, `.tar.gz`, `.tar.xz`)
     * in-process inside `libdesktop_host.so` (pure Rust `lzma-rust2`/`flate2`/`tar`),
     * hoist any single top-level wrapper folder, and prepare guest runtime config.
     */
    fun importRootfsTarball(
        uri: Uri,
        onStatus: (String) -> Unit,
        onProgress: (String) -> Unit,
    ): Result<Unit> = runCatching {
        ensureRuntimeDirs()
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
            hoistWrapperDirectoryIfNeeded()
            applyMinimalGuestPrep()
            onProgress("Done")
        } finally {
            stagedArchive.delete()
            progressFile.delete()
        }
    }

    /** If a tarball unpacked into a single wrapper directory (e.g. `ubuntu-26.04/`), hoist it. */
    private fun hoistWrapperDirectoryIfNeeded() {
        if (hasShellIn(lowerDir)) return
        val children = lowerDir.listFiles().orEmpty()
        if (children.size == 1 && children[0].isDirectory && hasShellIn(children[0])) {
            val wrapper = children[0]
            wrapper.listFiles()?.forEach { child ->
                child.renameTo(File(lowerDir, child.name))
            }
            wrapper.delete()
        }
    }

    /** Ensures DroidLinux guest directories, ubuntu user, nosnap pin, DNS, and self-diagnosing session script exist. */
    fun applyMinimalGuestPrep(outputWidth: Int = 0, outputHeight: Int = 0) {
        listOf(
            "proc",
            "sys",
            "dev/shm",
            "run/dbus",
            "run/android-bridge",
            "run/user/1000",
            "tmp",
            "home/ubuntu",
            "home/ubuntu/Android",
            "etc/apt/preferences.d",
            "usr/local/bin",
        ).forEach { File(lowerDir, it).mkdirs() }

        val passwd = File(lowerDir, "etc/passwd")
        if (passwd.exists() && !passwd.readText().contains("ubuntu:")) {
            passwd.appendText("ubuntu:x:1000:1000:Ubuntu Desktop:/home/ubuntu:/bin/bash\n")
        }
        val group = File(lowerDir, "etc/group")
        if (group.exists() && !group.readText().contains("ubuntu:")) {
            group.appendText("ubuntu:x:1000:\n")
        }
        val nosnap = File(lowerDir, "etc/apt/preferences.d/nosnap.pref")
        if (!nosnap.exists()) {
            nosnap.writeText("Package: snapd\nPin: release a=*\nPin-Priority: -10\n")
        }
        val resolv = File(lowerDir, "etc/resolv.conf")
        if (!resolv.exists()) {
            resolv.writeText("# Generated by DroidLinux\nnameserver 8.8.8.8\nnameserver 1.1.1.1\n")
        }

        // Install package checker/installer helper from bundled asset (single source of truth).
        val pkgChecker = File(lowerDir, "usr/local/bin/droidlinux-check-packages")
        runCatching {
            context.assets.open("droidlinux-check-packages.sh").use { input ->
                FileOutputStream(pkgChecker).use { output -> input.copyTo(output) }
            }
            Os.chmod(pkgChecker.absolutePath, 0x1ed) // 0755
        }

        val dummyModeLine = if (outputWidth > 0 && outputHeight > 0) {
            """export MUTTER_DEBUG_DUMMY_MODE_SPECS="${outputWidth}x${outputHeight}""""
        } else {
            ""
        }
        // Always refresh the session launcher so upgrades fix previous installs cleanly.
        val launcher = File(lowerDir, "usr/local/bin/droidlinux-gnome-session")
        launcher.writeText(
            """#!/bin/bash
set -u
export PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
export HOME=/home/ubuntu
export USER=ubuntu
export LOGNAME=ubuntu
export XDG_RUNTIME_DIR="${'$'}{XDG_RUNTIME_DIR:-/run/user/1000}"
export XDG_DATA_DIRS="${'$'}{XDG_DATA_DIRS:-/usr/local/share:/usr/share}"
export WAYLAND_DISPLAY="${'$'}{WAYLAND_DISPLAY:-/run/android-bridge/wayland-0}"
export XDG_SESSION_TYPE=wayland
export XDG_CURRENT_DESKTOP=GNOME
export GDK_BACKEND=wayland
export GDK_DEBUG=no-portals
export NO_AT_BRIDGE=1
export GTK_A11Y=none
export GTK_USE_PORTAL=0
export ADW_DISABLE_PORTAL=1
export DBUS_SYSTEM_BUS_ADDRESS="unix:path=/run/android-bridge/system_bus_socket"
export LIBGL_ALWAYS_SOFTWARE=1
export GSK_RENDERER=cairo
$dummyModeLine
export G_MESSAGES_DEBUG="libmutter,St,gnome-shell,mdk"
unset DISPLAY SESSION_MANAGER

echo "[session] shell started"
UID_VAL="$(id -u 2>/dev/null || true)"
GID_VAL="$(id -g 2>/dev/null || true)"
echo "[session] uid=${'$'}UID_VAL gid=${'$'}GID_VAL wayland=${'$'}WAYLAND_DISPLAY xdg=${'$'}XDG_RUNTIME_DIR"
if [ -z "${'$'}UID_VAL" ]; then
    ls -la /usr/bin/id /usr/lib/cargo/bin/coreutils/id 2>&1 || true
fi
mkdir -p "${'$'}XDG_RUNTIME_DIR" /run/dbus /run/android-bridge
chmod 0700 "${'$'}XDG_RUNTIME_DIR"

SYS_BUS_PID=""
cleanup_session() {
    if [ -n "${'$'}SYS_BUS_PID" ]; then
        kill "${'$'}SYS_BUS_PID" 2>/dev/null || true
    fi
}
trap cleanup_session EXIT INT TERM

SYS_BUS_SOCK="/run/android-bridge/system_bus_socket"
SYS_BUS_CONF="/run/android-bridge/system-bus.conf"
rm -f "${'$'}SYS_BUS_SOCK" /run/dbus/system_bus_socket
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
    i=0
    while [ "${'$'}i" -lt 40 ]; do
        [ -S "${'$'}SYS_BUS_SOCK" ] && break
        sleep 0.05
        i=${'$'}((i + 1))
    done
    if [ -S "${'$'}SYS_BUS_SOCK" ]; then
        ln -sf "${'$'}SYS_BUS_SOCK" /run/dbus/system_bus_socket 2>/dev/null || true
        echo "[session] system dbus-daemon ready at ${'$'}SYS_BUS_SOCK (pid=${'$'}SYS_BUS_PID)"
    else
        echo "[session] WARNING: system dbus-daemon socket did not appear at ${'$'}SYS_BUS_SOCK"
    fi
else
    echo "[session] WARNING: dbus-daemon missing; system bus unavailable"
fi

if [ ! -S "${'$'}WAYLAND_DISPLAY" ]; then
    echo "[session] ERROR: Wayland socket missing at ${'$'}WAYLAND_DISPLAY"
    ls -la /run/android-bridge 2>&1 || true
    exit 10
fi

if [ -f /etc/os-release ]; then
    grep -E '^(PRETTY_NAME|VERSION)=' /etc/os-release || true
fi

echo "[session] asset_diag:"
ls -la /usr/lib/aarch64-linux-gnu/gdk-pixbuf-2.0/*/loaders.cache /usr/lib/aarch64-linux-gnu/gdk-pixbuf-2.0/*/loaders /usr/share/mime/mime.cache /usr/share/glycin-loaders/2+/conf.d 2>&1 || true
echo "[session] loaders.cache:"
cat /usr/lib/aarch64-linux-gnu/gdk-pixbuf-2.0/*/loaders.cache 2>&1 || true
echo "[session] glycin-svg.conf:"
cat /usr/share/glycin-loaders/2+/conf.d/glycin-svg.conf 2>&1 || true
echo "[session] adwaita_actions:"
ls /usr/share/icons/Adwaita/symbolic/actions 2>&1 | head -n 8 || true
command -v bwrap gdk-pixbuf-query-loaders update-mime-database gdb 2>&1 || true
dpkg-query -W librsvg2-common libgdk-pixbuf2.0-bin libgdk-pixbuf-2.0-0 shared-mime-info adwaita-icon-theme yaru-theme-icon glycin-loaders libglycin-2-0 2>&1 || true

if command -v gsettings >/dev/null 2>&1; then
    if gsettings list-schemas 2>/dev/null | grep -qx 'org.gnome.shell'; then
        echo "[session] schemas OK: org.gnome.shell present"
    else
        echo "[session] WARNING: org.gnome.shell schema missing; recompiling /usr/share/glib-2.0/schemas"
        ls -la /usr/share/glib-2.0/schemas/gschemas.compiled /usr/share/glib-2.0/schemas/org.gnome.shell* 2>&1 || true
        if command -v glib-compile-schemas >/dev/null 2>&1; then
            glib-compile-schemas /usr/share/glib-2.0/schemas 2>&1 || true
        fi
        if gsettings list-schemas 2>/dev/null | grep -qx 'org.gnome.shell'; then
            echo "[session] schemas repaired: org.gnome.shell present"
        else
            echo "[session] ERROR: org.gnome.shell still missing after recompile"
        fi
    fi
fi

if command -v gnome-shell >/dev/null 2>&1; then
    echo "[session] $(gnome-shell --version 2>&1 || echo 'gnome-shell version unknown')"
    HELP_OUT="$(gnome-shell --help 2>&1 || true)"
    GS_ARGS=""
    if printf '%s' "${'$'}HELP_OUT" | grep -q -- '--headless' && \
       { [ -x /usr/libexec/mutter-devkit ] || command -v mutter-devkit >/dev/null 2>&1; }; then
        # Omit --virtual-monitor so mutter-devkit's RecordVirtual() becomes the
        # primary monitor (Meta-0 at 0,0) with top bar, dock, and Overview.
        GS_MODE="headless-devkit"
        GS_ARGS="--headless"
        if printf '%s' "${'$'}HELP_OUT" | grep -q -- '--no-x11'; then
            GS_ARGS="${'$'}GS_ARGS --no-x11"
        fi
        if printf '%s' "${'$'}HELP_OUT" | grep -q -- '--wayland-display'; then
            GS_ARGS="${'$'}GS_ARGS --wayland-display wayland-1"
        fi
    elif printf '%s' "${'$'}HELP_OUT" | grep -q -- '--devkit'; then
        GS_MODE="direct"
        if [ -x /usr/libexec/mutter-devkit ] || command -v mutter-devkit >/dev/null 2>&1; then
            GS_ARGS="--devkit --wayland"
            if printf '%s' "${'$'}HELP_OUT" | grep -q -- '--no-x11'; then
                GS_ARGS="${'$'}GS_ARGS --no-x11"
            fi
            if printf '%s' "${'$'}HELP_OUT" | grep -q -- '--wayland-display'; then
                GS_ARGS="${'$'}GS_ARGS --wayland-display wayland-1"
            fi
        else
            echo "[session] WARNING: gnome-shell supports --devkit (GNOME 49+), but mutter-devkit is missing."
            echo "[session] Install with: /usr/local/bin/droidlinux-check-packages"
            if [ -x /usr/local/bin/droidlinux-check-packages ]; then
                /usr/local/bin/droidlinux-check-packages --check-only 2>&1 || true
            fi
            ls -la /usr/libexec/mutter* 2>&1 || true
            if printf '%s' "${'$'}HELP_OUT" | grep -q -- '--nested'; then
                GS_ARGS="--nested --wayland"
            fi
        fi
    elif printf '%s' "${'$'}HELP_OUT" | grep -q -- '--nested'; then
        GS_MODE="direct"
        GS_ARGS="--nested --wayland"
    fi

    if [ -n "${'$'}GS_ARGS" ]; then
        echo "[session] Launching gnome-shell (${'$'}{GS_MODE:-direct}) ${'$'}GS_ARGS"
        if command -v dbus-run-session >/dev/null 2>&1; then
            dbus-run-session -- /bin/bash -c '
                PW_PID=""
                WP_PID=""
                GS_PID=""
                MDK_PID=""
                cleanup_session_children() {
                    if [ -n "${'$'}MDK_PID" ]; then kill "${'$'}MDK_PID" 2>/dev/null || true; fi
                    if [ -n "${'$'}GS_PID" ]; then kill "${'$'}GS_PID" 2>/dev/null || true; fi
                    if [ -n "${'$'}WP_PID" ]; then kill "${'$'}WP_PID" 2>/dev/null || true; fi
                    if [ -n "${'$'}PW_PID" ]; then kill "${'$'}PW_PID" 2>/dev/null || true; fi
                }
                trap cleanup_session_children EXIT INT TERM
                MODE="${'$'}1"
                shift
                rm -f "${'$'}XDG_RUNTIME_DIR/pipewire-0" "${'$'}XDG_RUNTIME_DIR/pipewire-0.lock" \
                      "${'$'}XDG_RUNTIME_DIR/pipewire-0-manager" "${'$'}XDG_RUNTIME_DIR/pipewire-0-manager.lock"
                if command -v pipewire >/dev/null 2>&1; then
                    pipewire &
                    PW_PID=${'$'}!
                    j=0
                    while [ "${'$'}j" -lt 40 ]; do
                        [ -S "${'$'}XDG_RUNTIME_DIR/pipewire-0" ] && break
                        sleep 0.05
                        j=${'$'}((j + 1))
                    done
                    if [ -S "${'$'}XDG_RUNTIME_DIR/pipewire-0" ]; then
                        echo "[session] pipewire ready at ${'$'}XDG_RUNTIME_DIR/pipewire-0 (pid=${'$'}PW_PID)"
                    else
                        echo "[session] WARNING: pipewire-0 socket did not appear"
                    fi
                    if command -v wireplumber >/dev/null 2>&1; then
                        wireplumber &
                        WP_PID=${'$'}!
                        sleep 0.1
                        echo "[session] wireplumber started (pid=${'$'}WP_PID)"
                    fi
                else
                    echo "[session] WARNING: pipewire binary missing"
                fi
                if [ "${'$'}MODE" = "headless-devkit" ]; then
                    gnome-shell "${'$'}@" &
                    GS_PID=${'$'}!
                    echo "[session] waiting for gnome-shell D-Bus ScreenCast/RemoteDesktop (pid=${'$'}GS_PID)"
                    READY=0
                    k=0
                    while [ "${'$'}k" -lt 40 ]; do
                        if ! kill -0 "${'$'}GS_PID" 2>/dev/null; then
                            wait "${'$'}GS_PID" || GS_RC=${'$'}?
                            echo "[session] ERROR: gnome-shell exited early (rc=${'$'}{GS_RC:-0})"
                            exit "${'$'}{GS_RC:-1}"
                        fi
                        if command -v gdbus >/dev/null 2>&1; then
                            if gdbus call --session --dest org.gnome.Mutter.ScreenCast \
                                --object-path /org/gnome/Mutter/ScreenCast \
                                --method org.freedesktop.DBus.Peer.Ping >/dev/null 2>&1 && \
                               gdbus call --session --dest org.gnome.Mutter.RemoteDesktop \
                                --object-path /org/gnome/Mutter/RemoteDesktop \
                                --method org.freedesktop.DBus.Peer.Ping >/dev/null 2>&1; then
                                READY=1
                                break
                            fi
                        elif [ -S "${'$'}XDG_RUNTIME_DIR/wayland-1" ]; then
                            READY=1
                            break
                        fi
                        sleep 0.2
                        k=${'$'}((k + 1))
                    done
                    if [ "${'$'}READY" -eq 1 ]; then
                        echo "[session] gnome-shell headless ready; starting mutter-devkit viewer"
                    else
                        echo "[session] WARNING: ScreenCast/RemoteDesktop ping timed out"
                    fi
                    RD_OUT=""
                    SC_OUT=""
                    if command -v gdbus >/dev/null 2>&1; then
                        echo "[session] probe RemoteDesktop.GetAll (before mdk):"
                        RD_OUT="$(gdbus call --session --timeout 3 \
                            --dest org.gnome.Mutter.RemoteDesktop \
                            --object-path /org/gnome/Mutter/RemoteDesktop \
                            --method org.freedesktop.DBus.Properties.GetAll org.gnome.Mutter.RemoteDesktop 2>&1 || true)"
                        echo "[session] RemoteDesktop.GetAll -> ${'$'}RD_OUT"
                        echo "[session] probe ScreenCast.GetAll (before mdk):"
                        SC_OUT="$(gdbus call --session --timeout 3 \
                            --dest org.gnome.Mutter.ScreenCast \
                            --object-path /org/gnome/Mutter/ScreenCast \
                            --method org.freedesktop.DBus.Properties.GetAll org.gnome.Mutter.ScreenCast 2>&1 || true)"
                        echo "[session] ScreenCast.GetAll -> ${'$'}SC_OUT"
                        DL_TRIG=0
                        [ "${'$'}READY" -ne 1 ] && DL_TRIG=1
                        case "${'$'}RD_OUT ${'$'}SC_OUT" in
                            *Timeout*|*ServiceUnknown*|*Error:*) DL_TRIG=1 ;;
                        esac
                        if [ "${'$'}DL_TRIG" -eq 1 ]; then
                            echo "[session] DL_ENTER ready=${'$'}READY gs_pid=${'$'}GS_PID"
                            SC_LINE=""
                            IFS= read -r SC_LINE < "/proc/${'$'}GS_PID/syscall" 2>/dev/null || true
                            [ -z "${'$'}SC_LINE" ] && SC_LINE=unreadable
                            WCHAN=""
                            IFS= read -r WCHAN < "/proc/${'$'}GS_PID/wchan" 2>/dev/null || true
                            [ -z "${'$'}WCHAN" ] && WCHAN=unreadable
                            echo "[session] DEADLOCK gs_pid=${'$'}GS_PID ready=${'$'}READY wchan=${'$'}WCHAN syscall=${'$'}SC_LINE"
                            set -- ${'$'}SC_LINE
                            NR="${'$'}{1:-}"
                            ARG0="${'$'}{2:-}"
                            PC="${'$'}{9:-}"
                            echo "[session] DL_STEP=procs"
                            for p in /proc/[0-9]*; do
                                [ -r "${'$'}p/status" ] || continue
                                pcomm=""
                                IFS= read -r pcomm < "${'$'}p/comm" 2>/dev/null || true
                                [ -z "${'$'}pcomm" ] && pcomm="?"
                                pppid=""
                                while IFS= read -r sline; do
                                    case "${'$'}sline" in
                                        PPid:*) pppid="${'$'}sline"; break ;;
                                    esac
                                done < "${'$'}p/status" 2>/dev/null || true
                                pwch=""
                                IFS= read -r pwch < "${'$'}p/wchan" 2>/dev/null || true
                                [ -z "${'$'}pwch" ] && pwch="?"
                                psysc=""
                                IFS= read -r psysc < "${'$'}p/syscall" 2>/dev/null || true
                                [ -z "${'$'}psysc" ] && psysc="?"
                                pcmd=""
                                if [ -r "${'$'}p/cmdline" ]; then
                                    while IFS= read -r -d "" arg; do
                                        pcmd="${'$'}{pcmd}${'$'}{arg} "
                                    done < "${'$'}p/cmdline" 2>/dev/null || true
                                fi
                                echo "[session]   proc pid=${'$'}{p#/proc/} ${'$'}pppid comm=${'$'}pcomm wchan=${'$'}pwch syscall=${'$'}psysc cmd=${'$'}pcmd"
                            done
                            echo "[session] DL_STEP=gs_pc_map pc=${'$'}PC"
                            if [ -n "${'$'}PC" ] && [ -r "/proc/${'$'}GS_PID/maps" ]; then
                                case "${'$'}PC" in
                                    0x*)
                                        while IFS= read -r mline; do
                                            mrange="${'$'}{mline%% *}"
                                            case "${'$'}mrange" in
                                                *[!0-9a-fA-F-]*|"") continue ;;
                                                *-*) ;;
                                                *) continue ;;
                                            esac
                                            mstart="0x${'$'}{mrange%%-*}"
                                            mend="0x${'$'}{mrange##*-}"
                                            if [ ${'$'}((PC)) -ge ${'$'}((mstart)) ] && [ ${'$'}((PC)) -lt ${'$'}((mend)) ]; then
                                                moff=${'$'}((PC - mstart))
                                                printf "[session] GS_PC_MAP: %s (off=0x%x)\n" "${'$'}mline" "${'$'}moff"
                                            fi
                                        done < "/proc/${'$'}GS_PID/maps"
                                        ;;
                                esac
                            fi
                            echo "[session] DL_STEP=gs_threads"
                            for t in "/proc/${'$'}GS_PID/task/"*; do
                                [ -d "${'$'}t" ] || continue
                                tcomm=""
                                IFS= read -r tcomm < "${'$'}t/comm" 2>/dev/null || true
                                [ -z "${'$'}tcomm" ] && tcomm="?"
                                twch=""
                                IFS= read -r twch < "${'$'}t/wchan" 2>/dev/null || true
                                [ -z "${'$'}twch" ] && twch="?"
                                tsysc=""
                                IFS= read -r tsysc < "${'$'}t/syscall" 2>/dev/null || true
                                [ -z "${'$'}tsysc" ] && tsysc="?"
                                echo "[session]   tid=${'$'}{t##*/} comm=${'$'}tcomm wchan=${'$'}twch syscall=${'$'}tsysc"
                            done
                            echo "[session] DL_STEP=blocked_fd"
                            FD_TARGET=""
                            if { [ "${'$'}NR" = "63" ] || [ "${'$'}NR" = "207" ] || [ "${'$'}NR" = "212" ]; } && [ -n "${'$'}ARG0" ]; then
                                FD_DEC=${'$'}((ARG0))
                                FD_TARGET="$(readlink "/proc/${'$'}GS_PID/fd/${'$'}FD_DEC" 2>/dev/null || echo unreadable)"
                                echo "[session] BLOCKED_FD nr=${'$'}NR fd=${'$'}FD_DEC (${'$'}ARG0) target=${'$'}FD_TARGET"
                            fi
                            echo "[session] DL_STEP=gs_fds"
                            NL="
"
                            if [ -d "/proc/${'$'}GS_PID/fd" ]; then
                                FD_LIST="$(ls -l "/proc/${'$'}GS_PID/fd" 2>/dev/null || true)"
                                OLD_IFS="${'$'}IFS"
                                IFS="${'$'}NL"
                                for fline in ${'$'}FD_LIST; do
                                    case "${'$'}fline" in
                                        *pipe:*|*eventfd*|*socket:*)
                                            echo "[session]   ${'$'}fline"
                                            ;;
                                    esac
                                done
                                IFS="${'$'}OLD_IFS"
                            fi
                            case "${'$'}FD_TARGET" in
                                pipe:*|socket:*)
                                    echo "[session] DL_STEP=holders target=${'$'}FD_TARGET"
                                    for p in /proc/[0-9]*; do
                                        [ -d "${'$'}p/fd" ] || continue
                                        pcomm=""
                                        IFS= read -r pcomm < "${'$'}p/comm" 2>/dev/null || true
                                        [ -z "${'$'}pcomm" ] && pcomm="?"
                                        FD_LIST="$(ls -l "${'$'}p/fd" 2>/dev/null || true)"
                                        OLD_IFS="${'$'}IFS"
                                        IFS="${'$'}NL"
                                        for fline in ${'$'}FD_LIST; do
                                            case "${'$'}fline" in
                                                *"${'$'}FD_TARGET"*)
                                                    echo "[session]   holder pid=${'$'}{p#/proc/} comm=${'$'}pcomm ${'$'}fline"
                                                    ;;
                                            esac
                                        done
                                        IFS="${'$'}OLD_IFS"
                                    done
                                    ;;
                            esac
                            echo "[session] DL_DONE exiting 99"
                            exit 99
                        else
                            echo "[session] DL_SKIPPED ready=${'$'}READY"
                        fi
                    fi
                    MDK_BIN="/usr/libexec/mutter-devkit"
                    [ -x "${'$'}MDK_BIN" ] || MDK_BIN="$(command -v mutter-devkit || true)"
                    echo "[session] mutter-devkit --help:"
                    "${'$'}MDK_BIN" --help 2>&1 || true
                    echo "[session] starting mutter-devkit"
                    "${'$'}MDK_BIN" &
                    MDK_PID=${'$'}!
                    (
                        sleep 2
                        if kill -0 "${'$'}GS_PID" 2>/dev/null; then
                            echo "[session] gs_health(+2s): alive pid=${'$'}GS_PID stat=$(cat "/proc/${'$'}GS_PID/stat" 2>/dev/null || echo unknown)"
                        else
                            echo "[session] gs_health(+2s): EXITED pid=${'$'}GS_PID"
                        fi
                        if command -v gdbus >/dev/null 2>&1; then
                            echo "[session] gs_ping(+2s) ScreenCast:"
                            gdbus call --session --timeout 3 \
                                --dest org.gnome.Mutter.ScreenCast \
                                --object-path /org/gnome/Mutter/ScreenCast \
                                --method org.freedesktop.DBus.Peer.Ping 2>&1 || true
                            echo "[session] gs_ping(+2s) RemoteDesktop:"
                            gdbus call --session --timeout 3 \
                                --dest org.gnome.Mutter.RemoteDesktop \
                                --object-path /org/gnome/Mutter/RemoteDesktop \
                                --method org.freedesktop.DBus.Peer.Ping 2>&1 || true
                            echo "[session] gs_ping(+2s) Shell:"
                            gdbus call --session --timeout 3 \
                                --dest org.gnome.Shell \
                                --object-path /org/gnome/Shell \
                                --method org.freedesktop.DBus.Peer.Ping 2>&1 || true
                        fi
                    ) &
                    MDK_RC=0
                    wait "${'$'}MDK_PID" || MDK_RC=${'$'}?
                    echo "[session] mutter-devkit exited rc=${'$'}MDK_RC"
                    if kill -0 "${'$'}GS_PID" 2>/dev/null; then
                        echo "[session] gnome-shell still alive pid=${'$'}GS_PID after mdk exit"
                    else
                        GS_RC=0
                        wait "${'$'}GS_PID" || GS_RC=${'$'}?
                        echo "[session] gnome-shell exited rc=${'$'}GS_RC"
                    fi
                    exit "${'$'}MDK_RC"
                fi
                GS_RC=0
                gnome-shell "${'$'}@" || GS_RC=${'$'}?
                exit "${'$'}GS_RC"
            ' droidlinux-session "${'$'}{GS_MODE:-direct}" ${'$'}GS_ARGS
        else
            echo "[session] WARNING: dbus-run-session missing; starting gnome-shell directly"
            gnome-shell ${'$'}GS_ARGS
        fi
        exit ${'$'}?
    fi

    echo "[session] Supported gnome-shell flags:"
    printf '%s\n' "${'$'}HELP_OUT"
    if command -v weston >/dev/null 2>&1; then
        echo "[session] Falling back to weston --backend=wayland-backend.so"
        exec weston --backend=wayland-backend.so
    fi
    echo "[session] ERROR: No supported nested GNOME backend available (install mutter-dev-bin for Ubuntu 26.04)."
    exit 12
fi

if command -v weston >/dev/null 2>&1; then
    echo "[session] gnome-shell not found; launching weston fallback"
    exec weston --backend=wayland-backend.so
fi

echo "[session] ERROR: gnome-shell is not installed in this rootfs."
echo "[session] Found /usr/bin/bash=$(command -v bash || echo missing), dbus-run-session=$(command -v dbus-run-session || echo missing)"
if [ -x /usr/local/bin/droidlinux-check-packages ]; then
    /usr/local/bin/droidlinux-check-packages --check-only 2>&1 || true
fi
echo "[session] Install required packages as virtual root with: /usr/local/bin/droidlinux-check-packages"
exit 11
""",
        )
        runCatching { Os.chmod(launcher.absolutePath, 0x1ed) } // 0755
    }

    companion object {
        private const val KEY_PROFILE = "active_profile"
        private const val KEY_SAF_URI = "saf_android_uri"
    }
}
