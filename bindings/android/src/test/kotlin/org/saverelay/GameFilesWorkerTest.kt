package org.saverelay

import java.util.concurrent.CopyOnWriteArrayList
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit

private const val WAIT_SECONDS = 3L

private class FakeClock(@Volatile var now: Long = 0L) : Clock {
    override fun millis(): Long = now
}

private class DownloadGate(
    val outcome: GameFilesOutcome = GameFilesOutcome(true, "complete", null, null),
) {
    val started = CountDownLatch(1)
    val release = CountDownLatch(1)

    fun letFinish() {
        release.countDown()
    }
}

private class RecordingSink : GameFilesProgressSink {
    val progresses = CopyOnWriteArrayList<Pair<Long, Long>>()
    val finishes = CopyOnWriteArrayList<Pair<String?, Boolean>>()
    val progressed = CountDownLatch(1)
    val finished = CountDownLatch(1)

    override fun onProgress(done: Long, total: Long) {
        progresses.add(done to total)
        progressed.countDown()
    }

    override fun onFinish(fail: String?, interrupted: Boolean) {
        finishes.add(fail to interrupted)
        finished.countDown()
    }

    fun awaitProgress() {
        check(progressed.await(WAIT_SECONDS, TimeUnit.SECONDS)) { "no progress reported" }
    }

    fun awaitFinish() {
        check(finished.await(WAIT_SECONDS, TimeUnit.SECONDS)) { "no finish reported" }
    }
}

private class RecordingHost(var sinkValue: GameFilesProgressSink) : GameFilesWorkerHost {
    override val notificationTitle = "title"
    override val notificationText = "text"
    override val notificationIcon = "icon"
    override val tapScreen = "screen"
    override val pauseMessage = "paused"

    override fun sink(): GameFilesProgressSink = sinkValue
}

private class FakeEngine : GameFilesEngine {
    private val lock = Any()
    private val gates = CopyOnWriteArrayList<DownloadGate>()
    private var active = 0

    @Volatile
    var calls = 0
        private set
    @Volatile
    var busy = 0
        private set
    @Volatile
    var maxActive = 0
        private set
    @Volatile
    var cancelCalls = 0
        private set
    @Volatile
    var progressCalls = 0
        private set

    @Volatile
    var progress = GameFilesProgress("running", 0L, 100L, 0, 1)
    private var progressEntered = CountDownLatch(0)
    private var progressRelease = CountDownLatch(0)

    fun add(outcome: GameFilesOutcome = GameFilesOutcome(true, "complete", null, null)): DownloadGate {
        val gate = DownloadGate(outcome)
        gates.add(gate)
        return gate
    }

    fun blockProgress(entered: CountDownLatch, release: CountDownLatch) {
        synchronized(lock) {
            progressEntered = entered
            progressRelease = release
        }
    }

    fun activeDownloads(): Int = synchronized(lock) { active }

    override fun download(): GameFilesOutcome {
        val gate: DownloadGate
        synchronized(lock) {
            if (active > 0) {
                busy++
                return GameFilesOutcome(false, "error", "busy", "busy")
            }
            gate = gates[calls]
            calls++
            active++
            if (active > maxActive) maxActive = active
        }
        gate.started.countDown()
        gate.release.await()
        synchronized(lock) { active-- }
        return gate.outcome
    }

    override fun progress(): GameFilesProgress {
        val entered: CountDownLatch
        val release: CountDownLatch
        synchronized(lock) {
            entered = progressEntered
            release = progressRelease
            progressCalls++
        }
        entered.countDown()
        release.await()
        return progress
    }

    override fun cancel() {
        synchronized(lock) { cancelCalls++ }
    }
}

private fun started(gate: DownloadGate) {
    check(gate.started.await(WAIT_SECONDS, TimeUnit.SECONDS)) { "download did not start" }
}

/**
 * The engine an app built against takes four arguments; `readOnly` adds a five-argument
 * form beside it. Read by reflection, so it needs no native library.
 */
private fun testEngineKeepsItsFourArgumentConstructor() {
    val arities = SaveRelayGameFilesEngine::class.java.constructors.map { it.parameterCount }
    check(4 in arities) { "no 4-argument constructor: $arities" }
    check(5 in arities) { "no 5-argument constructor: $arities" }
}

private fun testStartAndFinish() {
    val engine = FakeEngine()
    val gate = engine.add()
    val sink = RecordingSink()
    val worker = GameFilesWorker(engine, FakeClock(), RecordingHost(sink), pollMillis = 5L)

    worker.start()
    check(worker.isRunning) { "a started worker is running" }
    started(gate)
    gate.letFinish()
    sink.awaitFinish()

    check(engine.calls == 1) { "expected one download, got ${engine.calls}" }
    check(engine.busy == 0) { "the first download got busy" }
    check(sink.finishes.size == 1) { "expected one finish, got ${sink.finishes}" }
    check(sink.finishes[0].first == null && !sink.finishes[0].second) {
        "a complete run finished without failure, got ${sink.finishes[0]}"
    }
    check(!worker.isRunning) { "a finished worker is not running" }
    check(worker.awaitIdle(WAIT_SECONDS * 1000)) { "finished worker did not become idle" }
}

private fun testStop() {
    val engine = FakeEngine()
    val gate = engine.add(GameFilesOutcome(true, "cancelled", null, null))
    val sink = RecordingSink()
    val worker = GameFilesWorker(engine, FakeClock(), RecordingHost(sink), pollMillis = 5L)

    worker.start()
    started(gate)
    worker.stop()
    check(engine.cancelCalls >= 1) { "stop cancels the download" }
    check(!worker.isRunning) { "a stopped worker is not running" }

    gate.letFinish()
    sink.awaitFinish()
    check(worker.awaitIdle(WAIT_SECONDS * 1000)) { "stopped worker did not become idle" }
    check(sink.finishes.size == 1) { "expected one finish, got ${sink.finishes}" }
    check(sink.finishes[0].second) { "a stopped run reports interrupted" }
    check(sink.finishes[0].first == null) { "a stopped run has no failure" }
}

private fun testStuckRestartLeavesOneRun() {
    val clock = FakeClock()
    val engine = FakeEngine()
    val first = engine.add()
    val second = engine.add()
    val sink = RecordingSink()
    val worker = GameFilesWorker(engine, clock, RecordingHost(sink), pollMillis = 5L)

    worker.start()
    started(first)
    sink.awaitProgress()
    clock.now = 60_000L
    check(!worker.restartIfStuck()) { "a fresh run is not stuck at 60 s" }
    clock.now = 60_001L
    check(worker.restartIfStuck()) { "a run with no new bytes for 60 s is stuck" }
    check(engine.cancelCalls == 1) { "a stuck restart cancels the old download" }

    check(engine.calls == 1) { "no new download starts while the old call runs" }
    check(engine.activeDownloads() == 1) { "the old call is still winding down" }

    first.letFinish()
    started(second)
    check(engine.calls == 2) { "the restart starts one fresh download, got ${engine.calls}" }
    check(engine.maxActive == 1) { "two downloads ran at once, max ${engine.maxActive}" }
    check(engine.busy == 0) { "a restart answered busy" }
    check(engine.activeDownloads() == 1) { "exactly one download runs after the restart" }

    second.letFinish()
    sink.awaitFinish()
    check(worker.awaitIdle(WAIT_SECONDS * 1000)) { "the restarted worker did not finish" }
    check(sink.finishes.size == 1) { "the restarted run reports once, got ${sink.finishes}" }
    check(sink.finishes[0].first == null && !sink.finishes[0].second) {
        "the fresh run finished normally, got ${sink.finishes[0]}"
    }
}

private fun testStaleGenerationCannotReportOrEnd() {
    val clock = FakeClock()
    val engine = FakeEngine()
    val first = engine.add()
    val second = engine.add()
    val firstSink = RecordingSink()
    val secondSink = RecordingSink()
    val host = RecordingHost(firstSink)
    val worker = GameFilesWorker(engine, clock, host, pollMillis = 5L)

    worker.start()
    started(first)
    val oldGeneration = worker.currentGeneration()
    first.letFinish()
    firstSink.awaitFinish()
    check(oldGeneration != worker.currentGeneration()) { "a finished run leaves its generation" }

    host.sinkValue = secondSink
    worker.start()
    started(second)
    val newGeneration = worker.currentGeneration()
    check(newGeneration != oldGeneration) { "the new run has a new generation" }

    worker.reportProgress(oldGeneration, GameFilesProgress("running", 99L, 100L, 1, 1))
    check(secondSink.progresses.none { it.first == 99L }) {
        "an old run reported progress to the new one: ${secondSink.progresses}"
    }

    worker.endRun(oldGeneration, "stale failure", false)
    check(secondSink.finishes.isEmpty()) { "an old run ended the new one: ${secondSink.finishes}" }
    check(worker.isRunning) { "the new run still runs after a stale end" }
    check(engine.calls == 2) { "the stale end did not start a download" }

    second.letFinish()
    secondSink.awaitFinish()
    check(worker.awaitIdle(WAIT_SECONDS * 1000)) { "the new run did not finish" }
    check(secondSink.finishes.size == 1) { "the new run reports once, got ${secondSink.finishes}" }
    check(secondSink.finishes[0].first == null && !secondSink.finishes[0].second) {
        "the new run finished normally, got ${secondSink.finishes[0]}"
    }
    check(firstSink.finishes.size == 1) { "the old run reported only its own finish" }
}

private fun testRestartDuringSlowCancel() {
    val clock = FakeClock()
    val engine = FakeEngine()
    val first = engine.add()
    val second = engine.add()
    val firstSink = RecordingSink()
    val secondSink = RecordingSink()
    val host = RecordingHost(firstSink)
    val worker = GameFilesWorker(engine, clock, host, pollMillis = 5L)

    worker.start()
    started(first)
    firstSink.awaitProgress()
    clock.now = 61_000L
    check(worker.restartIfStuck()) { "the stuck run restarts" }
    check(engine.cancelCalls == 1) { "the restart cancels" }

    host.sinkValue = secondSink
    worker.start()
    check(engine.calls == 1) { "a start during the slow cancel issues no download" }
    check(engine.busy == 0) { "a start during the slow cancel got busy" }
    check(engine.activeDownloads() == 1) { "the old download is still the only one" }

    first.letFinish()
    started(second)
    check(engine.calls == 2) { "the slow-cancel restart starts one download, got ${engine.calls}" }
    check(engine.maxActive == 1) { "two downloads overlapped, max ${engine.maxActive}" }
    check(engine.busy == 0) { "the slow-cancel restart got busy" }
    check(engine.activeDownloads() == 1) { "exactly one download runs after the restart" }

    second.letFinish()
    secondSink.awaitFinish()
    check(worker.awaitIdle(WAIT_SECONDS * 1000)) { "the restarted worker did not finish" }
    check(firstSink.finishes.isEmpty()) { "the restarted run did not tell the old sink: ${firstSink.finishes}" }
    check(secondSink.finishes.size == 1) { "the new sink reports once, got ${secondSink.finishes}" }
    check(secondSink.finishes[0].first == null && !secondSink.finishes[0].second) {
        "the fresh run finished normally, got ${secondSink.finishes[0]}"
    }
}

private fun testStopThenStartDuringSlowCancel() {
    val engine = FakeEngine()
    val first = engine.add(GameFilesOutcome(true, "cancelled", null, null))
    val second = engine.add()
    val firstSink = RecordingSink()
    val secondSink = RecordingSink()
    val worker = GameFilesWorker(engine, FakeClock(), RecordingHost(firstSink), pollMillis = 5L)

    worker.start(firstSink)
    started(first)
    worker.stop()
    check(engine.cancelCalls == 1) { "stop cancels the running download" }
    check(!worker.isRunning) { "stopped worker is not running" }

    worker.start(secondSink)
    check(worker.isRunning) { "start during slow cancel marks worker running again" }
    check(engine.calls == 1) { "start during slow cancel waits for old download to return" }
    check(engine.busy == 0) { "start during slow cancel got busy" }

    first.letFinish()
    started(second)
    check(engine.calls == 2) { "relaunch starts one download, got ${engine.calls}" }
    check(engine.maxActive == 1) { "downloads overlapped, max ${engine.maxActive}" }
    check(engine.busy == 0) { "relaunch got busy" }

    second.letFinish()
    secondSink.awaitFinish()
    check(worker.awaitIdle(WAIT_SECONDS * 1000)) { "relaunch did not finish" }
    check(firstSink.finishes.isEmpty()) { "old sink should not hear stop after relaunch: ${firstSink.finishes}" }
    check(secondSink.finishes.size == 1) { "new sink reports once, got ${secondSink.finishes}" }
    check(secondSink.finishes[0].first == null && !secondSink.finishes[0].second) {
        "relaunched run finished normally, got ${secondSink.finishes[0]}"
    }
}

private fun testStopOverridesPendingRestart() {
    val clock = FakeClock()
    val engine = FakeEngine()
    val first = engine.add(GameFilesOutcome(true, "cancelled", null, null))
    val sink = RecordingSink()
    val worker = GameFilesWorker(engine, clock, RecordingHost(sink), pollMillis = 5L)

    worker.start()
    started(first)
    clock.now = 61_000L
    check(worker.restartIfStuck()) { "stuck run schedules restart" }
    worker.stop()
    check(!worker.isRunning) { "stop clears running after pending restart" }

    first.letFinish()
    sink.awaitFinish()
    check(worker.awaitIdle(WAIT_SECONDS * 1000)) { "worker did not become idle" }
    check(engine.calls == 1) { "stop must prevent relaunch, got ${engine.calls} calls" }
    check(sink.finishes.size == 1 && sink.finishes[0].second) {
        "overridden restart reports interrupted, got ${sink.finishes}"
    }
}

private fun testBlockedProgressPollFromOldRunIgnored() {
    val engine = FakeEngine()
    val first = engine.add()
    val second = engine.add()
    val firstSink = RecordingSink()
    val secondSink = RecordingSink()
    val host = RecordingHost(firstSink)
    val worker = GameFilesWorker(engine, FakeClock(), host, pollMillis = 5L)

    val pollEntered = CountDownLatch(1)
    val pollRelease = CountDownLatch(1)
    engine.progress = GameFilesProgress("running", 77L, 100L, 1, 1)
    engine.blockProgress(pollEntered, pollRelease)

    worker.start()
    started(first)
    check(pollEntered.await(WAIT_SECONDS, TimeUnit.SECONDS)) { "first run progress poll did not enter" }

    first.letFinish()
    firstSink.awaitFinish()
    check(worker.awaitIdle(WAIT_SECONDS * 1000)) { "first run did not become idle" }

    // Unblock progress for the second run while the first run's poll is still parked on pollRelease.
    engine.progress = GameFilesProgress("running", 10L, 100L, 0, 1)
    engine.blockProgress(CountDownLatch(0), CountDownLatch(0))
    host.sinkValue = secondSink
    worker.start()
    started(second)
    secondSink.awaitProgress()

    pollRelease.countDown()
    second.letFinish()
    secondSink.awaitFinish()
    check(worker.awaitIdle(WAIT_SECONDS * 1000)) { "second run did not become idle" }
    check(secondSink.progresses.none { it.first == 77L }) {
        "blocked old poll reported stale bytes to new run: ${secondSink.progresses}"
    }
}

private fun testStuckClockAdvancesOnlyOnNewBytes() {
    val clock = FakeClock()
    val engine = FakeEngine()
    val first = engine.add()
    val second = engine.add()
    val third = engine.add()
    val sink = RecordingSink()
    val worker = GameFilesWorker(engine, clock, RecordingHost(sink), pollMillis = 5000L)

    worker.start()
    started(first)
    val gen1 = worker.currentGeneration()

    // Non-running progress snapshots (e.g. data: null or a previous run's terminal state) are ignored.
    clock.now = 30_000L
    worker.reportProgress(gen1, GameFilesProgress("", 50L, 100L, 0, 1))
    worker.reportProgress(gen1, GameFilesProgress("cancelled", 50L, 100L, 0, 1))
    check(sink.progresses.none { it.first == 50L }) {
        "non-running progress should be ignored: ${sink.progresses}"
    }

    // A 0-byte running poll at 30 s must not reset the stuck clock from launch (t = 0).
    worker.reportProgress(gen1, GameFilesProgress("running", 0L, 100L, 0, 1))
    clock.now = 60_001L
    check(worker.restartIfStuck()) { "0-byte poll at 30 s must not reset stuck timer" }

    first.letFinish()
    started(second)
    val gen2 = worker.currentGeneration()

    // Real bytes at 90_001 reset the stuck window to 90_001.
    clock.now = 90_001L
    worker.reportProgress(gen2, GameFilesProgress("running", 10L, 100L, 0, 1))
    clock.now = 150_001L
    check(!worker.restartIfStuck()) { "run that moved bytes at 90_001 is not stuck at 150_001" }
    clock.now = 150_002L
    check(worker.restartIfStuck()) { "run with no new bytes for > 60 s after last move is stuck" }

    second.letFinish()
    started(third)
    third.letFinish()
    sink.awaitFinish()
    check(worker.awaitIdle(WAIT_SECONDS * 1000)) { "restarted run did not finish" }
}

private fun testAwaitIdleWaitsAcrossRestart() {
    val clock = FakeClock()
    val engine = FakeEngine()
    val first = engine.add()
    val second = engine.add()
    val sink = RecordingSink()
    val worker = GameFilesWorker(engine, clock, RecordingHost(sink), pollMillis = 5L)

    check(worker.awaitIdle(0L)) { "idle worker answers awaitIdle(0) true" }

    worker.start()
    started(first)
    check(!worker.awaitIdle(0L)) { "running worker answers awaitIdle(0) false" }

    clock.now = 61_000L
    check(worker.restartIfStuck()) { "stuck run schedules restart" }

    val waiterStarted = CountDownLatch(1)
    val waiterDone = CountDownLatch(1)
    val waiterResult = java.util.concurrent.atomic.AtomicBoolean(false)
    val waiter = Thread {
        waiterStarted.countDown()
        waiterResult.set(worker.awaitIdle(WAIT_SECONDS * 1000))
        waiterDone.countDown()
    }
    waiter.isDaemon = true
    waiter.start()
    check(waiterStarted.await(WAIT_SECONDS, TimeUnit.SECONDS)) { "waiter did not start" }

    first.letFinish()
    started(second)
    check(waiterDone.count == 1L) { "awaitIdle returned early while restarted run was still active" }

    second.letFinish()
    check(waiterDone.await(WAIT_SECONDS, TimeUnit.SECONDS)) { "awaitIdle did not finish after restart completed" }
    check(waiterResult.get()) { "awaitIdle should return true once restarted run finishes" }
    sink.awaitFinish()
}

private fun testOneWorkerPerProcessAndNoLeakOnClockError() {
    val engine1 = FakeEngine()
    val gate1 = engine1.add()
    val sink1 = RecordingSink()
    val worker1 = GameFilesWorker(engine1, FakeClock(), RecordingHost(sink1), pollMillis = 5L)

    val engine2 = FakeEngine()
    val gate2 = engine2.add()
    val sink2 = RecordingSink()
    val worker2 = GameFilesWorker(engine2, FakeClock(), RecordingHost(sink2), pollMillis = 5L)

    worker1.start()
    started(gate1)

    val secondRefused = try {
        worker2.start()
        false
    } catch (e: IllegalStateException) {
        true
    }
    check(secondRefused) { "second live worker in the same process must be refused" }
    check(!worker2.isRunning) { "refused worker must not report running" }

    gate1.letFinish()
    sink1.awaitFinish()
    check(worker1.awaitIdle(WAIT_SECONDS * 1000)) { "first worker did not become idle" }

    // A failing clock during start() must not leak the process-wide guard.
    val throwingWorker = GameFilesWorker(
        FakeEngine(),
        Clock { throw RuntimeException("clock boom") },
        RecordingHost(RecordingSink()),
        pollMillis = 5L,
    )
    val startThrew = try {
        throwingWorker.start()
        false
    } catch (e: RuntimeException) {
        true
    }
    check(startThrew) { "clock error during start should propagate" }
    check(!throwingWorker.isRunning) { "failed start must not leave worker running" }

    // A failing clock during a relaunch must release the process-wide guard and finish the sink.
    val clockCalls = java.util.concurrent.atomic.AtomicInteger(0)
    val relaunchEngine = FakeEngine()
    val relaunchGate = relaunchEngine.add()
    val relaunchSink = RecordingSink()
    val relaunchWorker = GameFilesWorker(
        relaunchEngine,
        Clock {
            when (clockCalls.incrementAndGet()) {
                1 -> 0L
                2 -> 61_000L
                else -> throw RuntimeException("relaunch clock boom")
            }
        },
        RecordingHost(relaunchSink),
        pollMillis = 5000L,
    )
    relaunchWorker.start()
    started(relaunchGate)
    check(relaunchWorker.restartIfStuck()) { "relaunch should be scheduled" }
    relaunchGate.letFinish()
    relaunchSink.awaitFinish()
    check(relaunchWorker.awaitIdle(WAIT_SECONDS * 1000)) { "failed relaunch did not become idle" }
    check(relaunchSink.finishes.size == 1 && relaunchSink.finishes[0].first == "relaunch clock boom") {
        "failed relaunch should report error to sink, got ${relaunchSink.finishes}"
    }

    // Process-wide guard is free again, so worker2 can now run cleanly.
    worker2.start()
    started(gate2)
    gate2.letFinish()
    sink2.awaitFinish()
    check(worker2.awaitIdle(WAIT_SECONDS * 1000)) { "second worker did not finish" }
}

private fun testSinkCallbackDoesNotDeadlock() {
    val engine = FakeEngine()
    val gate = engine.add()
    val finished = CountDownLatch(1)
    lateinit var worker: GameFilesWorker
    val sink = object : GameFilesProgressSink {
        override fun onProgress(done: Long, total: Long) {
            worker.isRunning
            worker.restartIfStuck()
            gate.letFinish()
        }

        override fun onFinish(fail: String?, interrupted: Boolean) {
            worker.isRunning
            worker.stop()
            finished.countDown()
        }
    }
    worker = GameFilesWorker(engine, FakeClock(), RecordingHost(sink), pollMillis = 5L)
    worker.start()
    check(finished.await(WAIT_SECONDS, TimeUnit.SECONDS)) { "sink callback deadlocked" }
    check(worker.awaitIdle(WAIT_SECONDS * 1000)) { "worker did not become idle after callback" }
}

private fun testJsonParsing() {
    val complete = SaveRelayGameFilesEngine.parseDownloadOutcome(
        """{"ok":true,"command":"game-files-download","data":{"app_id":"a","state":"complete","files_done":2,"files_total":2,"bytes_done":100,"bytes_total":100,"current":null}}""",
    )
    check(complete == GameFilesOutcome(true, "complete", null, null)) { "bad complete: $complete" }

    val cancelled = SaveRelayGameFilesEngine.parseDownloadOutcome(
        """{"ok":true,"command":"game-files-download","data":{"app_id":"a","state":"cancelled","files_done":1,"files_total":2,"bytes_done":50,"bytes_total":100,"current":"dir/f2"}}""",
    )
    check(cancelled == GameFilesOutcome(true, "cancelled", null, null)) { "bad cancelled: $cancelled" }

    val errorWithEscapes = SaveRelayGameFilesEngine.parseDownloadOutcome(
        """{"ok":false,"command":"game-files-download","error":{"code":"server_error","message":"HTTP 500: \"ok\":true\n\\u0041\u0041","class":"retryable"}}""",
    )
    check(!errorWithEscapes.ok) { "error ok should be false: $errorWithEscapes" }
    check(errorWithEscapes.state == null) { "error state should be null: $errorWithEscapes" }
    check(errorWithEscapes.errorCode == "server_error") { "bad errorCode: $errorWithEscapes" }
    check(errorWithEscapes.errorMessage == "HTTP 500: \"ok\":true\n\\u0041A") {
        "bad errorMessage: ${errorWithEscapes.errorMessage}"
    }

    val literalNullMessage = SaveRelayGameFilesEngine.parseDownloadOutcome(
        """{"ok":false,"command":"game-files-download","error":{"code":"err","message":"null","class":"fatal"}}""",
    )
    check(literalNullMessage.errorMessage == "null") {
        "string \"null\" must not become Kotlin null: $literalNullMessage"
    }

    val nestedSameKey = SaveRelayGameFilesEngine.parseDownloadOutcome(
        """{"ok":true,"command":"game-files-download","data":{"meta":{"state":"inner","ok":false},"state":"complete"}}""",
    )
    check(nestedSameKey == GameFilesOutcome(true, "complete", null, null)) {
        "nested key should not shadow outer key: $nestedSameKey"
    }

    val running = SaveRelayGameFilesEngine.parseProgress(
        """{"ok":true,"command":"game-files-progress","data":{"app_id":"a","state":"running","files_done":3,"files_total":10,"bytes_done":4096,"bytes_total":12288,"current":"a/b.bin"}}""",
    )
    check(running == GameFilesProgress("running", 4096L, 12288L, 3, 10)) { "bad running: $running" }

    val nullData = SaveRelayGameFilesEngine.parseProgress(
        """{"ok":true,"command":"game-files-progress","data":null}""",
    )
    check(nullData == GameFilesProgress("", 0L, 0L, 0, 0)) { "bad null data: $nullData" }

    val badUnicode = SaveRelayGameFilesEngine.parseDownloadOutcome(
        """{"ok":false,"error":{"code":"x","message":"\uZZZZ"}}""",
    )
    check(badUnicode == GameFilesOutcome(false, null, null, null)) { "malformed unicode should not throw: $badUnicode" }

    val empty = SaveRelayGameFilesEngine.parseDownloadOutcome("")
    check(empty == GameFilesOutcome(false, null, null, null)) { "empty json: $empty" }
}

fun main() {
    testEngineKeepsItsFourArgumentConstructor()
    testStartAndFinish()
    testStop()
    testStuckRestartLeavesOneRun()
    testStaleGenerationCannotReportOrEnd()
    testRestartDuringSlowCancel()
    testStopThenStartDuringSlowCancel()
    testStopOverridesPendingRestart()
    testBlockedProgressPollFromOldRunIgnored()
    testStuckClockAdvancesOnlyOnNewBytes()
    testAwaitIdleWaitsAcrossRestart()
    testOneWorkerPerProcessAndNoLeakOnClockError()
    testSinkCallbackDoesNotDeadlock()
    testJsonParsing()
    println("ok")
}
