package org.saverelay

import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit

private const val WAIT_SECONDS = 3L

private class FakeNetwork(@Volatile var value: NetworkSnapshot) : NetworkState {
    override fun snapshot(): NetworkSnapshot = value
}

private class LatchWait : NetworkWait {
    private val lock = Any()
    private var latch = CountDownLatch(1)

    /** Counted down when an [awaitChange] starts, so a test knows the wait is parked. */
    val entered = CountDownLatch(1)

    override fun awaitChange() {
        // Take the latch before saying so: a [release] in between would swap it, and be missed.
        val current = synchronized(lock) { latch }
        entered.countDown()
        check(current.await(WAIT_SECONDS, TimeUnit.SECONDS)) { "network wait was not released" }
    }

    fun release() {
        synchronized(lock) {
            latch.countDown()
            latch = CountDownLatch(1)
        }
    }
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

private class FakeEngine : GameFilesEngine {
    private val lock = Any()
    private val gates = ArrayList<DownloadGate>()

    @Volatile
    var calls = 0
        private set
    @Volatile
    var cancelCalls = 0
        private set

    val cancelled = CountDownLatch(1)

    fun add(outcome: GameFilesOutcome = GameFilesOutcome(true, "complete", null, null)): DownloadGate {
        synchronized(lock) {
            val gate = DownloadGate(outcome)
            gates.add(gate)
            return gate
        }
    }

    override fun download(): GameFilesOutcome {
        val gate: DownloadGate
        synchronized(lock) {
            gate = gates[calls]
            calls++
        }
        gate.started.countDown()
        gate.release.await()
        return gate.outcome
    }

    override fun progress(): GameFilesProgress = GameFilesProgress("running", 0L, 100L, 0, 1)

    override fun cancel() {
        synchronized(lock) { cancelCalls++ }
        cancelled.countDown()
    }
}

private class RecordingSink : GameFilesProgressSink {
    val finishes = ArrayList<Pair<String?, Boolean>>()
    val finished = CountDownLatch(1)

    override fun onProgress(done: Long, total: Long) {}

    override fun onFinish(fail: String?, interrupted: Boolean) {
        synchronized(finishes) { finishes.add(fail to interrupted) }
        finished.countDown()
    }
}

/**
 * Models the service's sink: it forwards to the host and ends the service on every finish. The
 * metered cancel must never reach it, or the service would end before the relaunch.
 */
private class ServiceSink(private val host: GameFilesProgressSink) : GameFilesProgressSink {
    val finishes = ArrayList<Pair<String?, Boolean>>()
    val ended = CountDownLatch(1)

    @Volatile
    var endCount = 0
        private set

    override fun onProgress(done: Long, total: Long) {
        host.onProgress(done, total)
    }

    override fun onFinish(fail: String?, interrupted: Boolean) {
        host.onFinish(fail, interrupted)
        synchronized(finishes) {
            finishes.add(fail to interrupted)
            endCount++
        }
        ended.countDown()
    }
}

private class TestHost(private val sinkValue: RecordingSink) : GameFilesWorkerHost {
    override val notificationTitle = "title"
    override val notificationText = "text"
    override val notificationIcon = "icon"
    override val tapScreen = "screen"
    override val pauseMessage = "paused"

    override fun sink(): GameFilesProgressSink = sinkValue
}

private fun snapshot(active: NetworkFacts, vararg all: NetworkFacts): NetworkSnapshot =
    NetworkSnapshot(active, listOf(active, *all))

private fun unmeteredWifi(): NetworkFacts =
    NetworkFacts(internet = true, validated = true, vpn = false, wifi = true, ethernet = false, unmetered = true)

private fun metered(): NetworkFacts =
    NetworkFacts(internet = true, validated = true, vpn = false, wifi = false, ethernet = false, unmetered = false)

private fun vpn(): NetworkFacts =
    NetworkFacts(internet = true, validated = false, vpn = true, wifi = false, ethernet = false, unmetered = false)

private fun started(gate: DownloadGate) {
    check(gate.started.await(WAIT_SECONDS, TimeUnit.SECONDS)) { "download did not start" }
}

private fun testUnmeteredRule() {
    val wait = LatchWait()
    check(GameFilesNetwork(FakeNetwork(snapshot(unmeteredWifi())), wait).isUnmetered()) {
        "an unmetered Wi-Fi network is usable"
    }
    check(!GameFilesNetwork(FakeNetwork(snapshot(metered())), wait).isUnmetered()) {
        "a metered network is not usable"
    }
    check(
        GameFilesNetwork(
            FakeNetwork(snapshot(vpn(), unmeteredWifi())),
            wait,
        ).isUnmetered(),
    ) {
        "a VPN over an unmetered Wi-Fi network is usable"
    }
    check(!GameFilesNetwork(FakeNetwork(snapshot(vpn())), wait).isUnmetered()) {
        "a VPN with no unmetered Wi-Fi or Ethernet below it is not usable"
    }
}

private fun testStartWaitsForUnmetered() {
    val state = FakeNetwork(snapshot(metered()))
    val wait = LatchWait()
    val network = GameFilesNetwork(state, wait)
    val engine = FakeEngine()
    val gate = engine.add()
    val sink = RecordingSink()
    val worker = GameFilesWorker(engine, Clock { 0L }, TestHost(sink), pollMillis = 5L)
    val run = GameFilesNetworkRun(worker, network)

    val starting = Thread({ run.start() }, "network-start")
    starting.start()
    check(wait.entered.await(WAIT_SECONDS, TimeUnit.SECONDS)) { "start did not wait" }
    check(engine.calls == 0) { "a metered network started a download" }

    state.value = snapshot(unmeteredWifi())
    wait.release()
    started(gate)
    check(engine.calls == 1) { "the wait started one download, got ${engine.calls}" }
    gate.letFinish()
    check(worker.awaitIdle(WAIT_SECONDS * 1000)) { "the started run did not finish" }
    starting.join(WAIT_SECONDS * 1000)
}

private fun testMeteredCancelKeepsServiceUntilRelaunchWithSameSink() {
    val state = FakeNetwork(snapshot(unmeteredWifi()))
    val wait = LatchWait()
    val network = GameFilesNetwork(state, wait)
    val engine = FakeEngine()
    val first = engine.add(GameFilesOutcome(true, "cancelled", null, null))
    val second = engine.add()
    val hostSink = RecordingSink()
    val serviceSink = ServiceSink(hostSink)
    val worker = GameFilesWorker(engine, Clock { 0L }, TestHost(hostSink), pollMillis = 5L)
    val run = GameFilesNetworkRun(worker, network)

    run.start(serviceSink)
    started(first)
    check(worker.isRunning) { "an unmetered network starts the run" }

    state.value = snapshot(metered())
    val change = Thread({ run.onNetworkChanged() }, "network-change")
    change.start()
    check(engine.cancelled.await(WAIT_SECONDS, TimeUnit.SECONDS)) { "a metered network did not cancel" }
    check(wait.entered.await(WAIT_SECONDS, TimeUnit.SECONDS)) { "the relaunch did not wait" }
    check(engine.cancelCalls == 1) { "the metered network cancels once, got ${engine.cancelCalls}" }
    check(!worker.isRunning) { "a cancelled run is not running" }

    first.letFinish()
    check(worker.awaitIdle(WAIT_SECONDS * 1000)) { "the cancelled run did not finish" }
    check(engine.calls == 1) { "a metered network relaunched: ${engine.calls} downloads" }
    check(serviceSink.endCount == 0) { "the metered cancel ended the service, ${serviceSink.endCount} times" }
    check(synchronized(serviceSink.finishes) { serviceSink.finishes.isEmpty() }) {
        "the metered cancel reported a finish to the service sink: ${serviceSink.finishes}"
    }
    check(hostSink.finished.count == 1L) { "the metered cancel reached the host sink" }

    state.value = snapshot(unmeteredWifi())
    wait.release()
    started(second)
    check(engine.calls == 2) { "the unmetered wait relaunches, got ${engine.calls} downloads" }

    second.letFinish()
    check(serviceSink.ended.await(WAIT_SECONDS, TimeUnit.SECONDS)) {
        "the relaunch did not report to the service's own sink"
    }
    check(worker.awaitIdle(WAIT_SECONDS * 1000)) { "the relaunched run did not become idle" }
    change.join(WAIT_SECONDS * 1000)
    check(!change.isAlive) { "the network change did not return after the wait" }

    check(serviceSink.endCount == 1) { "the service ended ${serviceSink.endCount} times" }
    val last = synchronized(serviceSink.finishes) { serviceSink.finishes.lastOrNull() }
    check(last != null && last.first == null && !last.second) {
        "the relaunched run finished normally at the service sink, got $last"
    }
    val lastHost = synchronized(hostSink.finishes) { hostSink.finishes.lastOrNull() }
    check(lastHost != null && lastHost.first == null && !lastHost.second) {
        "the relaunched run finished normally at the host sink, got $lastHost"
    }
    check(synchronized(hostSink.finishes) { hostSink.finishes.size } == 1) {
        "the host sink saw ${synchronized(hostSink.finishes) { hostSink.finishes.size }} finishes"
    }
}

private fun testInterruptDuringUnmeteredWaitEndsQuietly() {
    val state = FakeNetwork(snapshot(metered()))
    val wait = LatchWait()
    val network = GameFilesNetwork(state, wait)
    val engine = FakeEngine()
    engine.add()
    val hostSink = RecordingSink()
    val worker = GameFilesWorker(engine, Clock { 0L }, TestHost(hostSink), pollMillis = 5L)
    val run = GameFilesNetworkRun(worker, network)

    var threw = false
    var flagRestored = false
    val starting = Thread({
        try {
            run.start(hostSink)
        } catch (t: Throwable) {
            threw = true
        }
        flagRestored = Thread.currentThread().isInterrupted
    }, "network-interrupt")
    starting.start()
    check(wait.entered.await(WAIT_SECONDS, TimeUnit.SECONDS)) { "the wait was not entered" }
    starting.interrupt()
    starting.join(WAIT_SECONDS * 1000)
    check(!starting.isAlive) { "an interrupt during the wait did not end it" }
    check(!threw) { "an interrupt during the wait escaped" }
    check(flagRestored) { "the wait did not restore the interrupt flag" }
    check(engine.calls == 0) { "an interrupted wait started a download" }
    check(!worker.isRunning) { "an interrupted wait left a run behind" }
}

fun main() {
    testUnmeteredRule()
    testStartWaitsForUnmetered()
    testMeteredCancelKeepsServiceUntilRelaunchWithSameSink()
    testInterruptDuringUnmeteredWaitEndsQuietly()
    println("GameFilesNetworkTest: ok")
}
