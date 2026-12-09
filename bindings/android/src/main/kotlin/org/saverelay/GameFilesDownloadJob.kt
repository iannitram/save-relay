package org.saverelay

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.job.JobInfo
import android.app.job.JobParameters
import android.app.job.JobScheduler
import android.app.job.JobService
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.net.ConnectivityManager
import android.net.NetworkCapabilities
import android.os.Build
import android.os.SystemClock

/**
 * Host setup shared by the two Android shells. The host calls [install] once, with the same
 * [SaveRelayGameFilesEngine] and [GameFilesWorkerHost] it would give the worker, then
 * [start] (or the job and service directly). The worker, the engine and the host strings are
 * kept here so a rescheduled job or a restarted service finds the same run.
 */
object GameFilesDownload {
    const val NOTIFICATION_ID = 0x5A13

    private const val NETWORK_POLL_MILLIS = 5_000L
    private val lock = Any()

    @Volatile
    private var engine: GameFilesEngine? = null

    @Volatile
    private var host: GameFilesWorkerHost? = null

    @Volatile
    private var network: GameFilesNetwork? = null

    @Volatile
    private var worker: GameFilesWorker? = null

    /**
     * Supplies everything the shells need. The engine is wrapped so every download call waits
     * for an unmetered network; [network] is the same rule the service's callback uses.
     */
    fun install(context: Context, engine: GameFilesEngine, host: GameFilesWorkerHost) {
        synchronized(lock) {
            val manager = context.getSystemService(ConnectivityManager::class.java)
            this.engine = engine
            this.host = host
            network = GameFilesNetwork(
                AndroidNetworkState(manager),
                NetworkWait { Thread.sleep(NETWORK_POLL_MILLIS) },
            )
            worker = null
        }
    }

    internal fun host(): GameFilesWorkerHost =
        host ?: error("call GameFilesDownload.install(context, engine, host) first")

    internal fun network(): GameFilesNetwork =
        network ?: error("call GameFilesDownload.install(context, engine, host) first")

    internal fun worker(): GameFilesWorker {
        synchronized(lock) {
            worker?.let { return it }
            val engine = engine ?: error("call GameFilesDownload.install(context, engine, host) first")
            val host = host ?: error("call GameFilesDownload.install(context, engine, host) first")
            val network = network ?: error("call GameFilesDownload.install(context, engine, host) first")
            val created = GameFilesWorker(
                GameFilesNetworkEngine(engine, network),
                Clock { SystemClock.elapsedRealtime() },
                host,
            )
            worker = created
            return created
        }
    }

    /** Starts the user-initiated job on Android 14+, else the foreground service. */
    fun start(context: Context) {
        if (GameFilesDownloadJob.schedule(context)) return
        GameFilesDownloadService.start(context)
    }
}

/**
 * The Android adapter over [NetworkState]: it reports what `ConnectivityManager` says and
 * makes no decision of its own.
 */
private class AndroidNetworkState(
    private val manager: ConnectivityManager?,
) : NetworkState {
    @Suppress("DEPRECATION")
    override fun snapshot(): NetworkSnapshot {
        val manager = manager ?: return NetworkSnapshot(null, emptyList())
        val active = manager.activeNetwork?.let { facts(manager.getNetworkCapabilities(it)) }
        val all = manager.allNetworks.mapNotNull { facts(manager.getNetworkCapabilities(it)) }
        return NetworkSnapshot(active, all)
    }

    private fun facts(capabilities: NetworkCapabilities?): NetworkFacts? {
        if (capabilities == null) return null
        val temporarilyNotMetered =
            Build.VERSION.SDK_INT >= Build.VERSION_CODES.R &&
                capabilities.hasCapability(NetworkCapabilities.NET_CAPABILITY_TEMPORARILY_NOT_METERED)
        return NetworkFacts(
            internet = capabilities.hasCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET),
            validated = capabilities.hasCapability(NetworkCapabilities.NET_CAPABILITY_VALIDATED),
            vpn = capabilities.hasTransport(NetworkCapabilities.TRANSPORT_VPN),
            wifi = capabilities.hasTransport(NetworkCapabilities.TRANSPORT_WIFI),
            ethernet = capabilities.hasTransport(NetworkCapabilities.TRANSPORT_ETHERNET),
            unmetered = capabilities.hasCapability(NetworkCapabilities.NET_CAPABILITY_NOT_METERED) ||
                temporarilyNotMetered,
        )
    }
}

/**
 * Builds the progress notification from the host's own strings: save-relay chooses no wording,
 * icon or screen. The host's `sink()` still receives progress and finish for the app's screen.
 */
internal object GameFilesNotification {
    private const val CHANNEL_ID = "save-relay-game-files"

    fun build(
        context: Context,
        host: GameFilesWorkerHost,
        text: String,
        done: Long,
        total: Long,
    ): Notification {
        ensureChannel(context, host)
        val builder = Notification.Builder(context, CHANNEL_ID)
            .setSmallIcon(icon(context, host.notificationIcon))
            .setContentTitle(host.notificationTitle)
            .setContentText(text)
            .setOnlyAlertOnce(true)
            .setOngoing(true)
        if (total > 0L) {
            val fraction = ((done.toDouble() / total.toDouble()) * 1000.0).toInt().coerceIn(0, 1000)
            builder.setProgress(1000, fraction, false)
        }
        tap(context, host.tapScreen)?.let { builder.setContentIntent(it) }
        return builder.build()
    }

    fun update(context: Context, host: GameFilesWorkerHost, text: String, done: Long, total: Long) {
        manager(context).notify(
            GameFilesDownload.NOTIFICATION_ID,
            build(context, host, text, done, total),
        )
    }

    /** Shows the host's pause message, as ACNH's service and job do when the system stops them. */
    fun paused(context: Context, host: GameFilesWorkerHost, id: Int = GameFilesDownload.NOTIFICATION_ID) {
        ensureChannel(context, host)
        val builder = Notification.Builder(context, CHANNEL_ID)
            .setSmallIcon(icon(context, host.notificationIcon))
            .setContentTitle(host.notificationTitle)
            .setContentText(host.pauseMessage)
            .setStyle(Notification.BigTextStyle().bigText(host.pauseMessage))
            .setAutoCancel(true)
        tap(context, host.tapScreen)?.let { builder.setContentIntent(it) }
        manager(context).notify(id, builder.build())
    }

    fun cancel(context: Context, id: Int = GameFilesDownload.NOTIFICATION_ID) {
        manager(context).cancel(id)
    }

    private fun ensureChannel(context: Context, host: GameFilesWorkerHost) {
        manager(context).createNotificationChannel(
            NotificationChannel(
                CHANNEL_ID,
                host.notificationTitle,
                NotificationManager.IMPORTANCE_LOW,
            ),
        )
    }

    private fun manager(context: Context): NotificationManager =
        context.getSystemService(NotificationManager::class.java)

    private fun icon(context: Context, name: String): Int {
        if (name.isNotEmpty()) {
            val id = context.resources.getIdentifier(name, "drawable", context.packageName)
            if (id != 0) return id
        }
        return android.R.drawable.stat_sys_download
    }

    private fun tap(context: Context, screen: String): PendingIntent? {
        if (screen.isEmpty()) return null
        val intent = Intent(Intent.ACTION_MAIN)
            .setClassName(context, screen)
            .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_RESET_TASK_IF_NEEDED)
        return PendingIntent.getActivity(
            context,
            0,
            intent,
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
        )
    }
}

/**
 * Android 14+'s user-initiated data transfer job around one [GameFilesWorker]: unmetered network,
 * persisted (it survives a restart) and rescheduled when the system stops it. A timeout arrives
 * as [onStopJob] with [JobParameters.STOP_REASON_TIMEOUT]; the host's `pauseMessage` says so and
 * the job is not rescheduled.
 */
class GameFilesDownloadJob : JobService() {
    @Volatile
    private var stopped = false

    private val finished = java.util.concurrent.atomic.AtomicBoolean(false)

    override fun onStartJob(params: JobParameters): Boolean {
        stopped = false
        finished.set(false)
        val host = GameFilesDownload.host()
        val worker = GameFilesDownload.worker()
        GameFilesNotification.cancel(this, PAUSED_NOTIFICATION_ID)
        attach(params, host, host.notificationText, 0L, 0L)
        worker.start(object : GameFilesProgressSink {
            override fun onProgress(done: Long, total: Long) {
                host.sink().onProgress(done, total)
                if (!stopped) {
                    attach(params, host, host.notificationText, done, total)
                }
            }

            override fun onFinish(fail: String?, interrupted: Boolean) {
                host.sink().onFinish(fail, interrupted)
                if (stopped) return
                GameFilesNotification.cancel(this@GameFilesDownloadJob, PAUSED_NOTIFICATION_ID)
                if (finished.compareAndSet(false, true)) jobFinished(params, interrupted)
            }
        })
        return true
    }

    /**
     * Attaches the progress notification to the job, as Android 14+'s user-initiated jobs require;
     * the policy removes it when the job ends.
     */
    private fun attach(
        params: JobParameters,
        host: GameFilesWorkerHost,
        text: String,
        done: Long,
        total: Long,
    ) {
        setNotification(
            params,
            GameFilesDownload.NOTIFICATION_ID,
            GameFilesNotification.build(this, host, text, done, total),
            JOB_END_NOTIFICATION_POLICY_REMOVE,
        )
    }

    override fun onNetworkChanged(params: JobParameters) {
        // JobScheduler calls this while the active network still meets the job's constraints (a
        // Wi-Fi to Wi-Fi move, an Ethernet switch, a VPN change), so stopping the worker here
        // would kill a download for nothing and leave the job stuck. The unmetered constraint
        // stops the job through onStopJob when the network really leaves it, as ACNH's
        // GameDownloadJob leaves this empty.
    }

    override fun onStopJob(params: JobParameters): Boolean {
        stopped = true
        GameFilesDownload.worker().stop()
        val timedOut = Build.VERSION.SDK_INT >= Build.VERSION_CODES.S &&
            params.stopReason == JobParameters.STOP_REASON_TIMEOUT
        if (timedOut) {
            // A separate id, or the job's own end policy would remove the pause message too.
            GameFilesNotification.paused(this, GameFilesDownload.host(), PAUSED_NOTIFICATION_ID)
            // The host's pause message is on screen; only the user starts it again.
            return false
        }
        return true
    }

    companion object {
        private const val JOB_ID = 0x5A14
        private const val PAUSED_NOTIFICATION_ID = GameFilesDownload.NOTIFICATION_ID + 1

        /** Schedules the persisted unmetered job; false on Android 13 or when the system refuses. */
        fun schedule(context: Context): Boolean {
            if (Build.VERSION.SDK_INT < Build.VERSION_CODES.UPSIDE_DOWN_CAKE) return false
            val scheduler = context.getSystemService(JobScheduler::class.java) ?: return false
            val job = JobInfo.Builder(JOB_ID, ComponentName(context, GameFilesDownloadJob::class.java))
                .setUserInitiated(true)
                .setRequiredNetworkType(JobInfo.NETWORK_TYPE_UNMETERED)
                .setPersisted(true)
                .build()
            return scheduler.schedule(job) == JobScheduler.RESULT_SUCCESS
        }
    }
}
