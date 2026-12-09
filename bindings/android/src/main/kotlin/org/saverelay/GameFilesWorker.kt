package org.saverelay

/**
 * Keeps one game-file download moving for as long as the phone runs it, without any Android
 * class. The Android job and service shells are a later layer: this file only owns the run's
 * state machine, so a JVM test can drive it with a fake [GameFilesEngine] and [Clock].
 *
 * Use one [GameFilesWorker] per process (the companion guard refuses a second live one) and
 * call [start] once per request. The worker owns the engine call, the progress poll and every
 * transition between runs; the app only supplies the engine and a [GameFilesWorkerHost], which
 * carries the notification text, icon, tap screen and pause message and receives the progress
 * callbacks. No user-facing wording lives in this file.
 *
 * Rules, ported from the working reference implementation:
 * - start, stop and restart in place. A start while a worker is winding down after [stop]
 *   marks a restart; the old run then starts a fresh one instead of reporting the stop.
 * - the stuck rule: a run that reports no new bytes for [STUCK_MILLIS] is stuck. [restartIfStuck]
 *   cancels it and, when its download call returns, starts a fresh run for the same sink. A
 *   fresh run counts as moving before its first byte.
 * - the generation check: each run has a generation. A stale run, such as a progress poll still
 *   returning after its run ended, can neither report progress to, nor end, a newer run.
 * - a restart never issues a download call while the previous one still runs: it cancels, waits
 *   for the old call to return, then launches. The engine answers `busy` while an earlier call
 *   winds down, so this order is what keeps a restart from colliding with it.
 *
 * A run reports once to the current sink: a failure or a finished run with `fail`, and a run
 * stopped from outside with `interrupted` set. A restart swallows the old stop so the new run
 * reports for the sink instead.
 */
class GameFilesWorker(
    private val engine: GameFilesEngine,
    private val clock: Clock,
    private val host: GameFilesWorkerHost,
    private val pollMillis: Long = 250L,
) {
    private val lock = Any()

    private var worker: Thread? = null

    /** Set by [stop] while the download call winds down; a start in that window sets [restart]. */
    private var stopping = false
    private var restart = false
    private var running = false

    private var activeSink: GameFilesProgressSink? = null

    /** When the current run last reported a new byte; a fresh run starts at [launch]. */
    private var progressAt = 0L
    private var lastBytes = -1L

    /** One counter for every run: a stale run's number no longer matches. */
    private val generation = java.util.concurrent.atomic.AtomicInteger()

    /**
     * Starts a download, or joins the one already running. A live run reports to [sink]; a run
     * that was stopped and is still winding down starts a fresh one for it when it ends.
     */
    fun start(sink: GameFilesProgressSink = host.sink()) {
        synchronized(lock) {
            activeSink = sink
            val live = worker
            if (live != null && live.isAlive) {
                if (stopping) {
                    restart = true
                    running = true
                }
                return
            }
            launch()
        }
    }

    /** Stops the current run from outside. The download call returns on its own; this waits not. */
    fun stop() {
        var live = false
        synchronized(lock) {
            val current = worker
            if (current != null && current.isAlive) {
                stopping = true
                restart = false
                running = false
                live = true
            } else {
                worker = null
                stopping = false
                restart = false
                running = false
            }
        }
        if (live) engine.cancel()
    }

    /**
     * Ends a run that has reported no new bytes for [STUCK_MILLIS] and relaunches it for the
     * same sink once its download call returns. Returns false with no live run, a run that is
     * already stopping, or one that is still moving; the caller then starts a run itself.
     */
    fun restartIfStuck(): Boolean {
        synchronized(lock) {
            val current = worker ?: return false
            if (!current.isAlive || stopping) return false
            val now = clock.millis()
            if (now - progressAt <= STUCK_MILLIS) return false
            stopping = true
            restart = true
            running = true
            progressAt = now
        }
        engine.cancel()
        return true
    }

    /** Whether a run has been started and has not been stopped or finished. */
    val isRunning: Boolean
        get() = synchronized(lock) { running }

    /** Waits at most [timeoutMs] for the current run to end; true when no run remains. */
    fun awaitIdle(timeoutMs: Long): Boolean {
        val current = synchronized(lock) { worker } ?: return true
        current.join(timeoutMs)
        return synchronized(lock) { worker == null }
    }

    /** The generation of the current or last run, for the generation test. */
    internal fun currentGeneration(): Int = generation.get()

    /**
     * Reports one poll to the run [gen] and updates the stuck clock on a new byte count. A stale
     * run (its generation no longer current) or a stopping run is ignored.
     */
    internal fun reportProgress(gen: Int, progress: GameFilesProgress) {
        val sink: GameFilesProgressSink?
        synchronized(lock) {
            if (generation.get() != gen || stopping) return
            if (progress.bytesDone > lastBytes) {
                lastBytes = progress.bytesDone
                progressAt = clock.millis()
            }
            sink = activeSink
        }
        sink?.onProgress(progress.bytesDone, progress.bytesTotal)
    }

    /**
     * Ends the run [gen] once, to the current sink. A stale run cannot end a newer one; a run
     * that was restarted is discarded so the fresh run reports instead.
     */
    internal fun endRun(gen: Int, fail: String?, interrupted: Boolean) {
        var reportInterrupted = interrupted
        val sink: GameFilesProgressSink?
        synchronized(lock) {
            if (generation.get() != gen) return
            if (stopping) reportInterrupted = true
            if (relaunched()) return
            generation.incrementAndGet()
            worker = null
            running = false
            sink = activeSink
            release(this)
        }
        sink?.onFinish(fail, reportInterrupted)
    }

    /** Caller holds [lock]. Starts a fresh run, or the one a start asked for while stopping. */
    private fun relaunched(): Boolean {
        if (!restart) {
            stopping = false
            return false
        }
        launch()
        return true
    }

    /** Caller holds [lock]. */
    private fun launch() {
        claim(this)
        stopping = false
        restart = false
        running = true
        progressAt = clock.millis()
        lastBytes = -1L
        val gen = generation.incrementAndGet()
        val run = Thread({ runLoop(gen) }, "game-files-download")
        run.isDaemon = true
        worker = run
        run.start()
        val poll = Thread({ progressLoop(gen) }, "game-files-download-progress")
        poll.isDaemon = true
        poll.start()
    }

    private fun runLoop(gen: Int) {
        var fail: String? = null
        var interrupted = false
        try {
            val outcome = engine.download()
            if (!outcome.ok) {
                fail = outcome.errorMessage ?: outcome.errorCode ?: "error"
            } else if (outcome.state == "cancelled") {
                interrupted = true
            }
        } catch (t: Throwable) {
            fail = t.message ?: t.toString()
        }
        endRun(gen, fail, interrupted)
    }

    private fun progressLoop(gen: Int) {
        while (true) {
            if (generation.get() != gen) return
            val progress = try {
                engine.progress()
            } catch (t: Throwable) {
                null
            }
            if (progress != null) reportProgress(gen, progress)
            if (generation.get() != gen) return
            try {
                Thread.sleep(if (pollMillis < 1L) 1L else pollMillis)
            } catch (e: InterruptedException) {
                return
            }
        }
    }

    companion object {
        /** No new bytes for this long means the run is stuck. */
        const val STUCK_MILLIS = 60_000L

        private val registry = Any()
        private var owner: GameFilesWorker? = null

        /** One worker per process: a second live one is refused when it tries to launch. */
        private fun claim(worker: GameFilesWorker) {
            synchronized(registry) {
                val held = owner
                check(held == null || held === worker) {
                    "a game-files download worker is already running in this process"
                }
                owner = worker
            }
        }

        private fun release(worker: GameFilesWorker) {
            synchronized(registry) {
                if (owner === worker) owner = null
            }
        }
    }
}

/**
 * What the worker drives. It is a small wrapper over the three library calls so a test can fake
 * the blocking download, the polled progress and the cancel; [SaveRelayGameFilesEngine] binds
 * the app id and the two folders for a real [SaveRelay].
 */
interface GameFilesEngine {
    /** Blocks until the download completes, fails or is cancelled; never called concurrently. */
    fun download(): GameFilesOutcome

    /** The latest progress; returns at once. */
    fun progress(): GameFilesProgress

    /** Stops the running download after its current chunk is durable; returns at once. */
    fun cancel()
}

/** A typed view of a `gameFilesDownload` answer. */
data class GameFilesOutcome(
    val ok: Boolean,
    val state: String?,
    val errorCode: String?,
    val errorMessage: String?,
)

/** A typed view of a `gameFilesProgress` answer. */
data class GameFilesProgress(
    val state: String,
    val bytesDone: Long,
    val bytesTotal: Long,
    val filesDone: Int,
    val filesTotal: Int,
)

/** The real engine: the adapter over [SaveRelay]'s game-file calls for one target. */
class SaveRelayGameFilesEngine(
    private val relay: SaveRelay,
    private val appId: String?,
    private val destDir: String?,
    private val stateDir: String?,
) : GameFilesEngine {
    override fun download(): GameFilesOutcome {
        val json = relay.gameFilesDownload(appId, destDir, stateDir)
        return GameFilesOutcome(
            ok = jsonBool(json, "ok") ?: false,
            state = jsonString(json, "state"),
            errorCode = jsonString(json, "code"),
            errorMessage = jsonString(json, "message"),
        )
    }

    override fun progress(): GameFilesProgress {
        val json = relay.gameFilesProgress()
        return GameFilesProgress(
            state = jsonString(json, "state") ?: "",
            bytesDone = jsonLong(json, "bytes_done") ?: 0L,
            bytesTotal = jsonLong(json, "bytes_total") ?: 0L,
            filesDone = (jsonLong(json, "files_done") ?: 0L).toInt(),
            filesTotal = (jsonLong(json, "files_total") ?: 0L).toInt(),
        )
    }

    override fun cancel() {
        relay.gameFilesCancel()
    }
}

/** Receives what the user sees change, the reference's `ProgressSink` shape, with no wording. */
interface GameFilesProgressSink {
    fun onProgress(done: Long, total: Long)

    /** [fail] is null when the run finished; [interrupted] means it was stopped from outside. */
    fun onFinish(fail: String?, interrupted: Boolean)
}

/**
 * Everything the app supplies for its own UI: notification title, text and icon, the screen a
 * tap opens, the pause message, and the sink that receives progress and finish. The worker never
 * chooses any of that wording.
 */
interface GameFilesWorkerHost {
    val notificationTitle: String
    val notificationText: String
    val notificationIcon: String
    val tapScreen: String
    val pauseMessage: String

    /** The sink to report to when [GameFilesWorker.start] is called without one. */
    fun sink(): GameFilesProgressSink
}

/** A millisecond clock, injected so the stuck rule is testable without sleeping. */
fun interface Clock {
    fun millis(): Long
}

private fun jsonValue(json: String, key: String): String? {
    val token = "\"$key\""
    var from = 0
    while (true) {
        val at = json.indexOf(token, from)
        if (at < 0) return null
        var i = at + token.length
        while (i < json.length && json[i].isWhitespace()) i++
        if (i < json.length && json[i] == ':') {
            i++
            while (i < json.length && json[i].isWhitespace()) i++
            if (i >= json.length) return null
            if (json[i] != '"') {
                var end = i
                while (end < json.length && json[end] != ',' && json[end] != '}') end++
                return json.substring(i, end).trim()
            }
            return jsonStringAt(json, i)
        }
        from = at + token.length
    }
}

private fun jsonStringAt(json: String, start: Int): String? {
    val out = StringBuilder()
    var i = start + 1
    while (i < json.length) {
        val c = json[i++]
        if (c == '"') return out.toString()
        if (c == '\\' && i < json.length) {
            when (val escaped = json[i++]) {
                '"' -> out.append('"')
                '\\' -> out.append('\\')
                '/' -> out.append('/')
                'b' -> out.append('\b')
                'f' -> out.append('\u000C')
                'n' -> out.append('\n')
                'r' -> out.append('\r')
                't' -> out.append('\t')
                'u' -> {
                    if (i + 4 <= json.length) {
                        out.append(json.substring(i, i + 4).toInt(16).toChar())
                        i += 4
                    } else {
                        out.append(escaped)
                    }
                }
                else -> out.append(escaped)
            }
        } else {
            out.append(c)
        }
    }
    return null
}

private fun jsonString(json: String, key: String): String? {
    val raw = jsonValue(json, key) ?: return null
    if (raw == "null") return null
    return raw
}

private fun jsonLong(json: String, key: String): Long? =
    jsonValue(json, key)?.toLongOrNull()

private fun jsonBool(json: String, key: String): Boolean? {
    val raw = jsonValue(json, key) ?: return null
    return when (raw) {
        "true" -> true
        "false" -> false
        else -> null
    }
}
