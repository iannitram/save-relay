package org.saverelay

import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.net.ConnectivityManager
import android.net.Network
import android.net.NetworkCapabilities
import android.net.NetworkRequest
import android.os.IBinder
import android.os.PowerManager

/**
 * Android 13 and earlier's foreground service around one [GameFilesWorker]: a `dataSync`
 * service with a partial wake lock and the host's progress notification. A
 * `ConnectivityManager.NetworkCallback` feeds [GameFilesNetworkRun], which cancels the run on a
 * metered network and relaunches it after the unmetered wait. The cancel does not end the
 * service: only a real finish, [onTimeout] or [onDestroy] does, exactly once.
 */
class GameFilesDownloadService : Service() {
    private val lock = Any()

    private var run: GameFilesNetworkRun? = null
    private var generation = 0
    private var ended = false

    @Volatile
    private var callback: ConnectivityManager.NetworkCallback? = null

    @Volatile
    private var wakeLock: PowerManager.WakeLock? = null

    @Volatile
    private var startThread: Thread? = null

    @Volatile
    private var lastStartId = 0

    @Volatile
    private var stopped = false

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        val host = GameFilesDownload.host()
        val worker = GameFilesDownload.worker()
        val network = GameFilesDownload.network()

        // startForegroundService obliges us to call startForeground before anything that can throw
        // or end the service, or Android raises ForegroundServiceDidNotStartInTimeException.
        startForeground(
            GameFilesDownload.NOTIFICATION_ID,
            GameFilesNotification.build(this, host, host.notificationText, 0L, 0L),
            ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC,
        )

        val startGeneration: Int
        val current: GameFilesNetworkRun
        synchronized(lock) {
            lastStartId = startId
            ended = false
            stopped = false
            startGeneration = ++generation
            val existing = run
            if (existing != null) {
                current = existing
            } else {
                val created = GameFilesNetworkRun(worker, network)
                run = created
                acquireWakeLockLocked()
                try {
                    registerNetworkCallbackLocked(created)
                } catch (t: Throwable) {
                    // The service cannot watch the network: do not leak the wake lock.
                    releaseWakeLockLocked()
                    callback = null
                    run = null
                    endService(startGeneration)
                    return START_NOT_STICKY
                }
                current = created
            }
        }

        val sink = object : GameFilesProgressSink {
            override fun onProgress(done: Long, total: Long) {
                host.sink().onProgress(done, total)
                if (!stopped) {
                    GameFilesNotification.update(
                        this@GameFilesDownloadService,
                        host,
                        host.notificationText,
                        done,
                        total,
                    )
                }
            }

            override fun onFinish(fail: String?, interrupted: Boolean) {
                host.sink().onFinish(fail, interrupted)
                endService(startGeneration)
            }
        }

        synchronized(lock) {
            if (!ended) {
                val thread = Thread({ current.start(sink) }, "game-files-download-start")
                startThread = thread
                thread.start()
            }
        }
        return START_NOT_STICKY
    }

    /**
     * Android 15's daily `dataSync` limit. Stop the worker and end the service once, then show
     * the host's pause message (after the foreground notification is removed).
     */
    override fun onTimeout(startId: Int, fgsType: Int) {
        GameFilesDownload.worker().stop()
        endService()
        GameFilesNotification.paused(this, GameFilesDownload.host())
    }

    override fun onDestroy() {
        GameFilesDownload.worker().stop()
        endService()
        super.onDestroy()
    }

    /** Runs the blocking network reaction off the connectivity callback thread. */
    private fun changed(run: GameFilesNetworkRun) {
        Thread({ run.onNetworkChanged() }, "game-files-network").start()
    }

    /** Releases the wake lock, the callback and the foreground state once, whatever ends the run. */
    private fun endService(expectedGeneration: Int = synchronized(lock) { generation }) {
        synchronized(lock) {
            if (generation != expectedGeneration || ended) return
            ended = true
            stopped = true
            callback?.let {
                try {
                    getSystemService(ConnectivityManager::class.java).unregisterNetworkCallback(it)
                } catch (ignored: IllegalArgumentException) {
                    // Already unregistered.
                }
            }
            callback = null
            wakeLock?.let { if (it.isHeld) it.release() }
            wakeLock = null
            run?.shutdown()
            run = null
            startThread?.interrupt()
            startThread = null
            stopForeground(STOP_FOREGROUND_REMOVE)
            stopSelf(lastStartId)
        }
    }

    private fun acquireWakeLockLocked() {
        val manager = getSystemService(PowerManager::class.java)
        val lock = manager.newWakeLock(
            PowerManager.PARTIAL_WAKE_LOCK,
            "save-relay:game-files-download",
        )
        lock.setReferenceCounted(false)
        lock.acquire()
        wakeLock = lock
    }

    private fun releaseWakeLockLocked() {
        wakeLock?.let { if (it.isHeld) it.release() }
        wakeLock = null
    }

    private fun registerNetworkCallbackLocked(created: GameFilesNetworkRun) {
        val manager = getSystemService(ConnectivityManager::class.java)
        val registered = object : ConnectivityManager.NetworkCallback() {
            override fun onAvailable(network: Network) = changed(created)

            override fun onLost(network: Network) = changed(created)

            override fun onCapabilitiesChanged(
                network: Network,
                capabilities: NetworkCapabilities,
            ) = changed(created)
        }
        callback = registered
        val request = NetworkRequest.Builder()
            .addCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET)
            .build()
        manager.registerNetworkCallback(request, registered)
    }

    companion object {
        fun start(context: Context) {
            context.startForegroundService(Intent(context, GameFilesDownloadService::class.java))
        }
    }
}
