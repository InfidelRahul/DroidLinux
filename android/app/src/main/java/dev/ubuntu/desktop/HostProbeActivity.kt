package dev.ubuntu.desktop

import android.app.Activity
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.os.Build
import android.os.Bundle
import android.util.Log
import android.view.View
import android.view.WindowInsets
import android.widget.Button
import android.widget.TextView
import android.widget.Toast
import java.io.File
import java.util.concurrent.Executors

/**
 * Minimal Phase 0 launcher that executes `nativeLibraryDir/libhostprobe.so`
 * inside Android's `untrusted_app` SELinux domain and logs the full report
 * under tag `DroidLinuxProbe`.
 */
class HostProbeActivity : Activity() {
    private val executor = Executors.newSingleThreadExecutor()
    private lateinit var outputText: TextView
    private var jsonMode = false
    private var lastReport = ""

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        setContentView(R.layout.activity_host_probe)

        outputText = findViewById(R.id.outputText)
        val root = findViewById<View>(android.R.id.content)
        val basePad = (12 * resources.displayMetrics.density).toInt()
        root.setOnApplyWindowInsetsListener { v, insets ->
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                val sb = insets.getInsets(WindowInsets.Type.systemBars() or WindowInsets.Type.displayCutout())
                v.setPadding(basePad + sb.left, basePad + sb.top, basePad + sb.right, basePad + sb.bottom)
            } else {
                @Suppress("DEPRECATION")
                v.setPadding(
                    basePad + insets.systemWindowInsetLeft,
                    basePad + insets.systemWindowInsetTop,
                    basePad + insets.systemWindowInsetRight,
                    basePad + insets.systemWindowInsetBottom,
                )
            }
            insets
        }
        findViewById<Button>(R.id.btnRerun).setOnClickListener { runProbe() }
        findViewById<Button>(R.id.btnToggleJson).setOnClickListener {
            jsonMode = !jsonMode
            runProbe()
        }
        findViewById<Button>(R.id.btnCopy).setOnClickListener {
            val clipboard = getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
            clipboard.setPrimaryClip(ClipData.newPlainText("DroidLinux host-probe", lastReport))
            Toast.makeText(this, "Copied host-probe report", Toast.LENGTH_SHORT).show()
        }

        runProbe()
    }

    override fun onDestroy() {
        executor.shutdownNow()
        super.onDestroy()
    }

    private fun runProbe() {
        outputText.text = getString(R.string.probe_running)
        val useJson = jsonMode
        executor.execute {
            val probeFile = File(applicationInfo.nativeLibraryDir, "libhostprobe.so")
            val report = if (!probeFile.exists()) {
                "ERROR: missing ${probeFile.absolutePath}\n" +
                    "Build host-probe and copy it to android/app/src/main/jniLibs/arm64-v8a/libhostprobe.so"
            } else {
                try {
                    val cmd = if (useJson) {
                        listOf(probeFile.absolutePath, "--json")
                    } else {
                        listOf(probeFile.absolutePath)
                    }
                    val process = ProcessBuilder(cmd)
                        .redirectErrorStream(true)
                        .start()
                    val stdout = process.inputStream.bufferedReader().readText()
                    val exitCode = process.waitFor()
                    val text = "$stdout\n[exit_code=$exitCode]"
                    // Split long logcat lines cleanly so nothing is truncated at 4 KiB.
                    text.lineSequence().forEach { line -> Log.i(TAG, line) }
                    text
                } catch (t: Throwable) {
                    val err = "ERROR executing ${probeFile.absolutePath}: ${t::class.java.simpleName}: ${t.message}"
                    Log.e(TAG, err, t)
                    err
                }
            }

            runOnUiThread {
                lastReport = report
                outputText.text = report
            }
        }
    }

    companion object {
        private const val TAG = "DroidLinuxProbe"
    }
}
