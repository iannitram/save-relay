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
    private var poller: Thread? = null

    /** Set by [stop] while the download call winds down; a start in that window sets [restart]. */
    private var stopping = false
    private var restart = false
    private var running = false

    /** False for a stop that relaunches (a network cancel), so its interrupted finish stays quiet. */
    private var reportFinish = true

    private var activeSink: GameFilesProgressSink? = null

    /** When the current run last reported a new byte; a fresh run starts at [launch]. */
    private var progressAt = 0L
    private var lastBytes = 0L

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

    /**
     * Stops the current run from outside. The download call returns on its own; this waits not.
     * With [reportFinish] false the ended run stays quiet: a network cancel uses this, then
     * starts the run again once the network is unmetered, so the service is not ended.
     */
    fun stop(reportFinish: Boolean = true) {
        synchronized(lock) {
            val current = worker
            if (current != null && current.isAlive) {
                stopping = true
                restart = false
                running = false
                this.reportFinish = reportFinish
                engine.cancel()
            } else {
                worker = null
                poller = null
                stopping = false
                restart = false
                running = false
                this.reportFinish = true
                release(this)
            }
        }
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
            reportFinish = true
            engine.cancel()
            return true
        }
    }

    /** Whether a run has been started and has not been stopped or finished. */
    val isRunning: Boolean
        get() = synchronized(lock) { running }

    /** Waits at most [timeoutMs] for the current run (and any restart) to end; true when idle. */
    fun awaitIdle(timeoutMs: Long): Boolean {
        if (timeoutMs <= 0L) return synchronized(lock) { worker == null }
        val timeoutNanos = java.util.concurrent.TimeUnit.MILLISECONDS.toNanos(timeoutMs)
        val deadline = System.nanoTime() + timeoutNanos
        while (true) {
            val current = synchronized(lock) { worker } ?: return true
            val remainingNanos = deadline - System.nanoTime()
            if (remainingNanos <= 0L) return synchronized(lock) { worker == null }
            val remainingMs = (remainingNanos + 999_999L) / 1_000_000L
            current.join(remainingMs)
        }
    }

    /** The generation of the current or last run, for the generation test. */
    internal fun currentGeneration(): Int = generation.get()

    /**
     * Reports one poll to the run [gen] and updates the stuck clock on a new byte count. A stale
     * run (its generation no longer current), a stopping run, or a non-running snapshot (such as
     * `data: null` or a previous run's terminal state) is ignored.
     */
    internal fun reportProgress(gen: Int, progress: GameFilesProgress) {
        val sink: GameFilesProgressSink?
        synchronized(lock) {
            if (generation.get() != gen || stopping) return
            if (progress.state != "running") return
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
        var reportFail = fail
        var reportInterrupted = interrupted
        var report = true
        val sink: GameFilesProgressSink?
        synchronized(lock) {
            if (generation.get() != gen) return
            if (stopping) reportInterrupted = true
            val restarted = try {
                relaunched()
            } catch (t: Throwable) {
                reportFail = t.message ?: t.toString()
                false
            }
            if (restarted) return
            generation.incrementAndGet()
            val oldPoller = poller
            poller = null
            oldPoller?.interrupt()
            worker = null
            running = false
            sink = activeSink
            report = reportFinish
            reportFinish = true
            release(this)
        }
        if (report) sink?.onFinish(reportFail, reportInterrupted)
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
        val oldPoller = poller
        poller = null
        oldPoller?.interrupt()
        var runStarted = false
        try {
            val now = clock.millis()
            claim(this)
            val gen = generation.incrementAndGet()
            val run = Thread({ runLoop(gen) }, "game-files-download")
            run.isDaemon = true
            val poll = Thread({ progressLoop(gen) }, "game-files-download-progress")
            poll.isDaemon = true
            stopping = false
            restart = false
            running = true
            reportFinish = true
            progressAt = now
            lastBytes = 0L
            worker = run
            poller = poll
            run.start()
            runStarted = true
            try {
                poll.start()
            } catch (t: Throwable) {
                poller = null
                throw t
            }
        } catch (t: Throwable) {
            if (!runStarted) {
                generation.incrementAndGet()
                worker = null
                poller = null
                running = false
                stopping = false
                restart = false
                release(this)
            }
            throw t
        }
    }

    private fun runLoop(gen: Int) {
        val cancelledBeforeStart = synchronized(lock) {
            if (generation.get() != gen) return
            stopping
        }
        if (cancelledBeforeStart) {
            endRun(gen, null, true)
            return
        }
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

/**
 * The real engine: the adapter over [SaveRelay]'s game-file calls for one target. With
 * [readOnly] every download asks for a read-only install
 * ([SaveRelay.gameFilesDownloadReadOnly]).
 */
class SaveRelayGameFilesEngine @JvmOverloads constructor(
    private val relay: SaveRelay,
    private val appId: String?,
    private val destDir: String?,
    private val stateDir: String?,
    private val readOnly: Boolean = false,
) : GameFilesEngine {
    override fun download(): GameFilesOutcome =
        parseDownloadOutcome(
            if (readOnly) {
                relay.gameFilesDownloadReadOnly(appId, destDir, stateDir)
            } else {
                relay.gameFilesDownload(appId, destDir, stateDir)
            },
        )

    override fun progress(): GameFilesProgress =
        parseProgress(relay.gameFilesProgress())

    override fun cancel() {
        relay.gameFilesCancel()
    }

    companion object {
        internal fun parseDownloadOutcome(json: String): GameFilesOutcome {
            val root = parseJsonObject(json) ?: return GameFilesOutcome(false, null, null, null)
            val ok = root["ok"] as? Boolean ?: false
            val data = root["data"] as? Map<*, *>
            val error = root["error"] as? Map<*, *>
            return GameFilesOutcome(
                ok = ok,
                state = data?.get("state") as? String,
                errorCode = error?.get("code") as? String,
                errorMessage = error?.get("message") as? String,
            )
        }

        internal fun parseProgress(json: String): GameFilesProgress {
            val root = parseJsonObject(json) ?: return GameFilesProgress("", 0L, 0L, 0, 0)
            if (root["ok"] != true) return GameFilesProgress("", 0L, 0L, 0, 0)
            val data = root["data"] as? Map<*, *> ?: return GameFilesProgress("", 0L, 0L, 0, 0)
            return GameFilesProgress(
                state = data["state"] as? String ?: "",
                bytesDone = (data["bytes_done"] as? Long) ?: 0L,
                bytesTotal = (data["bytes_total"] as? Long) ?: 0L,
                filesDone = ((data["files_done"] as? Long) ?: 0L).toInt(),
                filesTotal = ((data["files_total"] as? Long) ?: 0L).toInt(),
            )
        }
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

private fun parseJsonObject(json: String): Map<String, Any?>? {
    val reader = JsonReader(json)
    val value = reader.parse() ?: return null
    @Suppress("UNCHECKED_CAST")
    return value as? Map<String, Any?>
}

private class JsonReader(private val s: String) {
    private var i = 0
    private var failed = false

    fun parse(): Any? {
        skipWs()
        val value = readValue(0)
        if (failed) return null
        skipWs()
        return if (i == s.length) value else null
    }

    private fun readValue(depth: Int): Any? {
        if (failed || depth > MAX_DEPTH) {
            failed = true
            return null
        }
        skipWs()
        if (i >= s.length) {
            failed = true
            return null
        }
        return when (s[i]) {
            '{' -> readObject(depth + 1)
            '[' -> readArray(depth + 1)
            '"' -> readString()
            't' -> readLiteral("true", true)
            'f' -> readLiteral("false", false)
            'n' -> readLiteral("null", null)
            '-', in '0'..'9' -> readNumber()
            else -> {
                failed = true
                null
            }
        }
    }

    private fun readObject(depth: Int): Map<String, Any?>? {
        i++ // '{'
        skipWs()
        val out = LinkedHashMap<String, Any?>()
        if (i < s.length && s[i] == '}') {
            i++
            return out
        }
        while (i < s.length) {
            skipWs()
            if (i >= s.length || s[i] != '"') {
                failed = true
                return null
            }
            val key = readString() ?: return null
            skipWs()
            if (i >= s.length || s[i] != ':') {
                failed = true
                return null
            }
            i++
            val value = readValue(depth)
            if (failed) return null
            out[key] = value
            skipWs()
            if (i >= s.length) {
                failed = true
                return null
            }
            when (s[i]) {
                ',' -> i++
                '}' -> {
                    i++
                    return out
                }
                else -> {
                    failed = true
                    return null
                }
            }
        }
        failed = true
        return null
    }

    private fun readArray(depth: Int): List<Any?>? {
        i++ // '['
        skipWs()
        val out = ArrayList<Any?>()
        if (i < s.length && s[i] == ']') {
            i++
            return out
        }
        while (i < s.length) {
            val value = readValue(depth)
            if (failed) return null
            out.add(value)
            skipWs()
            if (i >= s.length) {
                failed = true
                return null
            }
            when (s[i]) {
                ',' -> i++
                ']' -> {
                    i++
                    return out
                }
                else -> {
                    failed = true
                    return null
                }
            }
        }
        failed = true
        return null
    }

    private fun readString(): String? {
        i++ // '"'
        val out = StringBuilder()
        while (i < s.length) {
            val c = s[i++]
            if (c == '"') return out.toString()
            if (c == '\\') {
                if (i >= s.length) {
                    failed = true
                    return null
                }
                when (val escaped = s[i++]) {
                    '"' -> out.append('"')
                    '\\' -> out.append('\\')
                    '/' -> out.append('/')
                    'b' -> out.append('\b')
                    'f' -> out.append('\u000C')
                    'n' -> out.append('\n')
                    'r' -> out.append('\r')
                    't' -> out.append('\t')
                    'u' -> {
                        if (i + 4 > s.length) {
                            failed = true
                            return null
                        }
                        val unit = s.substring(i, i + 4).toIntOrNull(16)
                        if (unit == null) {
                            failed = true
                            return null
                        }
                        out.append(unit.toChar())
                        i += 4
                    }
                    else -> {
                        failed = true
                        return null
                    }
                }
            } else if (c < ' ') {
                failed = true
                return null
            } else {
                out.append(c)
            }
        }
        failed = true
        return null
    }

    private fun readLiteral(token: String, value: Any?): Any? {
        if (!s.startsWith(token, i)) {
            failed = true
            return null
        }
        i += token.length
        return value
    }

    private fun readNumber(): Number? {
        val start = i
        if (i < s.length && s[i] == '-') i++
        val intStart = i
        while (i < s.length && s[i] in '0'..'9') i++
        if (i == intStart) {
            failed = true
            return null
        }
        var isFloat = false
        if (i < s.length && s[i] == '.') {
            isFloat = true
            i++
            val fracStart = i
            while (i < s.length && s[i] in '0'..'9') i++
            if (i == fracStart) {
                failed = true
                return null
            }
        }
        if (i < s.length && (s[i] == 'e' || s[i] == 'E')) {
            isFloat = true
            i++
            if (i < s.length && (s[i] == '+' || s[i] == '-')) i++
            val expStart = i
            while (i < s.length && s[i] in '0'..'9') i++
            if (i == expStart) {
                failed = true
                return null
            }
        }
        val raw = s.substring(start, i)
        val num: Number? = if (isFloat) raw.toDoubleOrNull() else raw.toLongOrNull() ?: raw.toDoubleOrNull()
        if (num == null) failed = true
        return num
    }

    private fun skipWs() {
        while (i < s.length) {
            when (s[i]) {
                ' ', '\t', '\r', '\n' -> i++
                else -> return
            }
        }
    }

    companion object {
        private const val MAX_DEPTH = 64
    }
}
