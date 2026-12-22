// SPDX-License-Identifier: MIT
// Adapted from iannitram/ACNH-Universal at d088071a (MIT): android/java/io/github/acnhrecomp/Relay.java
// (blocking ask queue and activity re-attach) and crates/runtime/tests/android_relay.rs. See NOTICE.
package org.saverelay

import java.util.concurrent.CopyOnWriteArrayList
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicReference

private const val SESSION_WAIT_SECONDS = 3L
private const val TEST_MANIFEST = """{"format":1,"id":"demo","name":"Demo","saves":{},"saves_from":"launcher"}"""
private const val TEST_SAVES = "/data/user/0/org.example/files/saves/demo"

private class FakeSessionBackend(
    var onBeforeGame: (JniSessionAskBridge) -> String = {
        """{"ok":true,"command":"session-before-game","data":{"game":"demo","start":"synced","synced":true}}"""
    },
) : SessionBackend {
    val calls = CopyOnWriteArrayList<String>()
    val afterTimeouts = CopyOnWriteArrayList<Int>()
    var pauseGate: CountDownLatch? = null
    var pauseEntered: CountDownLatch? = null

    override fun beforeGame(
        manifestJson: String?,
        savesDir: String?,
        askBridge: JniSessionAskBridge,
    ): String {
        check(manifestJson == TEST_MANIFEST && savesDir == TEST_SAVES)
        calls.add("beforeGame")
        return onBeforeGame(askBridge)
    }

    override fun afterGame(
        manifestJson: String?,
        savesDir: String?,
        timeoutMs: Int,
    ): String {
        check(manifestJson == TEST_MANIFEST && savesDir == TEST_SAVES)
        calls.add("afterGame:$timeoutMs")
        afterTimeouts.add(timeoutMs)
        return """{"ok":true,"command":"session-after-game","data":{"game":"demo","state":"done"}}"""
    }

    override fun background(manifestJson: String?, savesDir: String?): String {
        check(manifestJson == TEST_MANIFEST && savesDir == TEST_SAVES)
        pauseEntered?.countDown()
        pauseGate?.let { check(it.await(SESSION_WAIT_SECONDS, TimeUnit.SECONDS)) }
        calls.add("background")
        return """{"ok":true,"command":"session-background","data":{"game":"demo","outcome":"synced","code":1}}"""
    }

    override fun resume(manifestJson: String?, savesDir: String?): String {
        check(manifestJson == TEST_MANIFEST && savesDir == TEST_SAVES)
        calls.add("resume")
        return """{"ok":true,"command":"session-resume","data":{"game":"demo","booted":true,"attempted":true,"mark_waiting":false}}"""
    }

    override fun syncNow(manifestJson: String?, savesDir: String?): String {
        check(manifestJson == TEST_MANIFEST && savesDir == TEST_SAVES)
        calls.add("syncNow")
        return """{"ok":true,"command":"session-sync-now","data":{"game":"demo","started":true}}"""
    }

    override fun status(manifestJson: String?, savesDir: String?): String {
        check(manifestJson == TEST_MANIFEST && savesDir == TEST_SAVES)
        calls.add("status")
        return """{"ok":true,"command":"session-status","data":{"game":"demo","ready":"ready","ready_code":0}}"""
    }
}

private fun testWorkerBlockingQueueAndUtf8EmojiPrompt() {
    val promptArrived = CountDownLatch(1)
    val completed = CountDownLatch(1)
    val seenPrompt = AtomicReference<String>()
    val seenReply = AtomicReference<String?>()
    val rawInputRef = AtomicReference<ByteArray>()
    val resultEnvelope = AtomicReference<String>()

    val backend =
        FakeSessionBackend { bridge ->
            val rawReq =
                """{"kind":"held","device":"Pixel 🎮","since":"2026-12-12T10:00:00Z"}"""
                    .encodeToByteArray()
            rawInputRef.set(rawReq)
            val replyBytes = bridge.ask(rawReq)
            seenReply.set(replyBytes?.decodeToString())
            """{"ok":true,"command":"session-before-game","data":{"game":"demo","start":"synced","synced":true}}"""
        }

    val session =
        SaveRelaySession(TEST_MANIFEST, TEST_SAVES, backend) { req ->
            seenPrompt.set(req)
            promptArrived.countDown()
        }

    val callerThread = Thread.currentThread()
    check(
        session.beforeGame { env ->
            check(Thread.currentThread() !== callerThread) { "beforeGame ran on caller thread" }
            resultEnvelope.set(env)
            completed.countDown()
        },
    ) { "first beforeGame must start" }

    check(promptArrived.await(SESSION_WAIT_SECONDS, TimeUnit.SECONDS)) { "prompt never arrived" }
    check(!session.beforeGame { }) { "concurrent beforeGame must be rejected while running" }
    check(seenPrompt.get().contains("Pixel 🎮")) { "4-byte UTF-8 emoji corrupted: ${seenPrompt.get()}" }
    check(session.pendingPrompt() == seenPrompt.get()) { "pendingPrompt mismatch" }

    // Input request byte array was zeroed after decoding (#779 / K8).
    check(rawInputRef.get().all { it == 0.toByte() }) { "JniSessionAskBridge must wipe request bytes" }

    // Detaching and re-attaching a listener (Activity rotation) immediately re-delivers the waiting prompt.
    session.clearPromptListener()
    val rotatedPrompt = AtomicReference<String>()
    session.setPromptListener { rotatedPrompt.set(it) }
    check(rotatedPrompt.get() == seenPrompt.get()) { "re-attached listener did not receive waiting prompt" }

    check(session.answer("play_anyway")) { "answer must succeed while prompt is waiting" }
    check(completed.await(SESSION_WAIT_SECONDS, TimeUnit.SECONDS)) { "beforeGame did not complete" }
    check(seenReply.get() == """{"answer":"play_anyway"}""") { "unexpected reply JSON: ${seenReply.get()}" }
    check(session.pendingPrompt() == null) { "pendingPrompt should clear after answer" }
    check(resultEnvelope.get().contains(""""start":"synced"""")) { "bad result: ${resultEnvelope.get()}" }
    session.close()
}

private fun testCancelPromptAndDestroyUnblockWorkerAndDefaultTimeout() {
    val firstPrompt = CountDownLatch(1)
    val secondPrompt = CountDownLatch(1)
    val workerUnblocked = CountDownLatch(1)
    val replies = CopyOnWriteArrayList<String>()
    val completed = AtomicReference<String?>()

    val backend =
        FakeSessionBackend { bridge ->
            val r1 = bridge.ask("""{"kind":"blocked","why":"offline","message":null,"can_turn_off":false}""".encodeToByteArray())
            replies.add(r1?.decodeToString() ?: "NULL")
            val r2 = bridge.ask("""{"kind":"conflict","server":"deck, saved 2026-12-12 01:00 UTC, play time unknown","local":"phone, saved 2026-12-12 02:00 UTC, play time unknown"}""".encodeToByteArray())
            replies.add(r2?.decodeToString() ?: "NULL")
            workerUnblocked.countDown()
            // What the library answers to "quit".
            """{"ok":false,"command":"session-before-game","error":{"code":"cancelled","message":"the launch was cancelled: nothing was synced"}}"""
        }

    var count = 0
    val session =
        SaveRelaySession(TEST_MANIFEST, TEST_SAVES, backend) {
            count++
            if (count == 1) firstPrompt.countDown() else secondPrompt.countDown()
        }

    check(session.beforeGame { env -> completed.set(env) })
    check(firstPrompt.await(SESSION_WAIT_SECONDS, TimeUnit.SECONDS))
    check(session.cancelPrompt()) { "cancelPrompt must wake first prompt" }

    check(secondPrompt.await(SESSION_WAIT_SECONDS, TimeUnit.SECONDS))
    check(SaveRelaySession.FINAL_PUSH_TIMEOUT_MS == 3000) { "default destroy timeout must be 3000 ms" }
    val destroyEnv = session.onDestroy()
    check(destroyEnv.contains(""""state":"done""""))
    check(workerUnblocked.await(SESSION_WAIT_SECONDS, TimeUnit.SECONDS)) { "onDestroy did not unblock waiting prompt" }
    val quit = """{"answer":"quit"}"""
    check(replies == listOf("NULL", quit)) { "expected [NULL, $quit], got $replies" }
    check(backend.afterTimeouts == listOf(3000)) { "onDestroy must default to 3000 ms: ${backend.afterTimeouts}" }
    check(completed.get() == null) { "destroyed session must not fire onComplete game launch" }
}

private fun testDestroyDuringASyncRunsTheFinalPushAfterIt() {
    val entered = CountDownLatch(1)
    val gate = CountDownLatch(1)
    val backend = FakeSessionBackend()
    val synced = backend.onBeforeGame
    backend.onBeforeGame = { bridge ->
        entered.countDown()
        check(gate.await(SESSION_WAIT_SECONDS, TimeUnit.SECONDS))
        synced(bridge)
    }
    val session = SaveRelaySession(TEST_MANIFEST, TEST_SAVES, backend)
    val result = AtomicReference<String>()
    val worker = Thread { result.set(session.beforeGame()) }
    worker.start()
    check(entered.await(SESSION_WAIT_SECONDS, TimeUnit.SECONDS)) { "beforeGame did not start" }
    session.onDestroy()
    gate.countDown()
    worker.join(TimeUnit.SECONDS.toMillis(SESSION_WAIT_SECONDS))
    check(!worker.isAlive) { "beforeGame did not end" }
    check(backend.calls == listOf("beforeGame", "afterGame:3000", "afterGame:0")) {
        "the late sync must be followed by a final push: ${backend.calls}"
    }
    check(result.get().contains(""""code":"cancelled"""")) { "bad result: ${result.get()}" }

    // A destroyed session never reaches the library again.
    check(session.beforeGame().contains(""""code":"cancelled""""))
    check(!session.beforeGame { })
    check(backend.calls.size == 3) { "destroyed session synced: ${backend.calls}" }
}

/** Start [SaveRelaySession.beforeGame] and wait until it queues behind another launch of the game. */
private fun launchBehindAnother(session: SaveRelaySession, result: AtomicReference<String>): Thread {
    val worker = Thread { result.set(session.beforeGame()) }
    worker.start()
    val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(SESSION_WAIT_SECONDS)
    while (worker.state != Thread.State.BLOCKED) {
        check(System.nanoTime() < deadline) { "the launch did not wait: ${worker.state}" }
        Thread.sleep(1)
    }
    return worker
}

private fun testANewerLaunchStartsOnlyAfterTheDestroyedOnesFinalPush() {
    val entered = CountDownLatch(1)
    val gate = CountDownLatch(1)
    val backend = FakeSessionBackend()
    val synced = backend.onBeforeGame
    backend.onBeforeGame = { bridge ->
        entered.countDown()
        check(gate.await(SESSION_WAIT_SECONDS, TimeUnit.SECONDS))
        synced(bridge)
    }
    val first = SaveRelaySession(TEST_MANIFEST, TEST_SAVES, backend)
    val closed = SaveRelaySession(TEST_MANIFEST, TEST_SAVES, backend)
    val newer = SaveRelaySession(TEST_MANIFEST, TEST_SAVES, backend)
    val firstResult = AtomicReference<String>()
    val closedResult = AtomicReference<String>()
    val newerResult = AtomicReference<String>()

    val firstWorker = Thread { firstResult.set(first.beforeGame()) }
    firstWorker.start()
    check(entered.await(SESSION_WAIT_SECONDS, TimeUnit.SECONDS)) { "beforeGame did not start" }
    val waiting = listOf(launchBehindAnother(closed, closedResult), launchBehindAnother(newer, newerResult))
    first.onDestroy()
    closed.onDestroy()
    gate.countDown()
    for (worker in waiting + firstWorker) {
        worker.join(TimeUnit.SECONDS.toMillis(SESSION_WAIT_SECONDS))
        check(!worker.isAlive) { "beforeGame did not end" }
    }

    // Both onDestroy calls, then the first launch's own final push, then the newer launch. The one
    // destroyed while it waited never reached the library.
    check(
        backend.calls ==
            listOf("beforeGame", "afterGame:3000", "afterGame:3000", "afterGame:0", "beforeGame"),
    ) { "unexpected call order: ${backend.calls}" }
    check(firstResult.get().contains(""""code":"cancelled"""")) { "bad result: ${firstResult.get()}" }
    check(closedResult.get().contains(""""code":"cancelled"""")) { "bad result: ${closedResult.get()}" }
    check(newerResult.get().contains(""""start":"synced"""")) { "bad result: ${newerResult.get()}" }
}

private fun testOnPauseAndOnResumeReturnAtOnceAndPreserveOrder() {
    val backend = FakeSessionBackend()
    val entered = CountDownLatch(1)
    val gate = CountDownLatch(1)
    backend.pauseEntered = entered
    backend.pauseGate = gate

    val session = SaveRelaySession(TEST_MANIFEST, TEST_SAVES, backend)
    val pauseDone = CountDownLatch(1)
    val resumeDone = CountDownLatch(1)

    // Must return at once even while `background()` is blocked on `gate`.
    session.onPause { pauseDone.countDown() }
    session.onResume { resumeDone.countDown() }
    check(entered.await(SESSION_WAIT_SECONDS, TimeUnit.SECONDS)) { "onPause worker did not start" }
    check(resumeDone.count == 1L) { "onResume ran ahead of queued onPause checkpoint" }

    gate.countDown()
    check(pauseDone.await(SESSION_WAIT_SECONDS, TimeUnit.SECONDS))
    check(resumeDone.await(SESSION_WAIT_SECONDS, TimeUnit.SECONDS))
    check(session.awaitLifecycleIdleForTest())

    check(session.syncNow().contains(""""started":true"""))
    check(session.status().contains(""""ready":"ready""""))
    check(session.afterGame().contains(""""state":"done""""))
    check(
        backend.calls ==
            listOf("background", "resume", "syncNow", "status", "afterGame:0"),
    ) { "unexpected call order: ${backend.calls}" }
    session.close()
}

fun main() {
    testWorkerBlockingQueueAndUtf8EmojiPrompt()
    testCancelPromptAndDestroyUnblockWorkerAndDefaultTimeout()
    testDestroyDuringASyncRunsTheFinalPushAfterIt()
    testANewerLaunchStartsOnlyAfterTheDestroyedOnesFinalPush()
    testOnPauseAndOnResumeReturnAtOnceAndPreserveOrder()
    println("ok")
}
