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
 *  - `/etc/dl/boot.conf` or legacy `/etc/droidlinux/boot.conf` (highest priority, optional)
 *  - `/etc/os-release` (`PRETTY_NAME` / `NAME`)
 *  - `/etc/passwd` (first non-system user with uid in `1000..65533`, else `root:0`)
 *  - Generic entrypoint fallback (`/usr/local/bin/dl-session`, `/usr/local/bin/droidlinux-session`, `/sbin/init`, or shell)
 */
data class GpuRuntimeConfig(
    val path: String,
    val backend: String,
    val reason: String,
    val env: Map<String, String>,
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
     * Reads `/etc/dl/boot.conf` (or legacy `/etc/droidlinux/boot.conf`) if provided by the OS
     * image, otherwise auto-detects OS name (`/etc/os-release`), default user (`/etc/passwd`),
     * and boot entrypoint.
     */
    fun resolveBootConfig(): OsBootConfig {
        val confFile = overlayFile("/etc/dl/boot.conf") ?: overlayFile("/etc/droidlinux/boot.conf")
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
            overlayPathExists("/usr/bin/dl-session") ->
                listOf("/usr/bin/dl-session", "--no-shell")
            overlayPathExists("/usr/local/bin/dl-session") ->
                listOf(preferredShell, "/usr/local/bin/dl-session")
            overlayPathExists("/usr/local/bin/droidlinux-session") ->
                listOf(preferredShell, "/usr/local/bin/droidlinux-session")
            overlayPathExists("/sbin/init") ->
                listOf("/sbin/init")
            else ->
                listOf(preferredShell)
        }
    }

    /**
     * Checks that the deployed guest rootfs provides the glibc shared libraries required by
     * the bundled Turnip KGSL Vulkan ICD (`debian_trixie_arm64`, no `libdisplay-info` needed)
     * and Zink Gallium driver.
     */
    fun hasTurnipKgslGuestDeps(): Boolean {
        val required = listOf(
            "/lib/ld-linux-aarch64.so.1",
            "/usr/lib/aarch64-linux-gnu/libvulkan.so.1",
            "/usr/lib/aarch64-linux-gnu/libdrm.so.2",
            "/usr/lib/aarch64-linux-gnu/libstdc++.so.6",
            "/usr/lib/aarch64-linux-gnu/libz.so.1",
            "/usr/lib/aarch64-linux-gnu/libzstd.so.1",
            "/usr/lib/aarch64-linux-gnu/libexpat.so.1",
            "/usr/lib/aarch64-linux-gnu/libwayland-client.so.0",
            "/usr/lib/aarch64-linux-gnu/libX11-xcb.so.1",
            "/usr/lib/aarch64-linux-gnu/libxcb.so.1",
            "/usr/lib/aarch64-linux-gnu/libxcb-dri3.so.0",
            "/usr/lib/aarch64-linux-gnu/libxcb-present.so.0",
            "/usr/lib/aarch64-linux-gnu/libxcb-xfixes.so.0",
            "/usr/lib/aarch64-linux-gnu/libxcb-sync.so.1",
            "/usr/lib/aarch64-linux-gnu/libxcb-randr.so.0",
            "/usr/lib/aarch64-linux-gnu/libxcb-shm.so.0",
            "/usr/lib/aarch64-linux-gnu/libxshmfence.so.1",
            "/usr/lib/aarch64-linux-gnu/dri/zink_dri.so",
        )
        return required.all { guestPathExists(it) }
    }

    /**
     * Selects Path A (Adreno `/dev/kgsl-3d0` Turnip KGSL + Zink) when supported by both the
     * device and guest rootfs, or falls back cleanly to Path B (`gpu-host` + software renderer
     * until full Venus/gfxstream command proxying is implemented).
     *
     * Writes runtime-only artifacts under `files/run/gpu/` without modifying the guest rootfs.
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
        val assetStamp = "mfac-27.0.0-devel-20261129-r2-debian-trixie"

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
            GpuRuntimeConfig("A", "turnip-zink-kgsl", reason, env)
        } else {
            icdFile.delete()
            val env = linkedMapOf(
                "DROIDLINUX_GPU_PATH" to "B",
                "LIBGL_ALWAYS_SOFTWARE" to "1",
                "GSK_RENDERER" to "cairo",
            )
            val backend = if (maliRw) "venus-panvk-mali-fallback" else "llvmpipe-software"
            GpuRuntimeConfig("B", backend, fallbackReason, env)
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
        return config
    }

    data class DlDevRuntime(
        val sessionBin: File?,
        val binDir: File?,
        val fontDir: File?,
        val iconDir: File?,
        val binCount: Int,
        val fontCount: Int,
        val iconCount: Int,
    )

    /**
     * Extracts optional hot-swap dev runtime assets from `assets/dl/bin/` and
     * `assets/dl/fonts/` into `files/run/dl/{bin,fonts}/` without mutating the
     * guest rootfs or `dpkg` database. Stale entries are removed so downgrading
     * the APK rolls back cleanly.
     */
    fun prepareDlDevRuntime(log: (String) -> Unit): DlDevRuntime {
        val dlDir = File(runDir, "dl").apply { mkdirs() }
        runCatching { Os.chmod(dlDir.absolutePath, 0x1ed) } // 0755

        val binDir = File(dlDir, "bin")
        val fontDir = File(dlDir, "fonts")

        val binAssets = runCatching {
            context.assets.list("dl/bin")?.toList().orEmpty()
        }.getOrDefault(emptyList())
        val fontAssets = runCatching {
            context.assets.list("dl/fonts")?.toList().orEmpty()
        }.getOrDefault(emptyList())

        var binCount = 0
        if (binAssets.isNotEmpty()) {
            binDir.mkdirs()
            runCatching { Os.chmod(binDir.absolutePath, 0x1ed) } // 0755
            val keep = binAssets.toSet()
            binDir.listFiles()?.forEach { f -> if (f.name !in keep) f.delete() }
            for (name in binAssets) {
                if (name.contains('/') || name.contains("..") || name.isBlank()) continue
                val dest = File(binDir, name)
                val tmp = File(binDir, "$name.tmp")
                val ok = runCatching {
                    val bytes = context.assets.open("dl/bin/$name").use { it.readBytes() }
                    val isElf = bytes.size >= 4 &&
                        bytes[0] == 0x7f.toByte() &&
                        bytes[1] == 'E'.code.toByte() &&
                        bytes[2] == 'L'.code.toByte() &&
                        bytes[3] == 'F'.code.toByte()
                    if (!isElf) {
                        log("[service] WARN: skipping non-ELF assets/dl/bin/$name")
                        return@runCatching false
                    }
                    if (!dest.isFile || !dest.readBytes().contentEquals(bytes)) {
                        FileOutputStream(tmp).use { it.write(bytes) }
                        Os.chmod(tmp.absolutePath, 0x1ed) // 0755
                        if (!tmp.renameTo(dest)) {
                            tmp.copyTo(dest, overwrite = true)
                            tmp.delete()
                        }
                        Os.chmod(dest.absolutePath, 0x1ed) // 0755
                    }
                    true
                }.onFailure { err ->
                    tmp.delete()
                    log("[service] WARN: failed to extract assets/dl/bin/$name: ${err.message}")
                }.getOrDefault(false)
                if (ok) binCount++
            }
        } else if (binDir.exists()) {
            binDir.deleteRecursively()
        }

        var fontCount = 0
        if (fontAssets.isNotEmpty()) {
            fontDir.mkdirs()
            runCatching { Os.chmod(fontDir.absolutePath, 0x1ed) } // 0755
            val keep = fontAssets.toSet()
            fontDir.listFiles()?.forEach { f -> if (f.name !in keep) f.delete() }
            for (name in fontAssets) {
                if (!name.endsWith(".dlfa") || name.contains('/') || name.contains("..")) continue
                val dest = File(fontDir, name)
                val tmp = File(fontDir, "$name.tmp")
                val ok = runCatching {
                    val bytes = context.assets.open("dl/fonts/$name").use { it.readBytes() }
                    if (bytes.size < 12 || bytes.copyOfRange(0, 4).decodeToString() != "DLFA") {
                        log("[service] WARN: skipping invalid assets/dl/fonts/$name")
                        return@runCatching false
                    }
                    if (!dest.isFile || !dest.readBytes().contentEquals(bytes)) {
                        FileOutputStream(tmp).use { it.write(bytes) }
                        Os.chmod(tmp.absolutePath, 0x1a4) // 0644
                        if (!tmp.renameTo(dest)) {
                            tmp.copyTo(dest, overwrite = true)
                            tmp.delete()
                        }
                        Os.chmod(dest.absolutePath, 0x1a4) // 0644
                    }
                    true
                }.onFailure { err ->
                    tmp.delete()
                    log("[service] WARN: failed to extract assets/dl/fonts/$name: ${err.message}")
                }.getOrDefault(false)
                if (ok) fontCount++
            }
        } else if (fontDir.exists()) {
            fontDir.deleteRecursively()
        }

        val iconDir = File(dlDir, "icons")
        val iconAssets = runCatching {
            context.assets.list("dl/icons")?.toList().orEmpty()
        }.getOrDefault(emptyList())
        var iconCount = 0
        if (iconAssets.isNotEmpty()) {
            iconDir.mkdirs()
            runCatching { Os.chmod(iconDir.absolutePath, 0x1ed) } // 0755
            val keep = iconAssets.toSet()
            iconDir.listFiles()?.forEach { f -> if (f.name !in keep) f.delete() }
            for (name in iconAssets) {
                if (!name.endsWith(".dlia") || name.contains('/') || name.contains("..")) continue
                val dest = File(iconDir, name)
                val tmp = File(iconDir, "$name.tmp")
                val ok = runCatching {
                    val bytes = context.assets.open("dl/icons/$name").use { it.readBytes() }
                    if (bytes.size < 8 || bytes.copyOfRange(0, 4).decodeToString() != "DLIA") {
                        log("[service] WARN: skipping invalid assets/dl/icons/$name")
                        return@runCatching false
                    }
                    if (!dest.isFile || !dest.readBytes().contentEquals(bytes)) {
                        FileOutputStream(tmp).use { it.write(bytes) }
                        Os.chmod(tmp.absolutePath, 0x1a4) // 0644
                        if (!tmp.renameTo(dest)) {
                            tmp.copyTo(dest, overwrite = true)
                            tmp.delete()
                        }
                        Os.chmod(dest.absolutePath, 0x1a4) // 0644
                    }
                    true
                }.onFailure { err ->
                    tmp.delete()
                    log("[service] WARN: failed to extract assets/dl/icons/$name: ${err.message}")
                }.getOrDefault(false)
                if (ok) iconCount++
            }
        } else if (iconDir.exists()) {
            iconDir.deleteRecursively()
        }

        val sessionOverride = File(binDir, "dl-session").takeIf { it.isFile }
            ?: prepareDlSessionRuntime(log)
        if (binCount > 0 || fontCount > 0 || iconCount > 0) {
            log("[service] Hot-swap dev overlay ready (bins=$binCount, fonts=$fontCount, icons=$iconCount)")
        }
        return DlDevRuntime(
            sessionBin = sessionOverride,
            binDir = binDir.takeIf { binCount > 0 },
            fontDir = fontDir.takeIf { fontCount > 0 },
            iconDir = iconDir.takeIf { iconCount > 0 },
            binCount = binCount,
            fontCount = fontCount,
            iconCount = iconCount,
        )
    }

    /**
     * Extracts the optional Linux-ABI `dl/dl-session` APK asset into `files/run/dl/dl-session`
     * without modifying the guest rootfs. Returns `null` when the asset is absent or invalid.
     */
    fun prepareDlSessionRuntime(log: (String) -> Unit): File? {
        val assetPath = "dl/dl-session"
        val hasAsset = runCatching {
            context.assets.list("dl")?.contains("dl-session") == true
        }.getOrDefault(false)
        if (!hasAsset) return null

        val dlDir = File(runDir, "dl").apply { mkdirs() }
        runCatching { Os.chmod(dlDir.absolutePath, 0x1ed) } // 0755
        val dest = File(dlDir, "dl-session")
        val tmp = File(dlDir, "dl-session.tmp")

        return runCatching {
            context.assets.open(assetPath).use { input ->
                FileOutputStream(tmp).use { output -> input.copyTo(output) }
            }
            val header = ByteArray(4)
            val read = FileInputStream(tmp).use { it.read(header) }
            val isElf = read == 4 &&
                header[0] == 0x7f.toByte() &&
                header[1] == 'E'.code.toByte() &&
                header[2] == 'L'.code.toByte() &&
                header[3] == 'F'.code.toByte()
            if (!isElf) {
                tmp.delete()
                log("[service] WARN: bundled assets/$assetPath is not a valid ELF binary")
                return null
            }
            Os.chmod(tmp.absolutePath, 0x1ed) // 0755
            if (!tmp.renameTo(dest)) {
                tmp.copyTo(dest, overwrite = true)
                tmp.delete()
            }
            Os.chmod(dest.absolutePath, 0x1ed) // 0755
            dest
        }.onFailure { err ->
            tmp.delete()
            log("[service] WARN: failed to extract assets/$assetPath: ${err.message}")
        }.getOrNull()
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
