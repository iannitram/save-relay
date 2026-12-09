package org.saverelay

import java.util.concurrent.CopyOnWriteArrayList
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit

private const val WAIT_SECONDS = 3L

private class FakeClock(var now: Long = 0L) : Clock {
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

    var calls = 0
        private set
    var busy = 0
        private set
    var maxActive = 0
        private set
    var cancelCalls = 0
        private set
    var progressCalls = 0
        private set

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

fun main() {
    testStartAndFinish()
    testStop()
    testStuckRestartLeavesOneRun()
    testStaleGenerationCannotReportOrEnd()
    testRestartDuringSlowCancel()
    println("ok")
}
