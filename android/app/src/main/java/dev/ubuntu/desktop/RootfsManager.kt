package dev.ubuntu.desktop

import android.content.Context
import android.net.Uri
import android.provider.OpenableColumns
import android.system.ErrnoException
import android.system.Os
import android.system.OsConstants
import java.io.File
import java.io.FileInputStream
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

data class GpuRuntimeConfig(
    val path: String,
    val backend: String,
    val reason: String,
    val env: Map<String, String>,
    val sessionWrapperReady: Boolean,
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

    /** Returns true iff [childCanon] equals [rootCanon] or sits beneath `[rootCanon]/`. */
    fun isWithinCanonicalRoot(childCanon: String, rootCanon: String): Boolean {
        val normRoot = rootCanon.trimEnd('/')
        if (normRoot.isEmpty()) return false
        return childCanon == normRoot || childCanon.startsWith("$normRoot/")
    }

    /** Returns true iff [file] resolves inside `rootfsDir` or `shared-android` without escaping via symlinks. */
    fun isAllowedExportPath(file: File): Boolean = runCatching {
        val rootCanon = rootfsDir.canonicalPath
        val sharedCanon = File(savedAndroidFolderPath()).canonicalPath
        val st = Os.lstat(file.absolutePath)
        if (OsConstants.S_ISLNK(st.st_mode)) return@runCatching false
        val canon = file.canonicalPath
        isWithinCanonicalRoot(canon, rootCanon) || isWithinCanonicalRoot(canon, sharedCanon)
    }.getOrDefault(false)

    /**
     * Validates a guest-relative path component chain beneath [rootDir], rejecting `..`,
     * NUL bytes, symlink segments, and any canonical escape outside [rootDir].
     */
    private fun resolveSafeContainedDir(
        rootDir: File,
        guestRelPath: String,
        createMissing: Boolean,
    ): File {
        require(!guestRelPath.contains('\u0000')) { "Invalid NUL byte in guest path" }
        val rootCanon = rootDir.canonicalPath
        val parts = guestRelPath.split('/').filter { it.isNotEmpty() }
        var cur = rootDir
        for (part in parts) {
            if (part == "." ) continue
            if (part == "..") {
                throw SecurityException("Path traversal rejected in guest path: $guestRelPath")
            }
            cur = File(cur, part)
            val exists = runCatching { Os.lstat(cur.absolutePath) }.getOrNull()
            if (exists != null) {
                if (OsConstants.S_ISLNK(exists.st_mode)) {
                    throw SecurityException("Symlink component rejected in guest path: $part")
                }
                if (!OsConstants.S_ISDIR(exists.st_mode)) {
                    throw SecurityException("Non-directory component in guest path: $part")
                }
            } else if (createMissing) {
                if (!cur.mkdir() && !cur.isDirectory) {
                    throw IllegalStateException("Failed to create directory: ${cur.name}")
                }
                val created = Os.lstat(cur.absolutePath)
                if (OsConstants.S_ISLNK(created.st_mode) || !OsConstants.S_ISDIR(created.st_mode)) {
                    throw SecurityException("Created path is not a regular directory: $part")
                }
            }
            if (!isWithinCanonicalRoot(cur.canonicalPath, rootCanon)) {
                throw SecurityException("Guest path escaped rootfs boundary: $guestRelPath")
            }
        }
        return cur
    }

    /** Resolves and strictly validates the primary guest user's home directory on disk. */
    fun guestHomeDir(createMissing: Boolean = true): File {
        val u = detectDefaultUser()
        val rawHome = u.home.trim()
        if (!rawHome.startsWith("/")) {
            throw SecurityException("Guest home path must be absolute: $rawHome")
        }
        val rel = rawHome.removePrefix("/").ifBlank { "root" }
        return resolveSafeContainedDir(rootfsDir, rel, createMissing)
    }

    /** Resolves the guest display path for a host file strictly inside `rootfsDir` or `shared-android`. */
    fun toGuestPath(file: File): String = runCatching {
        val canon = file.canonicalPath
        val sharedCanon = File(savedAndroidFolderPath()).canonicalPath
        val rootCanon = rootfsDir.canonicalPath
        val homeCanon = runCatching { guestHomeDir(createMissing = false).canonicalPath }.getOrNull()
        when {
            isWithinCanonicalRoot(canon, sharedCanon) ->
                "~/Android" + canon.removePrefix(sharedCanon.trimEnd('/'))
            homeCanon != null && isWithinCanonicalRoot(canon, homeCanon) ->
                "~" + canon.removePrefix(homeCanon.trimEnd('/'))
            isWithinCanonicalRoot(canon, rootCanon) ->
                canon.removePrefix(rootCanon.trimEnd('/')).ifBlank { "/" }
            else -> file.name
        }
    }.getOrDefault(file.name)

    /**
     * Imports a user-selected Android document into `<guest_home>/Downloads/` with:
     *  - strict canonical & non-symlink validation on both `home` and `Downloads`
     *  - atomic exclusive creation (`O_CREAT | O_EXCL | O_NOFOLLOW`) preventing overwrites
     *  - cleanup of partial files on mid-copy failure
     */
    fun importFileFromUri(uri: Uri): Result<String> = runCatching {
        val rawName = context.contentResolver.query(uri, arrayOf(OpenableColumns.DISPLAY_NAME), null, null, null)
            ?.use { cursor ->
                if (cursor.moveToFirst()) cursor.getString(0) else null
            }
            ?: uri.lastPathSegment?.substringAfterLast('/')
            ?: "imported-${System.currentTimeMillis()}"
        val safeName = rawName
            .replace('/', '_')
            .replace('\\', '_')
            .replace("\u0000", "")
            .trim()
            .trimStart('.')
            .ifBlank { "imported-${System.currentTimeMillis()}" }

        val homeDir = guestHomeDir(createMissing = true)
        val downloadsDir = resolveSafeContainedDir(homeDir, "Downloads", createMissing = true)
        val rootCanon = rootfsDir.canonicalPath
        if (!isWithinCanonicalRoot(downloadsDir.canonicalPath, rootCanon)) {
            throw SecurityException("Downloads directory escaped rootfs boundary")
        }

        val dot = safeName.lastIndexOf('.')
        val base = if (dot > 0) safeName.substring(0, dot) else safeName
        val ext = if (dot > 0) safeName.substring(dot) else ""

        var dest: File? = null
        var fd: java.io.FileDescriptor? = null
        val flags = OsConstants.O_WRONLY or OsConstants.O_CREAT or OsConstants.O_EXCL or OsConstants.O_NOFOLLOW
        for (attempt in 0 until 1000) {
            val candidateName = if (attempt == 0) safeName else "$base ($attempt)$ext"
            val candidate = File(downloadsDir, candidateName)
            try {
                fd = Os.open(candidate.absolutePath, flags, 0x1a4) // 0644
                dest = candidate
                break
            } catch (e: ErrnoException) {
                if (e.errno != OsConstants.EEXIST) throw e
            }
        }
        val finalDest = dest ?: error("Too many filename collisions in ~/Downloads")
        val finalFd = fd ?: error("Failed to create destination file")
        var completed = false
        try {
            if (!isWithinCanonicalRoot(finalDest.canonicalPath, rootCanon)) {
                throw SecurityException("Destination file escaped rootfs boundary")
            }
            context.contentResolver.openInputStream(uri)?.use { input ->
                val buf = ByteArray(64 * 1024)
                while (true) {
                    val read = input.read(buf)
                    if (read <= 0) break
                    var off = 0
                    while (off < read) {
                        val written = Os.write(finalFd, buf, off, read - off)
                        if (written <= 0) error("Short write during import")
                        off += written
                    }
                }
            } ?: error("Cannot read selected file")
            completed = true
            toGuestPath(finalDest)
        } finally {
            runCatching { Os.close(finalFd) }
            if (!completed) {
                runCatching { finalDest.delete() }
            }
        }
    }

    /** Streams a guest file strictly inside `rootfsDir` or `shared-android` to an Android SAF destination URI. */
    fun exportFileToUri(guestFile: File, destUri: Uri): Result<Long> = runCatching {
        require(isAllowedExportPath(guestFile)) {
            "Refusing to export path outside guest storage or symlink"
        }
        require(guestFile.isFile && guestFile.canRead()) { "File is not readable" }
        var total = 0L
        FileInputStream(guestFile).use { input ->
            context.contentResolver.openOutputStream(destUri)?.use { output ->
                val buf = ByteArray(64 * 1024)
                while (true) {
                    val read = input.read(buf)
                    if (read <= 0) break
                    output.write(buf, 0, read)
                    total += read
                }
            } ?: error("Cannot open export destination")
        }
        total
    }

    fun clearRootfs(): Boolean {
        fakerootFile.delete()
        return runCatching { NativeBridge.nativeResetOverlay(rootfsDir.absolutePath) }
            .getOrElse {
                rootfsDir.deleteRecursively()
                rootfsDir.mkdirs()
            }
    }

    /**
     * Restores missing `S_ISUID` (`04000`) and sticky (`01000`) bits stripped by earlier
     * versions of `rootfs_extract.rs` (`& 0o0777`) so existing deployed rootfs images do
     * not need to be re-imported for `sudo`, `su`, `pkexec`, and `/tmp`.
     */
    fun repairLegacySetuidModes(log: (String) -> Unit) {
        val setuidBins = listOf(
            "usr/bin/sudo.ws",
            "usr/bin/sudo",
            "usr/bin/su",
            "usr/bin/pkexec",
            "usr/bin/mount",
            "usr/bin/umount",
            "usr/bin/fusermount3",
            "usr/bin/ntfs-3g",
            "usr/lib/dbus-1.0/dbus-daemon-launch-helper",
            "usr/lib/openssh/ssh-keysign",
        )
        var repaired = 0
        var strippedWarned = false
        for (rel in setuidBins) {
            val f = File(rootfsDir, rel)
            val st = runCatching { Os.lstat(f.absolutePath) }.getOrNull() ?: continue
            if (!OsConstants.S_ISREG(st.st_mode)) continue
            val mode = st.st_mode and 0xfff
            if ((mode and 0x800) != 0) continue
            runCatching {
                Os.chmod(f.absolutePath, mode or 0x800)
                val after = Os.stat(f.absolutePath)
                if ((after.st_mode and 0x800) != 0) {
                    repaired++
                } else if (!strippedWarned) {
                    strippedWarned = true
                    log("[service] WARN: filesystem cleared setuid bit on /$rel")
                }
            }
        }
        for (rel in listOf("tmp", "var/tmp")) {
            val d = File(rootfsDir, rel)
            val st = runCatching { Os.lstat(d.absolutePath) }.getOrNull() ?: continue
            if (!OsConstants.S_ISDIR(st.st_mode)) continue
            val mode = st.st_mode and 0xfff
            if ((mode and 0x200) != 0) continue
            runCatching {
                Os.chmod(d.absolutePath, mode or 0x200)
                repaired++
            }
        }
        if (repaired > 0) {
            log("[service] Restored special permission bits (setuid/sticky) on $repaired existing rootfs entries")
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

    /** Returns `(username, uid, gid)` of the primary non-system guest account, or `root:0:0`. */
    fun resolveDefaultSessionUser(): Triple<String, Int, Int> {
        val u = detectDefaultUser()
        return Triple(u.user, u.uid, u.gid)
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
        if (!guestPathExists("/usr/sbin/greetd") && !hasGdm3Headless()) return null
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
        val (greeterCmd, greeterUser) = readGreetdDefaultSession()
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

    /** Reads `[default_session]` command and user from `/etc/greetd/config.toml`. */
    fun readGreetdDefaultSession(): Pair<String, String> {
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
        return greeterCmd to greeterUser
    }

    /** Reads the first non-comment session command from `/etc/greetd/environments`. */
    fun readGreetdDefaultEnvironment(): String =
        overlayFile("/etc/greetd/environments")?.let { file ->
            runCatching {
                file.useLines { lines ->
                    lines.map { it.trim() }.firstOrNull { it.isNotEmpty() && !it.startsWith("#") }
                }
            }.getOrNull()
        } ?: "/bin/bash -l"

    fun hasSystemdInit(): Boolean =
        guestPathExists("/usr/lib/systemd/systemd") || guestPathExists("/lib/systemd/systemd")

    /**
     * Checks that the deployed guest rootfs provides the glibc shared libraries required by
     * the bundled Turnip KGSL Vulkan ICD and Zink Gallium driver.
     */
    fun hasTurnipKgslGuestDeps(): Boolean {
        val required = listOf(
            "/lib/ld-linux-aarch64.so.1",
            "/usr/lib/aarch64-linux-gnu/libvulkan.so.1",
            "/usr/lib/aarch64-linux-gnu/libdisplay-info.so.3",
            "/usr/lib/aarch64-linux-gnu/libdrm.so.2",
            "/usr/lib/aarch64-linux-gnu/libstdc++.so.6",
            "/usr/lib/aarch64-linux-gnu/libzstd.so.1",
            "/usr/lib/aarch64-linux-gnu/libwayland-client.so.0",
            "/usr/lib/aarch64-linux-gnu/dri/zink_dri.so",
        )
        return required.all { guestPathExists(it) }
    }

    /**
     * Selects Path A (Adreno `/dev/kgsl-3d0` Turnip KGSL + Zink) when supported by both the
     * device and guest rootfs, or falls back cleanly to Path B (`gpu-host` + software renderer
     * until full Venus/gfxstream command proxying is implemented).
     *
     * Writes runtime-only artifacts under `files/run/gpu/` (and `files/run/guest-run/environment.d/`)
     * without modifying the guest rootfs.
     */
    fun prepareGpuRuntime(
        kgslRw: Boolean,
        dmaHeapR: Boolean,
        maliRw: Boolean,
        log: (String) -> Unit,
    ): GpuRuntimeConfig {
        val gpuDir = File(runDir, "gpu").apply { mkdirs() }
        runCatching { Os.chmod(gpuDir.absolutePath, 0x1ed) } // 0755

        val soFile = File(gpuDir, "libvulkan_freedreno_kgsl.so")
        val stampFile = File(gpuDir, ".turnip_kgsl_stamp")
        val icdFile = File(gpuDir, "turnip_kgsl_icd.json")
        val assetPath = "gpu/libvulkan_freedreno_kgsl.so"
        val assetStamp = "mfac-27.0.0-devel-20261129-r2-ubuntu-resolute"

        var usePathA = false
        var fallbackReason = ""
        if (!kgslRw) {
            fallbackReason = if (maliRw) {
                "/dev/kgsl-3d0 unavailable; Mali detected (Path B Venus/gfxstream proxy pending)"
            } else {
                "/dev/kgsl-3d0 unavailable (Path B software fallback)"
            }
        } else if (!hasTurnipKgslGuestDeps()) {
            fallbackReason = "guest rootfs missing glibc Turnip/Zink dependencies (Path B fallback)"
        } else {
            runCatching {
                val upToDate = soFile.isFile && soFile.length() > 1_000_000L &&
                    stampFile.isFile && stampFile.readText().trim() == assetStamp
                if (!upToDate) {
                    val tmp = File(gpuDir, "${soFile.name}.tmp")
                    context.assets.open(assetPath).use { raw ->
                        FileOutputStream(tmp).use { out -> raw.copyTo(out) }
                    }
                    Os.chmod(tmp.absolutePath, 0x1ed) // 0755
                    if (!tmp.renameTo(soFile)) {
                        tmp.copyTo(soFile, overwrite = true)
                        tmp.delete()
                    }
                    Os.chmod(soFile.absolutePath, 0x1ed) // 0755
                    stampFile.writeText("$assetStamp\n")
                }
                icdFile.writeText(
                    """
                    {
                      "file_format_version": "1.0.1",
                      "ICD": {
                        "library_path": "/run/android-bridge/gpu/libvulkan_freedreno_kgsl.so",
                        "api_version": "1.4.368",
                        "library_arch": "64"
                      }
                    }
                    """.trimIndent() + "\n",
                )
                Os.chmod(icdFile.absolutePath, 0x1a4) // 0644
                usePathA = true
            }.onFailure { err ->
                fallbackReason = "failed to extract Turnip KGSL asset (${err.message}); Path B fallback"
                log("[service] WARNING: $fallbackReason")
            }
        }

        val config = if (usePathA) {
            // Without zwp_linux_dmabuf_v1, Mesa 26.2.4 Zink eglSwapBuffers() over wl_shm writes
            // zeroed (0x00000000) frames under GSK_RENDERER=gl (verified on Adreno 830).
            // Keep GSK_RENDERER=cairo for wl_shm window presentation while leaving Vulkan/EGL/GL
            // (Gtk.GLArea, print-renderer, apps, games) hardware-accelerated on Turnip KGSL + Zink.
            val env = linkedMapOf(
                "DROIDLINUX_GPU_PATH" to "A",
                "VK_DRIVER_FILES" to "/run/android-bridge/gpu/turnip_kgsl_icd.json",
                "GALLIUM_DRIVER" to "zink",
                "MESA_LOADER_DRIVER_OVERRIDE" to "zink",
                "GSK_RENDERER" to "cairo",
            )
            val reason = if (dmaHeapR) {
                "kgsl=rw dma_heap=r (Turnip KGSL + Zink)"
            } else {
                "kgsl=rw dma_heap=unavailable (Turnip KGSL + Zink; external_memory_fd disabled)"
            }
            GpuRuntimeConfig("A", "turnip-zink-kgsl", reason, env, false)
        } else {
            icdFile.delete()
            val env = linkedMapOf(
                "DROIDLINUX_GPU_PATH" to "B",
                "LIBGL_ALWAYS_SOFTWARE" to "1",
                "GSK_RENDERER" to "cairo",
            )
            val backend = if (maliRw) "venus-panvk-mali-fallback" else "llvmpipe-software"
            GpuRuntimeConfig("B", backend, fallbackReason, env, false)
        }

        val envSh = File(gpuDir, "gpu-env.sh")
        envSh.writeText(
            buildString {
                if (usePathA) {
                    appendLine("unset LIBGL_ALWAYS_SOFTWARE")
                } else {
                    appendLine("unset VK_DRIVER_FILES GALLIUM_DRIVER MESA_LOADER_DRIVER_OVERRIDE")
                }
                config.env.forEach { (k, v) -> appendLine("export $k=\"$v\"") }
            },
        )
        runCatching { Os.chmod(envSh.absolutePath, 0x1a4) } // 0644

        val envPlain = File(gpuDir, "gpu.env")
        envPlain.writeText(
            config.env.entries.joinToString("\n", postfix = "\n") { (k, v) -> "$k=$v" },
        )
        runCatching { Os.chmod(envPlain.absolutePath, 0x1a4) } // 0644

        val envDropInDir = File(runDir, "guest-run/environment.d").apply { mkdirs() }
        val envDropIn = File(envDropInDir, "90-droidlinux-gpu.conf")
        envDropIn.writeText(
            config.env.entries.joinToString("\n", postfix = "\n") { (k, v) -> "$k=$v" },
        )
        runCatching { Os.chmod(envDropIn.absolutePath, 0x1a4) } // 0644

        // Runtime-only wrapper for legacy rootfs session scripts that hardcode software rendering.
        val wrapper = File(gpuDir, "droidlinux-session-rt").apply { delete() }
        var wrapperReady = false
        val legacySession = overlayFile("/usr/local/bin/droidlinux-gnome-session")
        if (legacySession != null && legacySession.isFile) {
            runCatching {
                val patched = legacySession.readText()
                    .replace(
                        "export LIBGL_ALWAYS_SOFTWARE=1",
                        "if [ -f /run/android-bridge/gpu/gpu-env.sh ]; then . /run/android-bridge/gpu/gpu-env.sh; else export LIBGL_ALWAYS_SOFTWARE=1; fi",
                    )
                    .replace(
                        "export GSK_RENDERER=cairo",
                        "if [ ! -f /run/android-bridge/gpu/gpu-env.sh ]; then export GSK_RENDERER=cairo; fi",
                    )
                wrapper.writeText(patched)
                Os.chmod(wrapper.absolutePath, 0x1ed) // 0755
                wrapperReady = true
            }
        }
        return config.copy(sessionWrapperReady = wrapperReady)
    }

    /** Redirects legacy hardcoded software session scripts to the runtime GPU-aware copy. */
    fun effectiveSessionCommand(cmd: String, sessionWrapperReady: Boolean): String {
        if (!sessionWrapperReady) return cmd
        val trimmed = cmd.trim()
        return if (trimmed == "/usr/local/bin/droidlinux-gnome-session" ||
            trimmed == "/usr/local/bin/droidlinux-ubuntu-session" ||
            trimmed == "/usr/local/bin/droidlinux-session"
        ) {
            "/bin/bash /run/android-bridge/gpu/droidlinux-session-rt"
        } else {
            cmd
        }
    }

    /**
     * Prepare runtime-only `systemd` container overrides inside `files/run/guest-run/systemd/`
     * and bootstrap helpers inside `files/run/` (never modifying the deployed rootfs tarball):
     *  - volatile bounded journald (`Storage=volatile`, `RuntimeMaxUse=16M`)
     *  - global `service.d/10-droidlinux.conf` disabling Android-impossible mount/seccomp sandboxing
     *  - per-service compatibility drop-ins (`dbus`, `journald`, `polkit`, `accounts-daemon`, `user@`)
     *  - `/dev/null` masks for hardware-only or Android-managed units
     *  - `dl-bootstrap.service` bringing up `systemd-logind` (if masked in image),
     *    `accounts-daemon`, `systemd --user`, and the OS display manager (`greetd` / session)
     */
    /** True when the guest image ships Ubuntu/GNOME's real GDM3 display manager and headless Shell viewer. */
    fun hasGdm3Headless(): Boolean =
        guestPathExists("/usr/sbin/gdm3") &&
            guestPathExists("/usr/bin/gnome-shell") &&
            guestPathExists("/usr/libexec/mutter-devkit")

    /**
     * Generates runtime-only systemd drop-ins and bootstrap units under `guest-run/systemd/`
     * (never modifying the rootfs tarball or `/etc` on disk):
     *  - `journald.conf.d/droidlinux.conf` (volatile 16M journal, no kmsg/console)
     *  - global `service.d/10-droidlinux.conf` clearing unsupported kernel sandboxing directives
     *  - `Type=simple` overrides for `dbus.service` / `systemd-journald.service`
     *  - masks hardware/mount/net units unavailable on unrooted Android
     *  - `dl-bootstrap.service` bringing up `systemd-logind` (if masked in image),
     *    `accounts-daemon`, `polkitd`, and the OS display manager (real `gdm.service` when present,
     *    otherwise `greetd` / session)
     */
    fun prepareSystemdRuntimeOverrides(
        defaultUser: String = "root",
        defaultUid: Int = 0,
        defaultGid: Int = 0,
        autoLogin: AutoLoginConfig? = null,
        gpuConfig: GpuRuntimeConfig? = null,
    ) {
        val useGdm3 = hasGdm3Headless()
        val sdRoot = File(runDir, "guest-run/systemd")
        val sysDir = File(sdRoot, "system").apply { mkdirs() }
        val wantsDir = File(sysDir, "multi-user.target.wants").apply { mkdirs() }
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

        // Runtime-only polkit rule in /run/polkit-1/rules.d/ (leaves rootfs /etc untouched).
        // Unrooted Android has no udev/VT seat0 so logind may mark sessions inactive; keep
        // real password auth (AUTH_ADMIN_KEEP) enabled for sudo/admin users instead of
        // failing closed to "Some settings can't be unlocked".
        val polkitRulesDir = File(runDir, "guest-run/polkit-1/rules.d").apply { mkdirs() }
        val polkitRuleFile = File(polkitRulesDir, "50-droidlinux-local.rules")
        polkitRuleFile.writeText(
            """
            polkit.addRule(function(action, subject) {
                if ((subject.isInGroup("sudo") || subject.isInGroup("admin")) &&
                    (action.id.indexOf("org.gnome.controlcenter.") === 0 ||
                     action.id.indexOf("org.freedesktop.accounts.") === 0 ||
                     action.id.indexOf("org.freedesktop.locale1.") === 0 ||
                     action.id.indexOf("org.freedesktop.timedate1.") === 0 ||
                     action.id.indexOf("org.freedesktop.hostname1.") === 0)) {
                    return polkit.Result.AUTH_ADMIN_KEEP;
                }
            });
            """.trimIndent() + "\n",
        )
        runCatching { Os.chmod(polkitRuleFile.absolutePath, 0x1a4) } // 0644

        // Global runtime drop-in clears sandboxing directives unsupported on unrooted Android.
        val noSandboxConf = """
            [Service]
            ProtectSystem=no
            ProtectHome=no
            PrivateTmp=no
            PrivateDevices=no
            PrivateNetwork=no
            PrivateUsers=no
            ProtectKernelTunables=no
            ProtectKernelModules=no
            ProtectKernelLogs=no
            ProtectControlGroups=no
            ProtectClock=no
            ProtectHostname=no
            ProtectProc=default
            ProcSubset=all
            MemoryDenyWriteExecute=no
            RestrictAddressFamilies=
            RestrictNamespaces=no
            RestrictRealtime=no
            RestrictSUIDSGID=no
            LockPersonality=no
            SystemCallFilter=
            IPAddressDeny=
            IPAddressAllow=
            DeviceAllow=
            AmbientCapabilities=
            CapabilityBoundingSet=
            SecureBits=
            DevicePolicy=auto
            RemoveIPC=no
            NoNewPrivileges=no
            """.trimIndent() + "\n"
        val serviceDropIn = File(sysDir, "service.d").apply { mkdirs() }
        File(serviceDropIn, "10-droidlinux.conf").writeText(noSandboxConf)

        // Mirror no-sandbox and Type=simple dbus drop-ins into /run/systemd/user/, and clear
        // `systemctl --user set-environment` socket hooks that deadlock sockets.target -> dbus.service
        // (which hung ptyxis-agent and PipeWire). Applies OS-agnostically to all user sockets.
        val userDir = File(sdRoot, "user").apply { mkdirs() }
        File(File(userDir, "service.d").apply { mkdirs() }, "10-droidlinux.conf").writeText(noSandboxConf)
        File(File(userDir, "socket.d").apply { mkdirs() }, "10-droidlinux.conf").writeText("[Socket]\nExecStartPost=\nExecStopPre=\n")
        File(File(userDir, "dbus.service.d").apply { mkdirs() }, "20-droidlinux.conf").writeText("[Service]\nType=simple\n")

        val userBusWaitScript = File(runDir, "user-bus-wait.sh")
        userBusWaitScript.writeText(
            """
            #!/bin/bash
            UID_NUM="${'$'}{1:-$(id -u)}"
            BUS="/run/user/${'$'}UID_NUM/bus"
            i=0
            ok=0
            ERR=""
            while [ "${'$'}i" -lt 100 ]; do
                if [ -S "${'$'}BUS" ]; then
                    ERR="$(/usr/bin/gdbus call --address="unix:path=${'$'}BUS" \
                        --dest org.freedesktop.DBus \
                        --object-path /org/freedesktop/DBus \
                        --method org.freedesktop.DBus.NameHasOwner \
                        org.freedesktop.systemd1 2>&1 || true)"
                    if echo "${'$'}ERR" | grep -q true; then
                        ok=1
                        break
                    fi
                fi
                sleep 0.05
                i=$((i + 1))
            done
            if [ -w /run/android-bridge/gdm-debug.log ]; then
                echo "[user@${'$'}UID_NUM] bus_ready=${'$'}ok iter=${'$'}i sock=$([ -S "${'$'}BUS" ] && echo yes || echo no) reply=${'$'}ERR" >> /run/android-bridge/gdm-debug.log 2>&1 || true
            fi
            exit 0
            """.trimIndent() + "\n",
        )
        runCatching { Os.chmod(userBusWaitScript.absolutePath, 0x1ed) } // 0755

        val unitDropIns = mapOf(
            "systemd-journald.service.d" to "[Service]\nNice=0\nType=simple\n",
            "dbus.service.d" to "[Service]\nType=simple\n",
            "polkit.service.d" to "[Service]\nType=dbus\n",
            "accounts-daemon.service.d" to "[Service]\nType=dbus\n",
            "user-runtime-dir@.service.d" to "[Service]\nExecStart=\nExecStart=/bin/sh -c 'mkdir -p /run/user/%i && chmod 0755 /run/user && chmod 0700 /run/user/%i && (chown %i /run/user/%i 2>/dev/null || true)'\nExecStop=\n",
            // Clear DelegateSubgroup=init.scope (which exits 219/CGROUP without real kernel cgroup
            // delegation), export XDG_RUNTIME_DIR and DBUS_SESSION_BUS_ADDRESS (since PAMName= and
            // dbus.socket ExecStartPost= are cleared), and wait for /run/user/%i/bus +
            // org.freedesktop.systemd1 before marking user@%i.service active so pam_systemd exports
            // DBUS_SESSION_BUS_ADDRESS and gdm-wayland-session reuses systemd's user bus instead of
            // spawning a private bus without org.freedesktop.systemd1.
            "user@.service.d" to "[Service]\nType=simple\nPAMName=\nDelegate=\nDelegateSubgroup=\nEnvironment=XDG_RUNTIME_DIR=/run/user/%i\nEnvironment=DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/%i/bus\nExecStartPost=-/bin/bash /run/android-bridge/user-bus-wait.sh %i\nStandardOutput=append:/run/android-bridge/gdm-debug.log\nStandardError=append:/run/android-bridge/gdm-debug.log\n",
        )
        for ((dirName, body) in unitDropIns) {
            val d = File(sysDir, dirName).apply { mkdirs() }
            File(d, "20-droidlinux.conf").writeText(body)
        }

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
            "dbus-org.freedesktop.hostname1.service", "dbus-org.freedesktop.timedate1.service",
            "dbus-org.freedesktop.locale1.service",
            "systemd-user-sessions.service",
            "openvpn.service", "cron.service", "anacron.service",
            "getty@.service", "serial-getty@.service", "console-getty.service",
            "plymouth-start.service", "plymouth-quit.service", "plymouth-quit-wait.service",
            "apport.service", "rsyslog.service", "ufw.service",
            "modprobe@.service", "kmod-static-nodes.service", "ldconfig.service",
            "colord.service", "switcheroo-control.service", "power-profiles-daemon.service",
            "udisks2.service", "upower.service", "thermald.service", "bluetooth.service",
            "fprintd.service", "fwupd.service",
        ) + if (useGdm3) emptyList() else listOf("gdm.service", "gdm3.service")
        for (unit in maskedUnits) {
            val link = File(sysDir, unit)
            runCatching {
                link.delete()
                Os.symlink("/dev/null", link.absolutePath)
            }
        }
        if (useGdm3) {
            // Remove any stale mask symlinks if switching from greetd mode.
            File(sysDir, "gdm.service").delete()
            File(sysDir, "gdm3.service").delete()
        }

        // Relative symlink so both kernel connect() inside the guest (/run/android-bridge/system_bus_socket)
        // and host tools reach systemd's real dbus.service socket without modifying the rootfs.
        val busBridgeLink = File(runDir, "system_bus_socket")
        runCatching {
            busBridgeLink.delete()
            Os.symlink("guest-run/dbus/system_bus_socket", busBridgeLink.absolutePath)
        }

        val hasGreetd = guestPathExists("/usr/sbin/greetd")
        val hasGnomeHeadless = guestPathExists("/usr/bin/gnome-shell") &&
            guestPathExists("/usr/libexec/mutter-devkit")
        val (osGreeterCmd, osGreeterUser) = readGreetdDefaultSession()
        val sessionCmd = readGreetdDefaultEnvironment()
        val esc = { s: String -> s.replace("\\", "\\\\").replace("\"", "\\\"") }

        val devkitLauncher = File(runDir, "mutter-devkit-launch.sh").apply { delete() }
        if (useGdm3) {
            // Runtime-only drop-in avoids setpriv --inh-caps=-all in /usr/share/gdm/generate-config
            // (which exits 127 under unrooted linuxshim) while keeping Ubuntu's stock gdm3 binary unmodified.
            val gdmDropIn = File(sysDir, "gdm.service.d").apply { mkdirs() }
            File(gdmDropIn, "20-droidlinux.conf").writeText(
                """
                [Service]
                ExecStartPre=
                ExecStartPre=-/bin/sh -c 'mkdir -p /var/lib/gdm3 /run/gdm3 /run/systemd/userdb && chmod 0711 /var/lib/gdm3 && if [ -x /usr/bin/dconf ] && [ -d /usr/share/gdm/dconf ]; then /usr/bin/dconf compile /var/lib/gdm3/greeter-dconf-defaults /usr/share/gdm/dconf && chmod 0644 /var/lib/gdm3/greeter-dconf-defaults || true; fi'
                ExecReload=
                Environment=G_MESSAGES_DEBUG=all
                EnvironmentFile=-/run/android-bridge/gpu/gpu.env
                StandardOutput=append:/run/android-bridge/gdm-debug.log
                StandardError=append:/run/android-bridge/gdm-debug.log
                """.trimIndent() + "\n",
            )

            // Wait for gnome-shell's ScreenCast/RemoteDesktop D-Bus endpoints before attaching
            // mutter-devkit to Android's Wayland compositor so both greeter (gdm) and user sessions display.
            devkitLauncher.writeText(
                """
                #!/bin/bash
                set -u
                export PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
                export XDG_RUNTIME_DIR="${'$'}{XDG_RUNTIME_DIR:-/run/user/$(id -u)}"
                export DBUS_SESSION_BUS_ADDRESS="${'$'}{DBUS_SESSION_BUS_ADDRESS:-unix:path=${'$'}XDG_RUNTIME_DIR/bus}"
                export WAYLAND_DISPLAY=/run/android-bridge/wayland-0
                export GDK_BACKEND=wayland
                export GDK_DEBUG=no-portals
                export GTK_USE_PORTAL=0
                export ADW_DISABLE_PORTAL=1
                export NO_AT_BRIDGE=1
                export GTK_A11Y=none
                if [ -f /run/android-bridge/gpu/gpu-env.sh ]; then
                    . /run/android-bridge/gpu/gpu-env.sh
                else
                    export LIBGL_ALWAYS_SOFTWARE=1
                    export GSK_RENDERER=cairo
                fi
                k=0
                SC_OK=0
                while [ "${'$'}k" -lt 50 ]; do
                    if gdbus call --session --dest org.gnome.Mutter.ScreenCast \
                        --object-path /org/gnome/Mutter/ScreenCast \
                        --method org.freedesktop.DBus.Peer.Ping >/dev/null 2>&1 && \
                       gdbus call --session --dest org.gnome.Mutter.RemoteDesktop \
                        --object-path /org/gnome/Mutter/RemoteDesktop \
                        --method org.freedesktop.DBus.Peer.Ping >/dev/null 2>&1; then
                        SC_OK=1
                        break
                    fi
                    sleep 0.2
                    k=$((k + 1))
                done
                echo "[mutter-devkit] uid=$(id -u) sc_ok=${'$'}SC_OK xdg=${'$'}XDG_RUNTIME_DIR" >> /run/android-bridge/gdm-debug.log 2>&1
                /usr/libexec/mutter-devkit >> /run/android-bridge/gdm-debug.log 2>&1
                RC=${'$'}?
                echo "[mutter-devkit] exited rc=${'$'}RC" >> /run/android-bridge/gdm-debug.log 2>&1
                exit "${'$'}RC"
                """.trimIndent() + "\n",
            )
            runCatching { Os.chmod(devkitLauncher.absolutePath, 0x1ed) } // 0755

            File(File(userDir, "org.gnome.Shell@.service.d").apply { mkdirs() }, "20-droidlinux.conf").writeText(
                """
                [Unit]
                Wants=dl-mutter-devkit@%i.service

                [Service]
                EnvironmentFile=-/run/android-bridge/gpu/gpu.env
                ExecStart=
                ExecStart=/usr/bin/gnome-shell --mode=%i --headless --no-x11 --wayland-display wayland-1
                StandardOutput=append:/run/android-bridge/gdm-debug.log
                StandardError=append:/run/android-bridge/gdm-debug.log
                """.trimIndent() + "\n",
            )
            File(File(userDir, "gnome-session-manager@.service.d").apply { mkdirs() }, "20-droidlinux.conf").writeText(
                """
                [Service]
                StandardOutput=append:/run/android-bridge/gdm-debug.log
                StandardError=append:/run/android-bridge/gdm-debug.log
                """.trimIndent() + "\n",
            )
            File(File(userDir, "gnome-session-monitor.service.d").apply { mkdirs() }, "20-droidlinux.conf").writeText(
                """
                [Service]
                StandardOutput=append:/run/android-bridge/gdm-debug.log
                StandardError=append:/run/android-bridge/gdm-debug.log
                """.trimIndent() + "\n",
            )
            File(userDir, "dl-mutter-devkit@.service").writeText(
                """
                [Unit]
                Description=DroidLinux Mutter Devkit Viewer (%i)
                PartOf=org.gnome.Shell@%i.service
                BindsTo=org.gnome.Shell@%i.service
                After=org.gnome.Shell@%i.service

                [Service]
                Type=simple
                ExecStart=/bin/bash /run/android-bridge/mutter-devkit-launch.sh
                Restart=no
                """.trimIndent() + "\n",
            )
        } else {
            File(sysDir, "gdm.service.d").deleteRecursively()
            File(userDir, "org.gnome.Shell@.service.d").deleteRecursively()
            File(userDir, "gnome-session-manager@.service.d").deleteRecursively()
            File(userDir, "gnome-session-monitor.service.d").deleteRecursively()
            File(userDir, "dl-mutter-devkit@.service").delete()
        }

        val greeterScript = File(runDir, "systemd-greeter.sh").apply { delete() }
        val effectiveGreeterCmd = if (!useGdm3 && hasGreetd && hasGnomeHeadless) {
            // Runtime-only greeter wrapper uses Properties.Get (allowed by stock Ubuntu gdm.conf)
            // instead of Peer.Ping (rejected by stock dbus.service policy).
            greeterScript.writeText(
                """
                #!/bin/bash
                set -u
                export PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
                UID_NUM="$(id -u)"
                export HOME="${'$'}{HOME:-/var/lib/greetd}"
                export USER="${'$'}{USER:-_greetd}"
                export LOGNAME="${'$'}{LOGNAME:-_greetd}"
                export WAYLAND_DISPLAY=/run/android-bridge/wayland-0
                export XDG_RUNTIME_DIR="/run/user/${'$'}{UID_NUM}"
                export XDG_DATA_DIRS=/usr/local/share:/usr/share
                export XDG_SESSION_TYPE=wayland
                export XDG_CURRENT_DESKTOP=ubuntu:GNOME
                export GDK_BACKEND=wayland
                export GDK_DEBUG=no-portals
                export NO_AT_BRIDGE=1
                export GTK_A11Y=none
                export GTK_USE_PORTAL=0
                export ADW_DISABLE_PORTAL=1
                export DBUS_SYSTEM_BUS_ADDRESS="unix:path=/run/dbus/system_bus_socket"
                if [ -f /run/android-bridge/gpu/gpu-env.sh ]; then
                    . /run/android-bridge/gpu/gpu-env.sh
                else
                    export LIBGL_ALWAYS_SOFTWARE=1
                    export GSK_RENDERER=cairo
                fi
                export DROIDLINUX_GDM_READY_FILE="/run/android-bridge/gdm-session-ready"
                unset DISPLAY SESSION_MANAGER
                mkdir -p "${'$'}XDG_RUNTIME_DIR" 2>/dev/null || true
                chmod 0700 "${'$'}XDG_RUNTIME_DIR" 2>/dev/null || true
                rm -f "${'$'}XDG_RUNTIME_DIR/gnome-shell-disable-extensions" "${'$'}DROIDLINUX_GDM_READY_FILE"
                GDM_READY=0
                i=0
                while [ "${'$'}i" -lt 60 ]; do
                    if gdbus call --system --dest org.gnome.DisplayManager \
                        --object-path /org/gnome/DisplayManager/Manager \
                        --method org.freedesktop.DBus.Properties.Get \
                        org.gnome.DisplayManager.Manager Version >/dev/null 2>&1; then
                        echo "[greeter] org.gnome.DisplayManager ready"
                        GDM_READY=1
                        break
                    fi
                    sleep 0.1
                    i=$((i + 1))
                done
                if [ "${'$'}GDM_READY" -eq 1 ]; then
                    dbus-run-session -- /bin/bash -c '
                        PW_PID=""; WP_PID=""; GS_PID=""; MDK_PID=""
                        trap '\''[ -n "${'$'}MDK_PID" ] && kill "${'$'}MDK_PID" 2>/dev/null || true; [ -n "${'$'}GS_PID" ] && kill "${'$'}GS_PID" 2>/dev/null || true; [ -n "${'$'}WP_PID" ] && kill "${'$'}WP_PID" 2>/dev/null || true; [ -n "${'$'}PW_PID" ] && kill "${'$'}PW_PID" 2>/dev/null || true'\'' EXIT INT TERM
                        rm -f "${'$'}XDG_RUNTIME_DIR/pipewire-0" "${'$'}XDG_RUNTIME_DIR/pipewire-0.lock" \
                              "${'$'}XDG_RUNTIME_DIR/pipewire-0-manager" "${'$'}XDG_RUNTIME_DIR/pipewire-0-manager.lock"
                        if command -v pipewire >/dev/null 2>&1; then
                            pipewire & PW_PID=$!
                            j=0; while [ "${'$'}j" -lt 30 ]; do [ -S "${'$'}XDG_RUNTIME_DIR/pipewire-0" ] && break; sleep 0.05; j=$((j + 1)); done
                            command -v wireplumber >/dev/null 2>&1 && { wireplumber & WP_PID=$!; sleep 0.1; }
                        fi
                        gnome-shell --headless --mode=gdm --no-x11 --wayland-display wayland-1 &
                        GS_PID=$!
                        k=0
                        while [ "${'$'}k" -lt 50 ]; do
                            kill -0 "${'$'}GS_PID" 2>/dev/null || exit 1
                            if gdbus call --session --dest org.gnome.Mutter.ScreenCast \
                                --object-path /org/gnome/Mutter/ScreenCast \
                                --method org.freedesktop.DBus.Peer.Ping >/dev/null 2>&1 && \
                               gdbus call --session --dest org.gnome.Mutter.RemoteDesktop \
                                --object-path /org/gnome/Mutter/RemoteDesktop \
                                --method org.freedesktop.DBus.Peer.Ping >/dev/null 2>&1; then
                                break
                            fi
                            sleep 0.2
                            k=$((k + 1))
                        done
                        /usr/libexec/mutter-devkit &
                        MDK_PID=$!
                        while kill -0 "${'$'}MDK_PID" 2>/dev/null && kill -0 "${'$'}GS_PID" 2>/dev/null; do
                            if [ -f "${'$'}DROIDLINUX_GDM_READY_FILE" ]; then
                                echo "[greeter] session verified; handing off to user desktop"
                                exit 0
                            fi
                            sleep 0.1
                        done
                        [ -f "${'$'}DROIDLINUX_GDM_READY_FILE" ] && exit 0
                        exit 1
                    '
                    RC=$?
                    if [ "${'$'}RC" -eq 0 ] && [ -f "${'$'}DROIDLINUX_GDM_READY_FILE" ]; then
                        exit 0
                    fi
                    echo "[greeter] GDM greeter exited rc=${'$'}RC; falling back"
                fi
                if command -v gtkgreet >/dev/null 2>&1; then
                    BG="/usr/share/backgrounds/Resolute_Raccoon_Wallpaper_Dimmed_3840x2160.png"
                    ARGS=(-c "${esc(sessionCmd)}")
                    [ -f /etc/greetd/gtkgreet.css ] && ARGS+=(-s /etc/greetd/gtkgreet.css)
                    [ -f "${'$'}BG" ] && ARGS+=(-b "${'$'}BG")
                    exec /usr/bin/gtkgreet "${'$'}{ARGS[@]}"
                fi
                exec ${osGreeterCmd}
                """.trimIndent() + "\n",
            )
            runCatching { Os.chmod(greeterScript.absolutePath, 0x1ed) } // 0755
            "/bin/bash /run/android-bridge/systemd-greeter.sh"
        } else {
            osGreeterCmd
        }

        val greetdSystemdConf = File(runDir, "greetd-systemd.toml").apply { delete() }
        val gpuWrapperReady = gpuConfig?.sessionWrapperReady == true
        val gpuPropArgs = gpuConfig?.env?.entries
            ?.joinToString(" ") { (k, v) -> "--property=Environment=$k=$v" }
            .orEmpty()
        if (!useGdm3 && hasGreetd) {
            val initialBlock = if (autoLogin != null && autoLogin.pamService == "gdm-autologin") {
                val initCmd = effectiveSessionCommand(autoLogin.sessionCmd, gpuWrapperReady)
                """

                [initial_session]
                command = "${esc(initCmd)}"
                user = "${esc(autoLogin.user)}"
                service = "${esc(autoLogin.pamService)}"
                """.trimIndent()
            } else {
                ""
            }
            greetdSystemdConf.writeText(
                buildString {
                    appendLine("[general]")
                    appendLine("service = \"greetd\"")
                    appendLine()
                    appendLine("[terminal]")
                    appendLine("vt = \"none\"")
                    if (initialBlock.isNotEmpty()) {
                        appendLine()
                        appendLine(initialBlock)
                    }
                    appendLine()
                    appendLine("[default_session]")
                    appendLine("command = \"${esc(effectiveGreeterCmd)}\"")
                    appendLine("user = \"${esc(osGreeterUser)}\"")
                },
            )
        }

        val bootstrapScript = File(runDir, "systemd-bootstrap.sh")
        val userStartBlock = if (!useGdm3 && defaultUid >= 1000 && defaultUser.isNotBlank() && defaultUser != "root") {
            """
            mkdir -p /run/user/${defaultUid}
            chown ${defaultUid}:${defaultGid} /run/user/${defaultUid} 2>/dev/null || true
            chmod 0700 /run/user/${defaultUid}
            echo "[systemd] starting dl-user${defaultUid}.service (${defaultUser})"
            systemd-run --no-block --unit=dl-user${defaultUid}.service \
                --property=User=${defaultUser} \
                --property=Environment=XDG_RUNTIME_DIR=/run/user/${defaultUid} \
                $gpuPropArgs \
                /usr/lib/systemd/systemd --user --log-target=null || true
            """.trimIndent()
        } else {
            ""
        }
        val displayStartBlock = when {
            useGdm3 -> {
                val autoUser = autoLogin?.user?.takeIf { it.isNotBlank() && it != "root" }
                val triggerBlock = if (autoUser != null) {
                    """
                    echo "[systemd] starting GDM3 headless session for ${autoUser}"
                    systemd-run --no-block --unit=dl-gdm-session.service \
                        /usr/libexec/gdm-new-session "${esc(autoUser)}" --headless || true
                    """.trimIndent()
                } else {
                    """
                    echo "[systemd] requesting GDM3 greeter display on seat0"
                    CTD="$(gdbus call --system --dest org.gnome.DisplayManager \
                        --object-path /org/gnome/DisplayManager/LocalDisplayFactory \
                        --method org.gnome.DisplayManager.LocalDisplayFactory.CreateTransientDisplay 2>&1 || true)"
                    echo "[systemd] gdm-ctd: ${'$'}CTD"
                    """.trimIndent()
                }
                """
                echo "[systemd] starting gdm.service (Ubuntu GDM3)"
                rm -f /run/android-bridge/gdm-debug.log /run/android-bridge/gdm-syslog.log
                touch /run/android-bridge/gdm-debug.log && chmod 0666 /run/android-bridge/gdm-debug.log
                if [ "$(systemctl is-active systemd-journald.service 2>/dev/null || true)" != "active" ] && command -v python3 >/dev/null 2>&1; then
                    mkdir -p /run/systemd/journal
                    python3 -u -c '
import os, socket
p = "/run/systemd/journal/dev-log"
try: os.unlink(p)
except OSError: pass
s = socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM)
s.bind(p)
os.chmod(p, 0o666)
while True:
    print(s.recv(8192).decode("utf-8", "replace").rstrip(), flush=True)
' > /run/android-bridge/gdm-syslog.log 2>&1 &
                fi
                systemctl start --no-block gdm.service || true
                g=0
                GDM_UP=0
                while [ "${'$'}g" -lt 60 ]; do
                    if gdbus call --system --dest org.freedesktop.DBus \
                        --object-path /org/freedesktop/DBus \
                        --method org.freedesktop.DBus.NameHasOwner \
                        org.gnome.DisplayManager 2>/dev/null | grep -q "true"; then
                        echo "[systemd] gdm.service ready"
                        GDM_UP=1
                        break
                    fi
                    sleep 0.1
                    g=$((g + 1))
                done
                if [ "${'$'}GDM_UP" -eq 1 ]; then
                    sleep 0.6
                    DISPLAYS="$(gdbus call --system --dest org.gnome.DisplayManager \
                        --object-path /org/gnome/DisplayManager/Displays \
                        --method org.freedesktop.DBus.ObjectManager.GetManagedObjects 2>&1 || echo '')"
                    echo "[systemd] gdm-displays-init: ${'$'}DISPLAYS"
                    if echo "${'$'}DISPLAYS" | grep -q '{},'; then
                        $triggerBlock
                    fi
                    sleep 6
                    echo "[systemd] gdm-seat0: $(loginctl show-seat seat0 -p CanGraphical -p CanTTY -p ActiveSession 2>&1 | tr '\n' ' ')"
                    echo "[systemd] gdm-sessions: $(loginctl list-sessions --no-legend 2>&1 | tr '\n' ';')"
                    echo "[systemd] gdm-units: gdm=$(systemctl is-active gdm.service 2>&1) u60578=$(systemctl is-active user@60578.service 2>&1) u1000=$(systemctl is-active user@1000.service 2>&1)"
                    systemctl status --no-pager -l user@60578.service 2>&1 | grep -v 'liblinuxshim.so' | head -n 25 | sed 's/^/[systemd] st: /' || true
                    echo "[systemd] gdm-u60578-run: $(ls -la /run/user/60578 2>&1 | tr '\n' ';')"
                    echo "[systemd] gdm-c1-procs: $(for p in $(cat /sys/fs/cgroup/apps/*/*/user.slice/user-60578.slice/session-*.scope/cgroup.procs 2>/dev/null | sort -u); do echo -n "${'$'}p:$(cat /proc/${'$'}p/comm 2>/dev/null) "; done)"
                    echo "[systemd] gdm-c1-st: $(loginctl session-status c1 2>&1 | head -n 15 | tr '\n' ';')"
                    echo "[systemd] gdm-dbg-lines: $(wc -l < /run/android-bridge/gdm-debug.log 2>/dev/null || echo 0)"
                    echo "[systemd] gdm-procs: $(for f in /proc/[0-9]*/comm; do c=$(cat "${'$'}f" 2>/dev/null); case "${'$'}c" in *gdm*|*gnome*|*mutter*) echo -n "${'$'}{f%/comm}:${'$'}c ";; esac; done)"
                    echo "[systemd] gdm-dirs: $(ls -la /run/gdm3/home /run/gdm3/dbus /var/log/gdm3 2>&1 | tr '\n' ';')"
                    echo "[systemd] gdm-jstat: jd=$(systemctl is-active systemd-journald.service 2>&1) $(ls -la /run/systemd/journal /run/log/journal 2>&1 | tr '\n' ';')"
                    if [ -s /run/android-bridge/gdm-syslog.log ]; then
                        tail -n 35 /run/android-bridge/gdm-syslog.log | sed 's/^/[systemd] sl: /'
                    fi
                    journalctl --no-pager -n 35 -o cat 2>&1 | sed 's/^/[systemd] j: /' || echo "[systemd] j-rc=$?"
                    if [ -s /run/android-bridge/gdm-debug.log ]; then
                        grep -v -E 'libselinux|PR_SET_MM|Reading /|: setting ' /run/android-bridge/gdm-debug.log | tail -n 35 | sed 's/^/[systemd] gd: /' || true
                    fi
                    if [ -s /var/log/gdm3/greeter.log ]; then
                        tail -n 20 /var/log/gdm3/greeter.log | sed 's/^/[systemd] gdm-gl: /'
                    fi
                fi
                """.trimIndent()
            }
            hasGreetd -> """
                if [ -x /usr/sbin/greetd ]; then
                    if [ "${if (hasGnomeHeadless) "1" else "0"}" = "1" ] && [ -z "${if (autoLogin != null) "autologin" else ""}" ]; then
                        k=0
                        while [ "${'$'}k" -lt 60 ]; do
                            if gdbus call --system --dest org.gnome.DisplayManager \
                                --object-path /org/gnome/DisplayManager/Manager \
                                --method org.freedesktop.DBus.Properties.Get \
                                org.gnome.DisplayManager.Manager Version >/dev/null 2>&1; then
                                echo "[systemd] org.gnome.DisplayManager ready"
                                break
                            fi
                            sleep 0.1
                            k=$((k + 1))
                        done
                    fi
                    echo "[systemd] starting dl-display.service (greetd)"
                    systemd-run --no-block --unit=dl-display.service \
                        --property=Environment=WAYLAND_DISPLAY=/run/android-bridge/wayland-0 \
                        --property=Environment=DBUS_SYSTEM_BUS_ADDRESS=unix:path=/run/dbus/system_bus_socket \
                        $gpuPropArgs \
                        /usr/sbin/greetd --config /run/android-bridge/greetd-systemd.toml --socket-path /run/greetd.sock || true
                fi
            """.trimIndent()
            guestPathExists("/usr/local/bin/droidlinux-session") -> """
                echo "[systemd] starting dl-display.service (droidlinux-session)"
                systemd-run --no-block --unit=dl-display.service \
                    --property=User=${defaultUser} \
                    --property=Environment=WAYLAND_DISPLAY=/run/android-bridge/wayland-0 \
                    --property=Environment=XDG_RUNTIME_DIR=/run/user/${defaultUid} \
                    --property=Environment=DBUS_SYSTEM_BUS_ADDRESS=unix:path=/run/dbus/system_bus_socket \
                    $gpuPropArgs \
                    ${effectiveSessionCommand("/usr/local/bin/droidlinux-session", gpuWrapperReady)} || true
            """.trimIndent()
            else -> ""
        }
        bootstrapScript.writeText(
            """
            #!/bin/bash
            exec >> /run/android-bridge/systemd-bootstrap.log 2>&1
            set -u
            export PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
            export DBUS_SYSTEM_BUS_ADDRESS=unix:path=/run/dbus/system_bus_socket
            i=0
            while [ "${'$'}i" -lt 80 ]; do
                [ -S /run/dbus/system_bus_socket ] && break
                sleep 0.2
                i=$((i + 1))
            done
            if [ ! -S /run/dbus/system_bus_socket ]; then
                echo "[systemd] ERROR: /run/dbus/system_bus_socket not ready"
                exit 1
            fi
            echo "[systemd] dbus.service ready (state=$(systemctl is-system-running || true))"
            wait_bus_names=""
            if [ "$(readlink -f /etc/systemd/system/systemd-logind.service 2>/dev/null || true)" = "/dev/null" ] && \
               [ -x /usr/lib/systemd/systemd-logind ]; then
                echo "[systemd] starting dl-logind.service (image masked systemd-logind.service)"
                systemd-run --no-block --unit=dl-logind.service \
                    --property=Type=dbus --property=BusName=org.freedesktop.login1 \
                    /usr/lib/systemd/systemd-logind || true
                wait_bus_names="${'$'}wait_bus_names org.freedesktop.login1"
            fi
            if [ -x /usr/lib/polkit-1/polkitd ]; then
                systemctl start polkit-agent-helper.socket 2>/dev/null || true
                echo "[systemd] starting dl-polkit.service"
                systemd-run --no-block --unit=dl-polkit.service \
                    --property=Type=dbus --property=BusName=org.freedesktop.PolicyKit1 \
                    /usr/lib/polkit-1/polkitd --no-debug --log-level=notice || true
                wait_bus_names="${'$'}wait_bus_names org.freedesktop.PolicyKit1"
            fi
            if [ -x /usr/libexec/accounts-daemon ]; then
                echo "[systemd] starting dl-accounts.service"
                systemd-run --no-block --unit=dl-accounts.service \
                    --property=Type=dbus --property=BusName=org.freedesktop.Accounts \
                    /usr/libexec/accounts-daemon || true
                ${if (useGdm3) """wait_bus_names="${'$'}wait_bus_names org.freedesktop.Accounts"""" else ""}
            fi
            # Wait briefly for logind and polkitd before starting the display session so
            # desktop shells (e.g. GNOME Shell polkitAgent) can register their auth agent on boot.
            for svc in ${'$'}wait_bus_names; do
                w=0
                while [ "${'$'}w" -lt 30 ]; do
                    if gdbus call --system --dest org.freedesktop.DBus \
                        --object-path /org/freedesktop/DBus \
                        --method org.freedesktop.DBus.NameHasOwner \
                        "${'$'}svc" 2>/dev/null | grep -q "true"; then
                        echo "[systemd] ${'$'}svc ready"
                        break
                    fi
                    sleep 0.1
                    w=$((w + 1))
                done
            done
            $userStartBlock
            j=0
            while [ "${'$'}j" -lt 50 ]; do
                [ -S /run/android-bridge/wayland-0 ] && break
                sleep 0.1
                j=$((j + 1))
            done
            $displayStartBlock
            echo "[systemd] bootstrap complete"
            """.trimIndent() + "\n",
        )
        runCatching { Os.chmod(bootstrapScript.absolutePath, 0x1ed) } // 0755

        File(sysDir, "dl-bootstrap.service").writeText(
            """
            [Unit]
            Description=DroidLinux Runtime Bootstrap
            After=dbus.service systemd-journald.service

            [Service]
            Type=oneshot
            ExecStart=/bin/bash /run/android-bridge/systemd-bootstrap.sh
            StandardOutput=null
            StandardError=null
            """.trimIndent() + "\n",
        )
        val wantLink = File(wantsDir, "dl-bootstrap.service")
        runCatching {
            wantLink.delete()
            Os.symlink("../dl-bootstrap.service", wantLink.absolutePath)
        }

        // Translate systemd poweroff/reboot/halt targets into the host's power_action marker
        // so DesktopService shuts down cleanly in systemd PID 1 mode (without logind-shim).
        for ((target, action) in listOf(
            "poweroff.target" to "poweroff",
            "halt.target" to "poweroff",
            "reboot.target" to "reboot",
        )) {
            val unitName = "dl-$action-$target.service"
            File(sysDir, unitName).writeText(
                """
                [Unit]
                Description=DroidLinux Host $action Notification
                DefaultDependencies=no

                [Service]
                Type=oneshot
                ExecStart=/bin/sh -c 'echo $action > /run/android-bridge/power_action'
                StandardOutput=null
                StandardError=null
                """.trimIndent() + "\n",
            )
            val tWants = File(sysDir, "$target.wants").apply { mkdirs() }
            val tLink = File(tWants, unitName)
            runCatching {
                tLink.delete()
                Os.symlink("../$unitName", tLink.absolutePath)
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
