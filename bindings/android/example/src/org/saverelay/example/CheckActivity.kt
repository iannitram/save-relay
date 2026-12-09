package org.saverelay.example

import android.app.Activity
import android.content.Intent
import android.os.Bundle
import android.util.Log
import java.io.File
import org.saverelay.FileCredentialStore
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
 * Every call runs on a worker thread. `setup`, `pull` and `push` read their own extras (see
 * `docs/android.md`); the extra `arg` is accepted and ignored. The password is read from the
 * `password` extra and never written to a result or a log line.
 */
class CheckActivity : Activity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        val check = intent?.getStringExtra("check") ?: "list"
        val extras = extrasFrom(intent)
        Thread {
            val envelope = try {
                envelopeFor(check, extras)
            } catch (t: Throwable) {
                errorEnvelope("internal", "the ${safeName(check)} check failed: ${t.javaClass.simpleName}")
            }
            publish(check, envelope)
            runOnUiThread { finish() }
        }.start()
    }

    private fun envelopeFor(check: String, extras: Extras): String = when (check) {
        "list" -> LIST_ENVELOPE
        "interfaceVersion" -> interfaceVersionEnvelope()
        "status" -> withRelay { it.accountStatus() }
        "where" -> withRelay { it.whereOpen() }
        "syncOff" -> withRelay { it.syncOff() }
        "setup" -> setupEnvelope(extras)
        "pull", "push" -> syncEnvelope(check, extras)
        else -> errorEnvelope("usage", "unknown check: ${safeName(check)}")
    }

    private fun interfaceVersionEnvelope(): String {
        val version = SaveRelay.interfaceVersion()
        return "{\"ok\":true,\"command\":\"interface-version\",\"data\":{\"version\":$version}}"
    }

    /** Creates the one library instance over the app's private folders, as `docs/android.md` shows. */
    private fun withRelay(block: (SaveRelay) -> String): String {
        val files = filesDir
        val host = CleartextTestHost(
            FileCredentialStore(File(files, "save-relay-credentials")),
            log = { line -> Log.w("SaveRelayCheck", line) },
        )
        val relay = SaveRelay(files.path, "$files/relay-data", "$files/relay-config", null, host)
        return relay.use { block(it) }
    }

    /**
     * `setup`: reads the three required extras by name first, so a missing one answers `usage`
     * before any [SaveRelay] is created, then passes the password once, to the library.
     */
    private fun setupEnvelope(extras: Extras): String {
        val server = extras.server ?: return missingExtra("setup", "server")
        val user = extras.user ?: return missingExtra("setup", "user")
        val password = extras.password ?: return missingExtra("setup", "password")
        return withRelay { relay -> relay.setup(server, user, password, extras.device, extras.root) }
    }

    /**
     * `pull` / `push`: checks the `game` extra and its id first, so a bad one answers `usage`
     * before any [SaveRelay] is created, then builds the harness's own manifest and saves folder.
     */
    private fun syncEnvelope(check: String, extras: Extras): String {
        val game = extras.game ?: return missingExtra(check, "game")
        if (!GAME_ID.matches(game)) {
            return errorEnvelope(
                "usage",
                "the $check check needs a game of 1 to 64 letters, digits or dashes, starting with a letter or digit",
            )
        }
        val saves = File(filesDir, "saves/$game")
        saves.mkdirs()
        val manifest = "{\"format\":1,\"id\":\"$game\",\"name\":\"Harness test game\"," +
            "\"saves\":{},\"saves_from\":\"launcher\",\"include\":[\"**/*\"]}"
        return withRelay { relay ->
            if (check == "pull") {
                relay.pull(manifest, saves.path, extras.resolve)
            } else {
                relay.push(manifest, saves.path, extras.resolve)
            }
        }
    }

    /** A missing required extra answers `usage` with its name only, never a value. */
    private fun missingExtra(check: String, name: String): String =
        errorEnvelope("usage", "the $check check needs --es $name")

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

    /** The extras `onCreate` reads, by name. A plain class: `toString` never prints a value. */
    private class Extras(
        val server: String?,
        val user: String?,
        val password: String?,
        val device: String?,
        val root: String?,
        val game: String?,
        val resolve: String?,
    )

    private fun extrasFrom(intent: Intent?): Extras = Extras(
        server = intent?.getStringExtra("server"),
        user = intent?.getStringExtra("user"),
        password = intent?.getStringExtra("password"),
        device = intent?.getStringExtra("device"),
        root = intent?.getStringExtra("root"),
        game = intent?.getStringExtra("game"),
        resolve = intent?.getStringExtra("resolve"),
    )

    private companion object {
        val CHECKS =
            setOf("interfaceVersion", "status", "where", "syncOff", "setup", "pull", "push", "list")
        val GAME_ID = Regex("[a-z0-9][a-z0-9-]{0,63}")
        const val LIST_ENVELOPE =
            "{\"ok\":true,\"command\":\"list\",\"data\":{\"checks\":" +
                "[\"interfaceVersion\",\"status\",\"where\",\"syncOff\",\"setup\",\"pull\",\"push\",\"list\"]}}"
    }
}
