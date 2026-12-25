// SPDX-License-Identifier: MIT
package org.saverelay

import java.io.File
import java.util.concurrent.CountDownLatch
import java.util.concurrent.Semaphore
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger
import kotlin.system.exitProcess

/*
 * JVM test of close() on an interrupted thread (#904): the real SaveRelay over
 * src/test/cpp/close_test_jni.c, whose download stays inside the native call until the test
 * lets it go. No sleeps: every step waits for the call it names.
 *
 *   java -cp <jar> org.saverelay.SaveRelayCloseTestKt <library built from close_test_jni.c>
 */

/** What the stand-in library calls: counts shutdown and cancel, and holds the download. */
internal object CloseProbe {
    val downloadStarted = Semaphore(0)
    val cancels = Semaphore(0)
    val shutdowns = AtomicInteger()

    @Volatile var finishDownload = CountDownLatch(0)
    @Volatile var downloading = false
    @Volatile var shutDownUnderDownload = false

    fun reset() {
        downloadStarted.drainPermits()
        cancels.drainPermits()
        shutdowns.set(0)
        finishDownload = CountDownLatch(1)
        downloading = false
        shutDownUnderDownload = false
    }

    @JvmStatic
    fun onDownload() {
        downloading = true
        downloadStarted.release()
        finishDownload.await(30, TimeUnit.SECONDS)
        downloading = false
    }

    @JvmStatic
    fun onCancel() {
        cancels.release()
    }

    @JvmStatic
    fun onShutdown() {
        if (downloading) shutDownUnderDownload = true
        shutdowns.incrementAndGet()
    }
}

private object NoHost : SaveRelayHost {
    override fun credentialGet(account: String): ByteArray? = null

    override fun credentialSet(account: String, secret: String): Boolean = false

    override fun credentialDelete(account: String): Boolean = false

    override fun http(
        method: String,
        url: String,
        headers: String?,
        body: ByteArray,
        maxResponseBytes: Long,
    ): ByteArray? = null
}

/** A thread that runs close() and records how it came back. */
private class Closer(relay: SaveRelay, interruptedOnEntry: Boolean) {
    @Volatile var thrown: Throwable? = null
    @Volatile var flagOnReturn = false
    val thread = Thread {
        if (interruptedOnEntry) Thread.currentThread().interrupt()
        try {
            relay.close()
            flagOnReturn = Thread.currentThread().isInterrupted
        } catch (t: Throwable) {
            thrown = t
        }
    }.apply {
        isDaemon = true
        start()
    }

    fun join() {
        thread.join(10_000)
        check(!thread.isAlive) { "close() did not return" }
    }
}

private fun open(): SaveRelay {
    val relay = SaveRelay("home", "data", "config", null, NoHost)
    check(relay.isReady) { relay.initialized }
    return relay
}

private fun interruptWithDownload(interruptedOnEntry: Boolean) {
    CloseProbe.reset()
    val relay = open()
    val download = Thread { relay.gameFilesDownload("app", "dest", "state") }.apply {
        isDaemon = true
        start()
    }
    try {
        check(CloseProbe.downloadStarted.tryAcquire(10, TimeUnit.SECONDS)) { "no download" }
        val closer = Closer(relay, interruptedOnEntry)
        if (!interruptedOnEntry) {
            // The first cancel shows that close() is in its wait loop.
            check(CloseProbe.cancels.tryAcquire(10, TimeUnit.SECONDS)) { "no cancel" }
            closer.thread.interrupt()
            CloseProbe.cancels.drainPermits()
        }
        // Two more: the second can only follow a wait that came after the interrupt.
        val cancelledAgain = CloseProbe.cancels.tryAcquire(2, 10, TimeUnit.SECONDS)
        check(closer.thrown == null) { "close() threw ${closer.thrown}" }
        check(cancelledAgain) { "the cancel was not repeated after the interrupt" }
        check(closer.thread.isAlive) { "close() returned before the download" }
        check(CloseProbe.shutdowns.get() == 0) { "the host was released under the download" }

        CloseProbe.finishDownload.countDown()
        closer.join()
        check(closer.thrown == null) { "close() threw ${closer.thrown}" }
        check(!CloseProbe.shutDownUnderDownload) { "the host was released under the download" }
        check(CloseProbe.shutdowns.get() == 1) { "releases: ${CloseProbe.shutdowns.get()}" }
        check(closer.flagOnReturn) { "the interrupt flag was not set on return" }
        relay.close()
        check(CloseProbe.shutdowns.get() == 1) { "a second close() released again" }
    } finally {
        CloseProbe.finishDownload.countDown()
        download.join(10_000)
    }
}

private fun interruptedWithoutDownload() {
    CloseProbe.reset()
    val closer = Closer(open(), interruptedOnEntry = true)
    closer.join()
    check(closer.thrown == null) { "close() threw ${closer.thrown}" }
    check(CloseProbe.shutdowns.get() == 1) { "releases: ${CloseProbe.shutdowns.get()}" }
    check(closer.flagOnReturn) { "the interrupt flag was not set on return" }
}

/** Runs every case, so one failure does not hide the others, and exits 1 if any failed. */
fun main(args: Array<String>) {
    SaveRelayLibrary.loader = { System.load(File(args[0]).absolutePath) }
    val cases =
        listOf<Pair<String, () -> Unit>>(
            "interrupted inside close()" to { interruptWithDownload(false) },
            "interrupted on entry" to { interruptWithDownload(true) },
            "interrupted on entry, no download" to { interruptedWithoutDownload() },
        )
    var failed = false
    for ((name, run) in cases) {
        try {
            run()
            println("ok: $name")
        } catch (e: IllegalStateException) {
            failed = true
            println("FAILED: $name: ${e.message}")
        }
    }
    if (failed) exitProcess(1)
}
