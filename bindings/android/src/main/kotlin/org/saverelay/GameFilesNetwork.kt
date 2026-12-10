package org.saverelay

/**
 * The facts one network reports, with no Android class. The Android adapter fills one per
 * `Network` from `ConnectivityManager`; a JVM test fills them by hand.
 */
data class NetworkFacts(
    val internet: Boolean,
    val validated: Boolean,
    val vpn: Boolean,
    val wifi: Boolean,
    val ethernet: Boolean,
    val unmetered: Boolean,
)

/** The active network and every network the device knows, as [NetworkFacts]. */
data class NetworkSnapshot(
    val active: NetworkFacts?,
    val all: List<NetworkFacts>,
)

/** Where the network facts come from; the Android adapter is a thin wrapper over this. */
fun interface NetworkState {
    fun snapshot(): NetworkSnapshot
}

/** Blocks until the network may have changed. The Android adapter sleeps; a test waits on a latch. */
fun interface NetworkWait {
    fun awaitChange()
}

/**
 * The unmetered-network rule, ported from ACNH-Universal's `awaitUnmetered`: the download never
 * sends gigabytes over mobile data. A network is usable when the active one is unmetered with
 * internet, or, under a VPN, when a Wi-Fi or Ethernet network below it is unmetered and no
 * validated Wi-Fi or Ethernet network is a better default route.
 */
class GameFilesNetwork(
    private val state: NetworkState,
    private val waitForChange: NetworkWait,
) {
    /** Whether the device can download now without using mobile data. */
    fun isUnmetered(): Boolean {
        val snapshot = state.snapshot()
        val active = snapshot.active ?: return false
        if (active.internet && active.unmetered) return true
        // A VPN reports itself; what counts is the network under it: Wi-Fi or Ethernet that is
        // not metered.
        if (!active.vpn) return false
        for (other in snapshot.all) {
            if (other.vpn || !other.unmetered) continue
            if (!other.wifi && !other.ethernet) continue
            if (!anyCellular(snapshot.all)) return true
        }
        return false
    }

    /** Blocks until [isUnmetered] is true, asking [NetworkWait] after each false answer. */
    fun awaitUnmetered(): Boolean = awaitUnmetered { true }

    /**
     * Like [awaitUnmetered], but stops looping once [canContinue] answers false. True when the
     * network is unmetered; false when the caller says stop or the wait is interrupted (the
     * interrupt flag is restored, so the caller can end quietly instead of crashing).
     */
    fun awaitUnmetered(canContinue: () -> Boolean): Boolean {
        while (!isUnmetered()) {
            if (!canContinue()) return false
            try {
                waitForChange.awaitChange()
            } catch (e: InterruptedException) {
                Thread.currentThread().interrupt()
                return false
            }
        }
        return true
    }

    /** True when no validated Wi-Fi or Ethernet network is up, so the default could be mobile. */
    private fun anyCellular(all: List<NetworkFacts>): Boolean {
        for (other in all) {
            if ((other.wifi || other.ethernet) && other.validated) return false
        }
        return true
    }
}

/**
 * Runs one [GameFilesWorker] against the unmetered rule. The pre-14 foreground service calls
 * [start] off the main thread and [onNetworkChanged] from its `NetworkCallback`: a metered
 * network cancels the run quietly (the service stays alive) and the same call relaunches it,
 * for the same sink, after [GameFilesNetwork.awaitUnmetered] returns. On Android 14+ the job's
 * `NETWORK_TYPE_UNMETERED` constraint does this instead.
 *
 * Lock order: [lock] may be held while calling into [GameFilesWorker] ([start], [stop],
 * [isRunning]); the worker never calls a sink or back into this run while holding its own lock,
 * so it never takes [lock] under the worker's lock. No sink is called while [lock] is held.
 */
class GameFilesNetworkRun(
    private val worker: GameFilesWorker,
    private val network: GameFilesNetwork,
) {
    private val lock = Any()

    /** True while one [onNetworkChanged] waits to relaunch, so a second callback does not. */
    private var relaunching = false

    /** Cleared by [shutdown] so a wait that outlives the service cannot start a run. */
    private var enabled = true

    /** The service's sink; kept so a relaunch reports to the same one, never the host's default. */
    private var sink: GameFilesProgressSink? = null

    /** Waits for an unmetered network, then starts (or joins) the run. */
    fun start(sink: GameFilesProgressSink? = null) {
        if (!awaitUnmetered()) return
        synchronized(lock) {
            if (!enabled) return
            if (sink != null) this.sink = sink
            val target = this.sink
            if (target == null) worker.start() else worker.start(target)
        }
    }

    /**
     * Reacts to a network change: while metered, cancel the run and wait; once unmetered, start
     * it again. Blocking, so the service runs it on a thread of its own.
     */
    fun onNetworkChanged() {
        synchronized(lock) {
            if (!enabled || network.isUnmetered()) return
            if (relaunching || !worker.isRunning) return
            relaunching = true
            // Quiet: the cancelled run's interrupted finish must not end the service; this call
            // relaunches it after the wait instead.
            worker.stop(reportFinish = false)
        }
        if (!awaitUnmetered()) {
            synchronized(lock) { relaunching = false }
            return
        }
        synchronized(lock) {
            relaunching = false
            if (!enabled) return
            val target = sink
            if (target == null) worker.start() else worker.start(target)
        }
    }

    /** Ends this run's part in the network waits; a service calls it when it stops. */
    fun shutdown() {
        synchronized(lock) { enabled = false }
    }

    private fun awaitUnmetered(): Boolean =
        network.awaitUnmetered { synchronized(lock) { enabled } }
}

/**
 * A [GameFilesEngine] that waits for an unmetered network before every download call, so a
 * restart the worker makes on its own also waits. [cancel] answers a download parked in the
 * wait with the engine's cancelled outcome, so a stopped run always winds down.
 */
class GameFilesNetworkEngine(
    private val engine: GameFilesEngine,
    private val network: GameFilesNetwork,
) : GameFilesEngine {
    @Volatile
    private var cancelled = false

    override fun download(): GameFilesOutcome {
        synchronized(this) { cancelled = false }
        if (!network.awaitUnmetered { !cancelled }) {
            return GameFilesOutcome(true, "cancelled", null, null)
        }
        if (cancelled) return GameFilesOutcome(true, "cancelled", null, null)
        return engine.download()
    }

    override fun progress(): GameFilesProgress = engine.progress()

    override fun cancel() {
        synchronized(this) { cancelled = true }
        engine.cancel()
    }
}
