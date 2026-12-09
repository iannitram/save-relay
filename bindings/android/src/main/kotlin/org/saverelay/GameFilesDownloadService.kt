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
 * metered network and relaunches it after the unmetered wait. It ends exactly once.
 */
class GameFilesDownloadService : Service() {
    private val lock = Any()
    private val ended = java.util.concurrent.atomic.AtomicBoolean(false)

    private var run: GameFilesNetworkRun? = null
    private var callback: ConnectivityManager.NetworkCallback? = null
    private var wakeLock: PowerManager.WakeLock? = null
    private var startThread: Thread? = null
    private var lastStartId = 0

    @Volatile
    private var stopped = false

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        lastStartId = startId
        ended.set(false)
        stopped = false
        val host = GameFilesDownload.host()
        val worker = GameFilesDownload.worker()
        val network = GameFilesDownload.network()

        val current = synchronized(lock) {
            run ?: GameFilesNetworkRun(worker, network).also { created ->
                run = created
                acquireWakeLock()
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
        }

        startForeground(
            GameFilesDownload.NOTIFICATION_ID,
            GameFilesNotification.build(this, host, host.notificationText, 0L, 0L),
            ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC,
        )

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
                endService()
            }
        }

        Thread({ current.start(sink) }, "game-files-download-start").also {
            startThread = it
            it.start()
        }
        return START_NOT_STICKY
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
    private fun endService() {
        if (!ended.compareAndSet(false, true)) return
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
        synchronized(lock) {
            run?.shutdown()
            run = null
        }
        startThread?.interrupt()
        startThread = null
        stopForeground(STOP_FOREGROUND_REMOVE)
        stopSelf(lastStartId)
    }

    private fun acquireWakeLock() {
        val manager = getSystemService(PowerManager::class.java)
        val lock = manager.newWakeLock(
            PowerManager.PARTIAL_WAKE_LOCK,
            "save-relay:game-files-download",
        )
        lock.setReferenceCounted(false)
        lock.acquire()
        wakeLock = lock
    }

    companion object {
        fun start(context: Context) {
            context.startForegroundService(Intent(context, GameFilesDownloadService::class.java))
        }
    }
}
