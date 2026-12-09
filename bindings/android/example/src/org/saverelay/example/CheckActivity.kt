package org.saverelay.example

import android.app.Activity
import android.os.Bundle
import android.util.Log
import java.io.File
import org.saverelay.FileCredentialStore
import org.saverelay.HttpUrlConnectionHost
import org.saverelay.SaveRelay

/**
 * The debug harness (#484): one save-relay check per `am start`, its JSON envelope in the app's
 * private folder and in logcat. Test-only; the APK is never shipped in a release.
 *
 * ```sh
 * adb shell am start -n org.saverelay.example/.CheckActivity --es check interfaceVersion
 * adb logcat -d -s SaveRelayCheck
 * adb shell run-as org.saverelay.example cat files/results/interfaceVersion.json
 * ```
 *
 * Every call runs on a worker thread. The extra `arg` is accepted for checks that take one; none
 * do yet, so it is ignored. No secret is written to a result or a log line.
 */
class CheckActivity : Activity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        val check = intent?.getStringExtra("check") ?: "list"
        Thread {
            val envelope = try {
                envelopeFor(check)
            } catch (t: Throwable) {
                errorEnvelope("internal", "the ${safeName(check)} check failed: ${t.javaClass.simpleName}")
            }
            publish(check, envelope)
            runOnUiThread { finish() }
        }.start()
    }

    private fun envelopeFor(check: String): String = when (check) {
        "list" -> LIST_ENVELOPE
        "interfaceVersion" -> interfaceVersionEnvelope()
        "status", "where", "syncOff" -> withRelay(check)
        else -> errorEnvelope("usage", "unknown check: ${safeName(check)}")
    }

    private fun interfaceVersionEnvelope(): String {
        val version = SaveRelay.interfaceVersion()
        return "{\"ok\":true,\"command\":\"interface-version\",\"data\":{\"version\":$version}}"
    }

    /** Creates the one library instance over the app's private folders, as `docs/android.md` shows. */
    private fun withRelay(check: String): String {
        val files = filesDir
        val host = HttpUrlConnectionHost(
            FileCredentialStore(File(files, "save-relay-credentials")),
            log = { line -> Log.w("SaveRelayCheck", line) },
        )
        val relay = SaveRelay(files.path, "$files/relay-data", "$files/relay-config", null, host)
        return relay.use {
            when (check) {
                "status" -> it.accountStatus()
                "where" -> it.whereOpen()
                else -> it.syncOff()
            }
        }
    }

    /** Writes `<filesDir>/results/<check>.json` (overwrite) and logs one `RESULT` line. */
    private fun publish(check: String, envelope: String) {
        val name = safeName(check)
        try {
            val results = File(filesDir, "results")
            results.mkdirs()
            File(results, "$name.json").writeText(envelope)
        } catch (t: Throwable) {
            Log.w("SaveRelayCheck", "could not write the $name result: ${t.javaClass.simpleName}")
        }
        Log.i("SaveRelayCheck", "RESULT $name $envelope")
    }

    private fun errorEnvelope(code: String, message: String): String =
        "{\"ok\":false,\"error\":{\"code\":${jsonString(code)},\"message\":${jsonString(message)}}}"

    private fun jsonString(text: String): String {
        val out = StringBuilder("\"")
        for (c in text) {
            when (c) {
                '\\' -> out.append("\\\\")
                '"' -> out.append("\\\"")
                '\n' -> out.append("\\n")
                '\r' -> out.append("\\r")
                '\t' -> out.append("\\t")
                else -> if (c < ' ') out.append(String.format("\\u%04x", c.code)) else out.append(c)
            }
        }
        return out.append('"').toString()
    }

    /** A check name is a file name and a log token: keep to the known names. */
    private fun safeName(check: String): String = if (check in CHECKS) check else "unknown"

    private companion object {
        val CHECKS = setOf("interfaceVersion", "status", "where", "syncOff", "list")
        const val LIST_ENVELOPE =
            "{\"ok\":true,\"command\":\"list\",\"data\":{\"checks\":" +
                "[\"interfaceVersion\",\"status\",\"where\",\"syncOff\",\"list\"]}}"
    }
}
