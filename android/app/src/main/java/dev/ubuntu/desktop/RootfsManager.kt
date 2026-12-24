package dev.ubuntu.desktop

import android.content.Context
import android.net.Uri
import android.system.Os
import java.io.BufferedInputStream
import java.io.File
import java.io.FileOutputStream
import java.util.zip.GZIPInputStream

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

    fun isRootfsReady(): Boolean = File(lowerDir, "bin/bash").exists() || File(lowerDir, "usr/bin/bash").exists()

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
     * Stream-extract a user-supplied Ubuntu 26.04.1 LTS tarball (`.tar` or `.tar.gz`).
     * For `.tar.xz`/`.tar.zst`, invokes bundled system `tar` if available.
     * Guards against `..` zip-slip traversal outside `lowerDir`.
     */
    fun importRootfsTarball(uri: Uri, onProgress: (String) -> Unit): Result<Unit> = runCatching {
        ensureRuntimeDirs()
        val rawName = uri.lastPathSegment?.lowercase().orEmpty()
        val tmpArchive = File(context.cacheDir, "import-rootfs.tar.tmp")
        onProgress("Copying tarball to staging cache...")
        context.contentResolver.openInputStream(uri)?.use { input ->
            FileOutputStream(tmpArchive).use { output -> input.copyTo(output, bufferSize = 64 * 1024) }
        } ?: error("Cannot open selected URI")

        try {
            val destPath = lowerDir.canonicalPath
            if (rawName.endsWith(".xz") || rawName.endsWith(".zst") || rawName.endsWith(".gz") || rawName.endsWith(".tar")) {
                onProgress("Extracting rootfs into ${lowerDir.name}/...")
                val pb = ProcessBuilder("tar", "--no-same-owner", "-xf", tmpArchive.absolutePath, "-C", destPath)
                    .redirectErrorStream(true)
                val proc = pb.start()
                val log = proc.inputStream.bufferedReader().readText()
                val exit = proc.waitFor()
                if (exit != 0) {
                    // Fallback pure-JVM extractor for `.tar.gz` / `.tar` when toybox tar lacks format flags.
                    if (rawName.endsWith(".gz") || rawName.endsWith(".tar")) {
                        extractSimpleTar(tmpArchive, lowerDir, rawName.endsWith(".gz"))
                    } else {
                        error("tar extraction failed (exit=$exit): $log")
                    }
                }
            } else {
                extractSimpleTar(tmpArchive, lowerDir, isGzip = false)
            }
            onProgress("Import complete.")
        } finally {
            tmpArchive.delete()
        }
    }

    private fun extractSimpleTar(archive: File, destDir: File, isGzip: Boolean) {
        val destCanonical = destDir.canonicalFile
        val baseIn = BufferedInputStream(archive.inputStream(), 64 * 1024)
        val stream = if (isGzip) GZIPInputStream(baseIn) else baseIn
        val header = ByteArray(512)
        val copyBuf = ByteArray(32 * 1024)

        stream.use { input ->
            while (true) {
                val read = readFully(input, header)
                if (read < 512 || header.all { it == 0.toByte() }) break

                val name = parseTarString(header, 0, 100)
                val prefix = parseTarString(header, 345, 155)
                val fullName = if (prefix.isNotEmpty()) "$prefix/$name" else name
                val size = parseTarOctal(header, 124, 12)
                val typeFlag = header[156].toInt().toChar()

                if (fullName.isNotEmpty()) {
                    val outFile = File(destCanonical, fullName).canonicalFile
                    if (!outFile.path.startsWith(destCanonical.path)) {
                        error("Blocked tar path traversal: $fullName")
                    }
                    when (typeFlag) {
                        '5' -> outFile.mkdirs()
                        '2' -> {
                            val linkTarget = parseTarString(header, 157, 100)
                            outFile.parentFile?.mkdirs()
                            outFile.delete()
                            runCatching { Os.symlink(linkTarget, outFile.path) }
                        }
                        '0', '\u0000' -> {
                            outFile.parentFile?.mkdirs()
                            FileOutputStream(outFile).use { fos ->
                                var remaining = size
                                while (remaining > 0) {
                                    val chunk = minOf(remaining, copyBuf.size.toLong()).toInt()
                                    val n = input.read(copyBuf, 0, chunk)
                                    if (n <= 0) break
                                    fos.write(copyBuf, 0, n)
                                    remaining -= n
                                }
                            }
                            val mode = parseTarOctal(header, 100, 8).toInt() and 0x1ff
                            runCatching { Os.chmod(outFile.path, mode) }
                            skipPadding(input, size)
                            continue
                        }
                        else -> {}
                    }
                }
                skipBytes(input, size)
                skipPadding(input, size)
            }
        }
    }

    private fun readFully(input: java.io.InputStream, buf: ByteArray): Int {
        var total = 0
        while (total < buf.size) {
            val n = input.read(buf, total, buf.size - total)
            if (n < 0) break
            total += n
        }
        return total
    }

    private fun skipBytes(input: java.io.InputStream, count: Long) {
        var rem = count
        val sink = ByteArray(4096)
        while (rem > 0) {
            val n = input.read(sink, 0, minOf(rem, sink.size.toLong()).toInt())
            if (n <= 0) break
            rem -= n
        }
    }

    private fun skipPadding(input: java.io.InputStream, size: Long) {
        val rem = (512 - (size % 512)) % 512
        if (rem > 0) skipBytes(input, rem)
    }

    private fun parseTarString(buf: ByteArray, offset: Int, len: Int): String {
        var end = offset
        while (end < offset + len && buf[end] != 0.toByte()) end++
        return String(buf, offset, end - offset, Charsets.UTF_8)
    }

    private fun parseTarOctal(buf: ByteArray, offset: Int, len: Int): Long {
        val s = parseTarString(buf, offset, len).trim()
        if (s.isEmpty()) return 0L
        return s.toLongOrNull(8) ?: 0L
    }

    companion object {
        private const val KEY_PROFILE = "active_profile"
        private const val KEY_SAF_URI = "saf_android_uri"
    }
}
