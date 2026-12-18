package org.saverelay.example

import android.app.Activity
import android.content.Context
import android.content.Intent
import android.os.Bundle
import android.util.Log
import java.io.File
import java.util.concurrent.atomic.AtomicBoolean
import org.saverelay.FileCredentialStore
import org.saverelay.GameFilesDownload
import org.saverelay.GameFilesProgressSink
import org.saverelay.GameFilesWorkerHost
import org.saverelay.SaveRelay
import org.saverelay.SaveRelayGameFilesEngine
import org.saverelay.hubDiscover
import org.saverelay.hubPull

/**
 * The debug harness (#484, #518, #536): one save-relay check per `am start`, its JSON envelope in
 * the app's private folder and in logcat. Test-only; the APK is never shipped in a release.
 *
 * ```sh
 * adb shell am start -n org.saverelay.example/.CheckActivity --es check interfaceVersion
 * adb logcat -d -s SaveRelayCheck
 * adb shell run-as org.saverelay.example cat files/results/interfaceVersion.json
 * ```
 *
 * Every call runs on a worker thread over one process-wide [SaveRelay] instance, so long-lived
 * checks (`gameFilesDownloadJob`, `hubPairStart`/`hubPairFinish`, `hubPull`/`hubCancel`) share the
 * same native host across `am start` invocations and `JobService` callbacks. The password is read
 * from the `password` extra and never written to a result or a log line.
 */
class CheckActivity : Activity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        dispatch(intent, finishWhenDone = true)
    }

    override fun onNewIntent(intent: Intent?) {
        super.onNewIntent(intent)
        setIntent(intent)
        dispatch(intent, finishWhenDone = false)
    }

    private fun dispatch(intent: Intent?, finishWhenDone: Boolean) {
        val check = intent?.getStringExtra("check") ?: "list"
        val extras = extrasFrom(intent)
        if (check == "gameFilesDownloadJob") {
            startDownloadJob(extras)
            return
        }
        Thread {
            val envelope = try {
                envelopeFor(check, extras)
            } catch (t: Throwable) {
                errorEnvelope("internal", "the ${safeName(check)} check failed: ${t.javaClass.simpleName}")
            }
            publish(applicationContext, check, envelope)
            if (finishWhenDone) {
                runOnUiThread { finish() }
            }
        }.start()
    }

    private fun envelopeFor(check: String, extras: Extras): String = when (check) {
        "list" -> LIST_ENVELOPE
        "interfaceVersion" -> interfaceVersionEnvelope()
        "status" -> sharedRelay(applicationContext).accountStatus()
        "where" -> sharedRelay(applicationContext).whereOpen()
        "syncOff" -> sharedRelay(applicationContext).syncOff()
        "setup" -> setupEnvelope(extras)
        "pull", "push" -> syncEnvelope(check, extras)
        "gameFilesInstalled" -> gameFilesInstalledEnvelope(extras)
        "gameFilesCleanup" -> gameFilesCleanupEnvelope(extras)
        "hubVersion" -> hubVersionEnvelope()
        "hubDiscover" -> hubDiscoverEnvelope(extras)
        "hubPaired" -> hubPairedEnvelope(extras)
        "hubPairStart" -> hubPairStartEnvelope(extras)
        "hubPairFinish" -> hubPairFinishEnvelope(extras)
        "hubPull" -> hubPullEnvelope(extras)
        "hubProgress" -> sharedRelay(applicationContext).hubProgress()
        "hubCancel" -> sharedRelay(applicationContext).hubCancel()
        else -> errorEnvelope("usage", "unknown check: ${safeName(check)}")
    }

    private fun interfaceVersionEnvelope(): String {
        val version = SaveRelay.interfaceVersion()
        return "{\"ok\":true,\"command\":\"interface-version\",\"data\":{\"version\":$version}}"
    }

    private fun hubVersionEnvelope(): String {
        val version = sharedRelay(applicationContext).hubVersion()
        return "{\"ok\":true,\"command\":\"hub-version\",\"data\":{\"version\":$version}}"
    }

    /**
     * `setup`: reads the three required extras by name first, so a missing one answers `usage`
     * before any [SaveRelay] is created, then passes the password once, to the library.
     */
    private fun setupEnvelope(extras: Extras): String {
        val server = extras.server ?: return missingExtra("setup", "server")
        val user = extras.user ?: return missingExtra("setup", "user")
        val password = extras.password ?: return missingExtra("setup", "password")
        return sharedRelay(applicationContext).setup(server, user, password, extras.device, extras.root)
    }

    /**
     * `pull` / `push`: checks the `game` extra and its id first, so a bad one answers `usage`
     * before any [SaveRelay] is created, then builds the harness's own manifest and saves folder.
     */
    private fun syncEnvelope(check: String, extras: Extras): String {
        val game = extras.game ?: return missingExtra(check, "game")
        if (!GAME_ID.matches(game)) {
            return invalidIdEnvelope(check, "game")
        }
        val saves = File(filesDir, "saves/$game")
        saves.mkdirs()
        val manifest = "{\"format\":1,\"id\":\"$game\",\"name\":\"Harness test game\"," +
            "\"saves\":{},\"saves_from\":\"launcher\",\"include\":[\"**/*\"]}"
        val relay = sharedRelay(applicationContext)
        return if (check == "pull") {
            relay.pull(manifest, saves.path, extras.resolve)
        } else {
            relay.push(manifest, saves.path, extras.resolve)
        }
    }

    /**
     * `gameFilesDownloadJob` (#518): installs [SaveRelayGameFilesEngine] into [GameFilesDownload]
     * and calls [GameFilesDownload.start] while this Activity is in the foreground (required for
     * Android 14+ user-initiated jobs). Stays open until the job finishes (or the user/agent
     * backgrounds it); when the run completes (not merely interrupted by Wi-Fi off), verifies
     * hashes and publishes `results/gameFilesDownloadJob.json`.
     */
    private fun startDownloadJob(extras: Extras) {
        val app = extras.app
        if (app == null) {
            publish(applicationContext, "gameFilesDownloadJob", missingExtra("gameFilesDownloadJob", "app"))
            finish()
            return
        }
        if (!GAME_ID.matches(app)) {
            publish(applicationContext, "gameFilesDownloadJob", invalidIdEnvelope("gameFilesDownloadJob", "app"))
            finish()
            return
        }
        val appCtx = applicationContext
        val (destDir, stateDir) = downloadDirs(appCtx, "cloud", app)
        destDir.mkdirs()
        stateDir.mkdirs()
        val relay = sharedRelay(appCtx)
        val engine = SaveRelayGameFilesEngine(relay, app, destDir.path, stateDir.path)
        var lastLoggedBytes = -1L
        val sink = object : GameFilesProgressSink {
            override fun onProgress(done: Long, total: Long) {
                if (done != lastLoggedBytes) {
                    lastLoggedBytes = done
                    Log.i("SaveRelayCheck", "PROGRESS gameFilesDownloadJob done=$done total=$total")
                }
            }

            override fun onFinish(fail: String?, interrupted: Boolean) {
                Log.i(
                    "SaveRelayCheck",
                    "FINISH gameFilesDownloadJob interrupted=$interrupted fail=${fail ?: "none"}",
                )
                if (interrupted) return
                val envelope = if (fail != null) {
                    errorEnvelope("download", fail)
                } else {
                    relay.gameFilesInstalledWithVerify(app, destDir.path, stateDir.path, true)
                }
                publish(appCtx, "gameFilesDownloadJob", envelope)
                runOnUiThread {
                    if (!isFinishing && !isDestroyed) finish()
                }
            }
        }
        val host = object : GameFilesWorkerHost {
            override val notificationTitle = "save-relay check"
            override val notificationText = "Downloading test files"
            override val notificationIcon = ""
            override val tapScreen = CheckActivity::class.java.name
            override val pauseMessage = "Download paused"
            override fun sink(): GameFilesProgressSink = sink
        }
        GameFilesDownload.install(appCtx, engine, host)
        GameFilesDownload.start(appCtx)
        Log.i("SaveRelayCheck", "STARTED gameFilesDownloadJob app=$app")
    }

    private fun gameFilesInstalledEnvelope(extras: Extras): String {
        val app = extras.app ?: return missingExtra("gameFilesInstalled", "app")
        if (!GAME_ID.matches(app)) return invalidIdEnvelope("gameFilesInstalled", "app")
        val kind = extras.kind ?: "cloud"
        val verify = extras.verify?.equals("false", ignoreCase = true)?.not() ?: true
        val (destDir, stateDir) = downloadDirs(applicationContext, kind, app)
        return sharedRelay(applicationContext)
            .gameFilesInstalledWithVerify(app, destDir.path, stateDir.path, verify)
    }

    private fun gameFilesCleanupEnvelope(extras: Extras): String {
        val app = extras.app ?: return missingExtra("gameFilesCleanup", "app")
        if (!GAME_ID.matches(app)) return invalidIdEnvelope("gameFilesCleanup", "app")
        val kind = extras.kind ?: "cloud"
        val (_, stateDir) = downloadDirs(applicationContext, kind, app)
        return sharedRelay(applicationContext).gameFilesCleanup(stateDir.path)
    }

    private fun hubDiscoverEnvelope(extras: Extras): String {
        val app = extras.app ?: return missingExtra("hubDiscover", "app")
        if (!GAME_ID.matches(app)) return invalidIdEnvelope("hubDiscover", "app")
        val timeoutMs = extras.timeoutMs?.toIntOrNull() ?: 3000
        return sharedRelay(applicationContext).hubDiscover(applicationContext, app, timeoutMs)
    }

    private fun hubPairedEnvelope(extras: Extras): String {
        val app = extras.app ?: return missingExtra("hubPaired", "app")
        if (!GAME_ID.matches(app)) return invalidIdEnvelope("hubPaired", "app")
        return sharedRelay(applicationContext).hubPaired(app)
    }

    private fun hubPairStartEnvelope(extras: Extras): String {
        val app = extras.app ?: return missingExtra("hubPairStart", "app")
        if (!GAME_ID.matches(app)) return invalidIdEnvelope("hubPairStart", "app")
        val address = extras.address ?: return missingExtra("hubPairStart", "address")
        val hub = extras.hub ?: return missingExtra("hubPairStart", "hub")
        return sharedRelay(applicationContext).hubPairStart(app, address, hub)
    }

    private fun hubPairFinishEnvelope(extras: Extras): String {
        val raw = extras.accept ?: return missingExtra("hubPairFinish", "accept")
        val accept = when (raw.lowercase()) {
            "true", "1", "yes" -> true
            "false", "0", "no" -> false
            else -> return errorEnvelope("usage", "hubPairFinish accept must be true or false")
        }
        return sharedRelay(applicationContext).hubPairFinish(accept)
    }

    private fun hubPullEnvelope(extras: Extras): String {
        val app = extras.app ?: return missingExtra("hubPull", "app")
        if (!GAME_ID.matches(app)) return invalidIdEnvelope("hubPull", "app")
        val appCtx = applicationContext
        val (destDir, stateDir) = downloadDirs(appCtx, "hub", app)
        destDir.mkdirs()
        stateDir.mkdirs()
        val relay = sharedRelay(appCtx)
        val stopPolling = AtomicBoolean(false)
        val poller = Thread({
            var last = ""
            while (!stopPolling.get()) {
                val snap = relay.hubProgress()
                if (snap != last && snap.contains("\"state\"")) {
                    last = snap
                    Log.i("SaveRelayCheck", "PROGRESS hubPull $snap")
                }
                try {
                    Thread.sleep(250L)
                } catch (_: InterruptedException) {
                    break
                }
            }
        }, "hub-pull-progress")
        poller.isDaemon = true
        poller.start()
        return try {
            relay.hubPull(appCtx, app, extras.address, destDir.path, stateDir.path)
        } finally {
            stopPolling.set(true)
            poller.interrupt()
        }
    }

    private fun downloadDirs(context: Context, kind: String, app: String): Pair<File, File> {
        val base = if (kind == "hub") "hub-files" else "game-files"
        return File(context.filesDir, "$base/$app/dest") to File(context.filesDir, "$base/$app/state")
    }

    /** A missing required extra answers `usage` with its name only, never a value. */
    private fun missingExtra(check: String, name: String): String =
        errorEnvelope("usage", "the $check check needs --es $name")

    private fun invalidIdEnvelope(check: String, field: String): String =
        errorEnvelope(
            "usage",
            "the $check check needs a $field of 1 to 64 letters, digits or dashes, starting with a letter or digit",
        )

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

    /** The extras `onCreate` reads, by name. A plain class: `toString` never prints a value. */
    private class Extras(
        val server: String?,
        val user: String?,
        val password: String?,
        val device: String?,
        val root: String?,
        val game: String?,
        val resolve: String?,
        val app: String?,
        val kind: String?,
        val verify: String?,
        val timeoutMs: String?,
        val address: String?,
        val hub: String?,
        val accept: String?,
    )

    private fun extrasFrom(intent: Intent?): Extras = Extras(
        server = intent?.getStringExtra("server"),
        user = intent?.getStringExtra("user"),
        password = intent?.getStringExtra("password"),
        device = intent?.getStringExtra("device"),
        root = intent?.getStringExtra("root"),
        game = intent?.getStringExtra("game"),
        resolve = intent?.getStringExtra("resolve"),
        app = intent?.getStringExtra("app"),
        kind = intent?.getStringExtra("kind"),
        verify = intent?.getStringExtra("verify"),
        timeoutMs = intent?.getStringExtra("timeoutMs"),
        address = intent?.getStringExtra("address"),
        hub = intent?.getStringExtra("hub"),
        accept = intent?.getStringExtra("accept"),
    )

    private companion object {
        private val relayLock = Any()
        @Volatile
        private var relayInstance: SaveRelay? = null

        /** One process-wide [SaveRelay] over the app's private folders, as `docs/android.md` shows. */
        fun sharedRelay(context: Context): SaveRelay {
            relayInstance?.let { return it }
            return synchronized(relayLock) {
                relayInstance?.let { return it }
                val files = context.filesDir
                val host = CleartextTestHost(
                    FileCredentialStore(File(files, "save-relay-credentials")),
                    log = { line -> Log.w("SaveRelayCheck", line) },
                )
                SaveRelay(files.path, "$files/relay-data", "$files/relay-config", null, host).also {
                    relayInstance = it
                }
            }
        }

        /** Writes `<filesDir>/results/<check>.json` (overwrite) and logs one `RESULT` line. */
        fun publish(context: Context, check: String, envelope: String) {
            val name = safeName(check)
            try {
                val results = File(context.filesDir, "results")
                results.mkdirs()
                File(results, "$name.json").writeText(envelope)
            } catch (t: Throwable) {
                Log.w("SaveRelayCheck", "could not write the $name result: ${t.javaClass.simpleName}")
            }
            Log.i("SaveRelayCheck", "RESULT $name $envelope")
        }

        /** A check name is a file name and a log token: keep to the known names. */
        fun safeName(check: String): String = if (check in CHECKS) check else "unknown"

        val CHECKS = setOf(
            "interfaceVersion",
            "status",
            "where",
            "syncOff",
            "setup",
            "pull",
            "push",
            "gameFilesDownloadJob",
            "gameFilesInstalled",
            "gameFilesCleanup",
            "hubVersion",
            "hubDiscover",
            "hubPaired",
            "hubPairStart",
            "hubPairFinish",
            "hubPull",
            "hubProgress",
            "hubCancel",
            "list",
        )
        val GAME_ID = Regex("[a-z0-9][a-z0-9-]{0,63}")
        const val LIST_ENVELOPE =
            "{\"ok\":true,\"command\":\"list\",\"data\":{\"checks\":[" +
                "\"interfaceVersion\",\"status\",\"where\",\"syncOff\",\"setup\",\"pull\",\"push\"," +
                "\"gameFilesDownloadJob\",\"gameFilesInstalled\",\"gameFilesCleanup\"," +
                "\"hubVersion\",\"hubDiscover\",\"hubPaired\",\"hubPairStart\",\"hubPairFinish\"," +
                "\"hubPull\",\"hubProgress\",\"hubCancel\",\"list\"]}}"
    }
}
