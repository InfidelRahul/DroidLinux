package dev.ubuntu.desktop

import android.content.Context
import android.net.Uri
import android.system.Os
import java.io.File
import java.io.FileOutputStream
import java.util.concurrent.atomic.AtomicBoolean

/**
 * Distro-agnostic boot configuration resolved directly from the deployed RW rootfs:
 *  - `/etc/droidlinux/boot.conf` (highest priority, optional)
 *  - `/etc/os-release` (`PRETTY_NAME` / `NAME`)
 *  - `/etc/passwd` (first non-system user with uid in `1000..65533`, else `root:0`)
 *  - Generic entrypoint fallback (`/usr/local/bin/droidlinux-session`, existing
 *    `/usr/local/bin/droidlinux-gnome-session`, `/sbin/init`, or shell)
 */
data class AutoLoginConfig(
    val user: String,
    val sessionCmd: String,
    val greeterCmd: String,
    val greeterUser: String,
    val pamService: String,
)

data class OsBootConfig(
    val name: String,
    val initCmd: List<String>,
    val user: String,
    val uid: Int,
    val gid: Int,
    val home: String,
    val shell: String,
    val extraEnv: List<String>,
    val runAsRoot: Boolean,
)

/**
 * Manages DroidLinux app-private directories and the direct RW guest rootfs:
 *  - `files/lower/` (direct read-write guest OS rootfs on disk; path kept for seamless upgrades)
 *  - `files/run/` (`0700`: wayland-0, aaudio.sock, vaapi.sock, shm/, user-<uid>/, session.log)
 *  - `files/fakeroot.bin` (persisted fakeroot-shm metadata)
 *  - Scoped SAF `~/Android` folder URI preference
 */
class RootfsManager(private val context: Context) {
    val baseDir: File = context.filesDir
    val lowerDir: File = File(baseDir, "lower")
    val rootfsDir: File get() = lowerDir
    val runDir: File = File(baseDir, "run")
    val sessionLogFile: File = File(runDir, "session.log")
    val fakerootFile: File = File(baseDir, "fakeroot.bin")
    private val prefs = context.getSharedPreferences("droidlinux", Context.MODE_PRIVATE)

    fun ensureRuntimeDirs(uid: Int = 1000) {
        runDir.mkdirs()
        File(runDir, "shm").mkdirs()
        val xdg = File(runDir, "user-$uid").apply { mkdirs() }
        rootfsDir.mkdirs()
        val rootfsTmp = File(rootfsDir, "tmp").apply { mkdirs() }
        File(rootfsDir, "etc").mkdirs() // needed for dynamic DNS resolv.conf sync
        runCatching { Os.chmod(runDir.absolutePath, 0x1c0) }    // 0700
        runCatching { Os.chmod(xdg.absolutePath, 0x1c0) }       // 0700
        runCatching { Os.chmod(rootfsTmp.absolutePath, 0x3ff) } // 1777
    }

    fun isRootfsReady(): Boolean = hasShellIn(rootfsDir)

    private fun hasShellIn(dir: File): Boolean = listOf(
        File(dir, "bin/bash"),
        File(dir, "usr/bin/bash"),
        File(dir, "bin/sh"),
        File(dir, "usr/bin/sh"),
        File(dir, "sbin/init"),
    ).any { it.exists() || runCatching { Os.lstat(it.absolutePath) != null }.getOrDefault(false) }

    fun savedAndroidFolderUri(): String? = prefs.getString(KEY_SAF_URI, null)

    fun saveAndroidFolderUri(uri: Uri) {
        prefs.edit().putString(KEY_SAF_URI, uri.toString()).apply()
    }

    fun savedAndroidFolderPath(): String {
        return File(baseDir, "shared-android").apply { mkdirs() }.absolutePath
    }

    fun clearRootfs(): Boolean {
        fakerootFile.delete()
        return runCatching { NativeBridge.nativeResetOverlay(rootfsDir.absolutePath) }
            .getOrElse {
                rootfsDir.deleteRecursively()
                rootfsDir.mkdirs()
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

    /** Resolve a file path directly inside the deployed RW rootfs on disk. */
    private fun overlayFile(guestPath: String): File? {
        val rel = guestPath.removePrefix("/")
        val candidate = File(rootfsDir, rel)
        return candidate.takeIf { it.isFile }
    }

    fun guestPathExists(guestPath: String): Boolean {
        val rel = guestPath.removePrefix("/")
        val candidate = File(rootfsDir, rel)
        return candidate.exists() || runCatching { Os.lstat(candidate.absolutePath) != null }.getOrDefault(false)
    }

    private fun overlayPathExists(guestPath: String): Boolean = guestPathExists(guestPath)

    /**
     * Reads `/etc/droidlinux/boot.conf` if provided by the OS image, otherwise auto-detects
     * OS name (`/etc/os-release`), default user (`/etc/passwd`), and boot entrypoint.
     */
    fun resolveBootConfig(): OsBootConfig {
        val confFile = overlayFile("/etc/droidlinux/boot.conf")
        val conf = parseKeyValueFile(confFile)
        val extraEnv = parseMultiKeyValue(confFile, "ENV")
        val osRel = parseKeyValueFile(overlayFile("/etc/os-release"))

        val detectedName = conf["NAME"]
            ?.takeIf { it.isNotBlank() }
            ?: osRel["PRETTY_NAME"]?.takeIf { it.isNotBlank() }
            ?: osRel["NAME"]?.takeIf { it.isNotBlank() }
            ?: "Linux"

        val detectedUser = detectDefaultUser()
        val user = conf["USER"]?.takeIf { it.isNotBlank() } ?: detectedUser.user
        val uid = conf["UID"]?.toIntOrNull() ?: detectedUser.uid
        val gid = conf["GID"]?.toIntOrNull() ?: detectedUser.gid
        val home = conf["HOME"]?.takeIf { it.isNotBlank() } ?: detectedUser.home
        val shell = conf["SHELL"]?.takeIf { it.isNotBlank() } ?: detectedUser.shell
        val runAsRoot = conf["ROOT"]?.let { it == "1" || it.equals("true", ignoreCase = true) }
            ?: (uid == 0)

        val initCmd = conf["INIT"]
            ?.takeIf { it.isNotBlank() }
            ?.let(::splitCommand)
            ?.takeIf { it.isNotEmpty() }
            ?: detectDefaultInit(shell)

        return OsBootConfig(
            name = detectedName,
            initCmd = initCmd,
            user = user,
            uid = uid,
            gid = gid,
            home = home,
            shell = shell,
            extraEnv = extraEnv,
            runAsRoot = runAsRoot,
        )
    }

    private data class DetectedUser(
        val user: String,
        val uid: Int,
        val gid: Int,
        val home: String,
        val shell: String,
    )

    private fun detectDefaultUser(): DetectedUser {
        val defaultShell = when {
            overlayPathExists("/bin/bash") || overlayPathExists("/usr/bin/bash") -> "/bin/bash"
            else -> "/bin/sh"
        }
        val passwd = overlayFile("/etc/passwd")
        if (passwd != null) {
            runCatching {
                passwd.useLines { lines ->
                    for (line in lines) {
                        if (line.isBlank() || line.startsWith("#")) continue
                        val parts = line.split(':')
                        if (parts.size < 6) continue
                        val uid = parts[2].toIntOrNull() ?: continue
                        val gid = parts[3].toIntOrNull() ?: uid
                        if (uid in 1000..65533) {
                            val userShell = parts.getOrNull(6)?.takeIf { it.startsWith("/") } ?: defaultShell
                            return DetectedUser(
                                parts[0],
                                uid,
                                gid,
                                parts[5].ifBlank { "/home/${parts[0]}" },
                                userShell,
                            )
                        }
                    }
                }
            }
        }
        return DetectedUser("root", 0, 0, "/root", defaultShell)
    }

    private fun detectDefaultInit(shell: String): List<String> {
        val preferredShell = shell.takeIf { overlayPathExists(it) }
            ?: if (overlayPathExists("/bin/bash") || overlayPathExists("/usr/bin/bash")) "/bin/bash" else "/bin/sh"
        return when {
            overlayPathExists("/usr/local/bin/droidlinux-session") ->
                listOf(preferredShell, "/usr/local/bin/droidlinux-session")
            overlayPathExists("/usr/local/bin/droidlinux-gnome-session") ->
                listOf(preferredShell, "/usr/local/bin/droidlinux-gnome-session")
            overlayPathExists("/sbin/init") ->
                listOf("/sbin/init")
            else ->
                listOf(preferredShell)
        }
    }

    /**
     * Reads standard GDM auto-login configuration (`/etc/gdm3/custom.conf` or
     * `/etc/gdm/custom.conf`) written by GNOME Settings / `accounts-daemon`, plus
     * `greetd` session settings so OS-configured auto-login boots straight into the
     * user session while logout still falls back to the login screen.
     */
    fun resolveAutoLoginConfig(): AutoLoginConfig? {
        if (!guestPathExists("/usr/sbin/greetd")) return null
        val customConf = listOf("/etc/gdm3/custom.conf", "/etc/gdm/custom.conf")
            .firstNotNullOfOrNull { overlayFile(it) }
            ?: return null

        var inDaemon = false
        var enabled = false
        var user = ""
        runCatching {
            customConf.forEachLine { raw ->
                val line = raw.trim()
                if (line.isEmpty() || line.startsWith("#") || line.startsWith(";")) return@forEachLine
                if (line.startsWith("[") && line.endsWith("]")) {
                    inDaemon = line.substring(1, line.length - 1).trim().equals("daemon", ignoreCase = true)
                    return@forEachLine
                }
                if (!inDaemon) return@forEachLine
                val eq = line.indexOf('=')
                if (eq <= 0) return@forEachLine
                val key = line.substring(0, eq).trim()
                val value = line.substring(eq + 1).trim().trim('"', '\'')
                when (key) {
                    "AutomaticLoginEnable" -> enabled = value.equals("true", ignoreCase = true) || value == "1" || value.equals("yes", ignoreCase = true)
                    "AutomaticLogin" -> user = value
                }
            }
        }
        if (!enabled || user.isBlank() || user == "root") return null
        if (!userExistsInPasswd(user)) return null

        // Resolve session entrypoint via standard greetd environments file (OS-defined).
        val sessionCmd = overlayFile("/etc/greetd/environments")
            ?.let { file ->
                runCatching {
                    file.useLines { lines ->
                        lines.map { it.trim() }.firstOrNull { it.isNotEmpty() && !it.startsWith("#") }
                    }
                }.getOrNull()
            }
            ?: "/bin/bash -l"

        // Read existing greetd [default_session] so Log Out returns to the OS greeter.
        var greeterCmd = "/bin/bash -l"
        var greeterUser = "_greetd"
        overlayFile("/etc/greetd/config.toml")?.let { cfg ->
            var section = ""
            runCatching {
                cfg.forEachLine { raw ->
                    val line = raw.trim()
                    if (line.isEmpty() || line.startsWith("#")) return@forEachLine
                    if (line.startsWith("[") && line.endsWith("]")) {
                        section = line.substring(1, line.length - 1).trim()
                        return@forEachLine
                    }
                    if (section == "default_session") {
                        val eq = line.indexOf('=')
                        if (eq > 0) {
                            val k = line.substring(0, eq).trim()
                            val v = line.substring(eq + 1).trim().trim('"', '\'')
                            if (k == "command" && v.isNotEmpty()) greeterCmd = v
                            if (k == "user" && v.isNotEmpty()) greeterUser = v
                        }
                    }
                }
            }
        }
        val pamService = when {
            guestPathExists("/etc/pam.d/gdm-autologin") -> "gdm-autologin"
            guestPathExists("/etc/pam.d/greetd") -> "greetd"
            else -> return null
        }
        return AutoLoginConfig(
            user = user,
            sessionCmd = sessionCmd,
            greeterCmd = greeterCmd,
            greeterUser = greeterUser,
            pamService = pamService,
        )
    }

    fun hasSystemdInit(): Boolean =
        guestPathExists("/usr/lib/systemd/systemd") || guestPathExists("/lib/systemd/systemd")

    /**
     * Prepare runtime-only `systemd` container overrides inside `files/run/guest-run/systemd/`
     * (never modifying the deployed rootfs tarball): volatile bounded journald and `/dev/null`
     * masks for hardware-only or Android-managed units.
     */
    fun prepareSystemdRuntimeOverrides() {
        val sdRoot = File(runDir, "guest-run/systemd")
        val sysDir = File(sdRoot, "system").apply { mkdirs() }
        val jConfDir = File(sdRoot, "journald.conf.d").apply { mkdirs() }
        File(jConfDir, "droidlinux.conf").writeText(
            """
            [Journal]
            Storage=volatile
            RuntimeMaxUse=16M
            ReadKMsg=no
            ForwardToConsole=no
            """.trimIndent() + "\n",
        )
        val maskedUnits = listOf(
            "kdump-tools.service", "plymouth-read-write.service", "systemd-sysusers.service",
            "netplan-configure.service", "systemd-tmpfiles-setup.service", "dracut-shutdown.service",
            "systemd-journal-catalog-update.service", "systemd-update-done.service", "systemd-update-utmp.service",
            "tpm-udev.path", "ModemManager.service", "NetworkManager.service", "NetworkManager-wait-online.service",
            "wpa_supplicant.service", "cups.service", "cups-browsed.service", "cups.path", "cups.socket",
            "avahi-daemon.service", "avahi-daemon.socket", "console-setup.service", "keyboard-setup.service",
            "tmp.mount", "sys-kernel-debug.mount", "sys-kernel-tracing.mount", "sys-fs-fuse-connections.mount",
            "dev-hugepages.mount", "dev-mqueue.mount", "sys-kernel-config.mount",
            "secureboot-db.service", "e2scrub_reap.service", "unattended-upgrades.service",
            "ubuntu-advantage.service", "ua-reboot-cmds.service", "sssd.service",
            "systemd-oomd.service", "systemd-oomd.socket",
            "systemd-udevd.service", "systemd-udevd-control.socket", "systemd-udevd-kernel.socket",
            "systemd-udev-trigger.service", "systemd-udev-settle.service",
            "systemd-tmpfiles-setup-dev.service", "systemd-tmpfiles-setup-dev-early.service",
            "systemd-modules-load.service", "systemd-sysctl.service", "systemd-remount-fs.service",
            "systemd-networkd.service", "systemd-resolved.service", "systemd-timesyncd.service",
            "systemd-ask-password-console.path", "systemd-ask-password-wall.path",
            "systemd-ask-password-console.service", "systemd-ask-password-wall.service",
            "systemd-binfmt.service", "systemd-pstore.service", "systemd-random-seed.service",
            "systemd-journal-flush.service", "systemd-hwdb-update.service", "systemd-firstboot.service",
            "systemd-hostnamed.service", "systemd-timedated.service", "systemd-localed.service",
            "systemd-user-sessions.service", "systemd-journald.service",
            "openvpn.service", "cron.service", "anacron.service", "gdm.service", "gdm3.service",
            "getty@.service", "serial-getty@.service", "console-getty.service",
            "plymouth-start.service", "plymouth-quit.service", "plymouth-quit-wait.service",
            "apport.service", "rsyslog.service", "ufw.service",
            "modprobe@.service", "kmod-static-nodes.service", "ldconfig.service",
            "polkit.service", "colord.service", "switcheroo-control.service", "power-profiles-daemon.service",
            "udisks2.service", "upower.service", "thermald.service", "bluetooth.service",
        )
        for (unit in maskedUnits) {
            val link = File(sysDir, unit)
            runCatching {
                link.delete()
                Os.symlink("/dev/null", link.absolutePath)
            }
        }
    }

    private fun userExistsInPasswd(targetUser: String): Boolean {
        val passwd = overlayFile("/etc/passwd") ?: return false
        return runCatching {
            passwd.useLines { lines ->
                lines.any { line ->
                    !line.isBlank() && !line.startsWith("#") && line.substringBefore(':') == targetUser
                }
            }
        }.getOrDefault(false)
    }

    private fun parseMultiKeyValue(file: File?, targetKey: String): List<String> {
        if (file == null || !file.isFile) return emptyList()
        val out = mutableListOf<String>()
        runCatching {
            file.forEachLine { raw ->
                val line = raw.trim()
                if (line.isEmpty() || line.startsWith("#")) return@forEachLine
                val eq = line.indexOf('=')
                if (eq <= 0) return@forEachLine
                val key = line.substring(0, eq).trim()
                if (key == targetKey) {
                    val value = line.substring(eq + 1).trim().trim('"', '\'')
                    if (value.isNotEmpty()) out.add(value)
                }
            }
        }
        return out
    }

    private fun parseKeyValueFile(file: File?): Map<String, String> {
        if (file == null || !file.isFile) return emptyMap()
        val map = linkedMapOf<String, String>()
        runCatching {
            file.forEachLine { raw ->
                val line = raw.trim()
                if (line.isEmpty() || line.startsWith("#")) return@forEachLine
                val eq = line.indexOf('=')
                if (eq <= 0) return@forEachLine
                val key = line.substring(0, eq).trim()
                val value = line.substring(eq + 1).trim().trim('"', '\'')
                map[key] = value
            }
        }
        return map
    }

    private fun splitCommand(raw: String): List<String> {
        val out = mutableListOf<String>()
        val cur = StringBuilder()
        var quote: Char? = null
        var i = 0
        while (i < raw.length) {
            val c = raw[i]
            when {
                quote != null && c == quote -> quote = null
                quote == null && (c == '"' || c == '\'') -> quote = c
                quote == null && c.isWhitespace() -> {
                    if (cur.isNotEmpty()) {
                        out.add(cur.toString())
                        cur.setLength(0)
                    }
                }
                c == '\\' && quote != '\'' && i + 1 < raw.length -> {
                    i++
                    cur.append(raw[i])
                }
                else -> cur.append(c)
            }
            i++
        }
        if (cur.isNotEmpty()) out.add(cur.toString())
        return out
    }

    /**
     * Stream-extract a user-supplied Linux archive (`.tar`, `.tar.gz`, `.tar.xz`)
     * in-process inside `libdesktop_host.so` (pure Rust `lzma-rust2`/`flate2`/`tar`),
     * hoist any single top-level wrapper folder, and prepare minimal runtime mountpoints.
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

            onStatus("Preparing boot mountpoints…")
            hoistWrapperDirectoryIfNeeded()
            val boot = resolveBootConfig()
            applyMinimalGuestPrep(boot.uid, boot.home)
            onProgress("Done")
        } finally {
            stagedArchive.delete()
            progressFile.delete()
        }
    }

    /** If a tarball unpacked into a single wrapper directory, hoist its contents into `lower/`. */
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

    /**
     * Ensures only generic Linux runtime mountpoints and a fallback DNS config exist.
     * Distro users, packages, session scripts, and desktop environments are owned by the OS image.
     */
    fun applyMinimalGuestPrep(uid: Int = 1000, home: String = "") {
        val dirs = mutableListOf(
            "proc",
            "sys",
            "dev/shm",
            "run/dbus",
            "run/android-bridge",
            "run/user/$uid",
            "tmp",
            "etc",
        )
        if (home.startsWith("/") && home.length > 1) {
            dirs.add("${home.removePrefix("/")}/Android")
        }
        dirs.forEach { File(lowerDir, it).mkdirs() }

        val resolv = File(lowerDir, "etc/resolv.conf")
        if (!resolv.exists()) {
            resolv.writeText("# Generated by DroidLinux\nnameserver 8.8.8.8\nnameserver 1.1.1.1\n")
        }
    }

    companion object {
        private const val KEY_SAF_URI = "saf_android_uri"
    }
}
