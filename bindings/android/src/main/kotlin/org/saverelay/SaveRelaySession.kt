// SPDX-License-Identifier: MIT
// Adapted from iannitram/ACNH-Universal at d088071a (MIT): android/java/io/github/acnhrecomp/Relay.java
// (beforeGame worker and blocking ask queue) and runtime/src/platform_android_wrapper.cpp
// (pause checkpoint, resume remark, and 3000 ms bounded final push). See NOTICE.
package org.saverelay

import java.util.concurrent.ArrayBlockingQueue
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.CountDownLatch
import java.util.concurrent.ExecutorService
import java.util.concurrent.Executors
import java.util.concurrent.RejectedExecutionException
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean

/**
 * Android lifecycle and JSON prompt bridge around save-relay's phone session controller (#514, #519).
 *
 * Keeps the worker-thread and blocking-queue prompt pattern out of host apps while importing no
 * Android UI or `Intent` classes:
 * - [beforeGame] runs `save_relay_session_before_game` on a worker thread. Whenever the Rust
 *   session controller needs user input ([KIND_SIGN_IN], [KIND_CONFLICT], [KIND_HELD],
 *   [KIND_BLOCKED]), the worker blocks on an internal single-slot queue and hands the JSON request
 *   string to the attached prompt listener (which posts to the main thread, renders its own UI,
 *   and calls [answer] or [answerJson]).
 * - [onPause] dispatches `save_relay_session_background` (checkpoint push keeping the
 *   open-elsewhere mark) on a background worker and returns at once so `Activity.onPause()` never
 *   stalls the main thread.
 * - [onResume] dispatches `save_relay_session_resume` on the same background worker and returns at
 *   once, retrying `playing.json` when a prior checkpoint left `mark_waiting` set.
 * - [syncNow] starts an on-demand in-game checkpoint (`save_relay_session_sync_now`) and returns at
 *   once; poll [status] (`save_relay_session_status`) for readiness and outcome.
 * - [afterGame] and [onDestroy] run `save_relay_session_after_game`, sharing `SaveRelay.pushBounded`'s
 *   bounded final-push slot ([FINAL_PUSH_TIMEOUT_MS] = 3000 ms by default on [onDestroy]).
 */
class SaveRelaySession : AutoCloseable {
    val relay: SaveRelay?
    val manifestJson: String
    val savesDir: String

    private val backend: SessionBackend
    private val askBridge = JniSessionAskBridge(this)
    private val promptLock = Any()
    private var promptListener: ((String) -> Unit)? = null
    private var waitingRequest: String? = null
    private var waitingQueue: ArrayBlockingQueue<PromptReply>? = null
    private var beforeGameThread: Thread? = null
    private val beforeGameRunning = AtomicBoolean(false)

    /** Stands for this object in [playOwners], which must not keep an `Activity` alive. */
    private val ownerToken = Any()

    @Volatile
    private var destroyed = false

    private val lifecycleExecutor: ExecutorService =
        Executors.newSingleThreadExecutor { runnable ->
            Thread(runnable, "save-relay-session-bg").apply { isDaemon = true }
        }

    /**
     * Creates a session controller for one game (`manifestJson`, `savesDir`) using the active
     * [SaveRelay] host. If [onPrompt] is supplied, it receives each JSON prompt request from the
     * `beforeGame` worker thread (post to the Android main thread before touching Views).
     */
    constructor(
        relay: SaveRelay,
        manifestJson: String,
        savesDir: String,
        onPrompt: ((String) -> Unit)? = null,
    ) {
        SaveRelayLibrary.ensureLoaded()
        this.relay = relay
        this.manifestJson = manifestJson
        this.savesDir = savesDir
        this.promptListener = onPrompt
        this.backend = JniBackend()
    }

    internal constructor(
        manifestJson: String,
        savesDir: String,
        backend: SessionBackend,
        onPrompt: ((String) -> Unit)? = null,
    ) {
        this.relay = null
        this.manifestJson = manifestJson
        this.savesDir = savesDir
        this.promptListener = onPrompt
        this.backend = backend
    }

    /** Whether [onDestroy] or [close] has been called on this session. */
    val isDestroyed: Boolean
        get() = destroyed

    /** Whether an asynchronous [beforeGame] worker thread is currently running. */
    val isBeforeGameRunning: Boolean
        get() = beforeGameRunning.get()

    /**
     * Attaches or replaces the prompt listener (`null` detaches the current screen, for example
     * across an `Activity` configuration change). When a non-null [listener] is attached while a
     * prompt is already waiting for an answer, [listener] is invoked immediately with that waiting
     * JSON request.
     */
    fun setPromptListener(listener: ((String) -> Unit)?) {
        val pending: String?
        synchronized(promptLock) {
            if (destroyed) {
                promptListener = null
                return
            }
            promptListener = listener
            pending = if (listener != null) waitingRequest else null
        }
        if (listener != null && pending != null) {
            deliverToListener(listener, pending)
        }
    }

    /** Detaches the current prompt listener without cancelling a waiting prompt. */
    fun clearPromptListener() = setPromptListener(null)

    /** The JSON prompt request currently waiting for [answer], or `null` if none is waiting. */
    fun pendingPrompt(): String? = synchronized(promptLock) { waitingRequest }

    /**
     * Submits a plain choice token (`"signed_in"`, `"not_now"`, `"cancel"`, `"server"`, `"local"`,
     * `"play_anyway"`, `"check_again"`, `"retry"`, `"sign_in_again"`, `"turn_off"`, or `"quit"` to
     * end [beforeGame] without syncing) to the currently waiting prompt, encoded as
     * `{"answer":"..."}`. Returns `true` if a waiting prompt received it.
     */
    fun answer(choice: String): Boolean = answerJson("{\"answer\":${quoteJsonString(choice)}}")

    /**
     * Submits a raw JSON prompt reply (`{"answer":"..."}`) to the currently waiting prompt and
     * unblocks the `beforeGame` worker thread. Returns `true` if a waiting prompt received it.
     */
    fun answerJson(replyJson: String): Boolean {
        val queue: ArrayBlockingQueue<PromptReply>?
        synchronized(promptLock) {
            queue = waitingQueue
            if (queue != null) {
                waitingRequest = null
            }
        }
        return queue?.offer(PromptReply(replyJson)) == true
    }

    /**
     * Unblocks the currently waiting prompt without a choice (`null` reply): the screen could not
     * be shown, so the Rust bridge asks again shortly. Ten `null` replies in a row end [beforeGame]
     * with error code `"cancelled"`. For a player who closed the screen, use [answer] instead
     * (`"cancel"` on a sign-in, or `"quit"` to end the launch).
     */
    fun cancelPrompt(): Boolean {
        val queue: ArrayBlockingQueue<PromptReply>?
        synchronized(promptLock) {
            queue = waitingQueue
            waitingRequest = null
        }
        return queue?.offer(PromptReply(null)) == true
    }

    /**
     * Runs `save_relay_session_before_game` synchronously on the calling worker thread, blocking on
     * the prompt queue whenever user input is required, and returns the `"session-before-game"`
     * JSON envelope (`data.start` is `"synced"` or `"sync_off"`, or error code `"cancelled"` once
     * the session is destroyed, the answer was `"quit"`, or ten `null` replies came in a row: do
     * not start the game on it). Never call this overload on the main thread.
     *
     * A session destroyed while a sync ran with no prompt up has nothing to interrupt: the sync
     * finishes, then this method runs [afterGame] itself, because [onDestroy]'s final push came too
     * early to clear the open-elsewhere mark, and answers `"cancelled"`.
     *
     * One launch per [savesDir] at a time, over all sessions of the process: a second session of
     * the same game waits here until the first one's launch, that final push included, has ended.
     */
    fun beforeGame(): String =
        synchronized(launchLocks.getOrPut(savesDir) { Any() }) { launchUnderLock() }

    /**
     * [beforeGame] for the holder of this [savesDir]'s launch lock. The library keeps one play
     * session per game, not per [SaveRelaySession]: without the lock the final push here would end
     * the play session of a newer launch. [onDestroy] never takes it, so the main thread does not
     * wait for a launch.
     */
    private fun launchUnderLock(): String {
        if (destroyed) return DESTROYED_ENVELOPE
        val envelope = backend.beforeGame(manifestJson, savesDir, askBridge)
        // Only for a play session this call started. Recorded before `destroyed` is read, so either
        // onDestroy or this thread runs the final push.
        val started = envelope.contains("\"ok\":true")
        if (started) {
            topLevelId(manifestJson)?.let { playOwners[it] = ownerToken }
        }
        if (!destroyed) return envelope
        if (started) {
            afterGame(0)
        }
        return DESTROYED_ENVELOPE
    }

    /**
     * Starts [beforeGame] on a dedicated background worker thread (`"save-relay-before-game"`) and
     * returns `true` at once, or `false` if a `beforeGame` worker is already running or this
     * session has been destroyed. When `beforeGame` finishes (and [isDestroyed] is still `false`),
     * [onComplete] receives the `"session-before-game"` JSON envelope. It can be an error: start
     * the game only when `ok` is `true`, not on error code `"cancelled"` (the answer was `"quit"`,
     * or ten `null` replies came in a row).
     */
    fun beforeGame(onComplete: (String) -> Unit): Boolean {
        if (destroyed || !beforeGameRunning.compareAndSet(false, true)) {
            return false
        }
        val worker =
            Thread(
                {
                    val envelope =
                        try {
                            beforeGame()
                        } finally {
                            synchronized(promptLock) {
                                if (beforeGameThread === Thread.currentThread()) {
                                    beforeGameThread = null
                                }
                            }
                            beforeGameRunning.set(false)
                        }
                    if (!destroyed) {
                        onComplete(envelope)
                    }
                },
                "save-relay-before-game",
            ).apply { isDaemon = true }
        synchronized(promptLock) {
            if (destroyed) {
                beforeGameRunning.set(false)
                return false
            }
            beforeGameThread = worker
        }
        worker.start()
        return true
    }

    /**
     * Runs the background checkpoint synchronously on the calling worker thread
     * (`save_relay_session_background`), keeping this device's open-elsewhere mark. Prefer
     * [onPause] from Android lifecycle callbacks so the main thread never blocks.
     */
    fun background(): String = backend.background(manifestJson, savesDir)

    /**
     * Android `Activity.onPause` / `APP_CMD_PAUSE` hook: schedules [background] (checkpoint push,
     * keeping the open-elsewhere mark) on this session's background worker and returns at once.
     */
    fun onPause(onComplete: ((String) -> Unit)? = null) {
        submitLifecycleWork(onComplete) { background() }
    }

    /**
     * Runs the foreground mark retry synchronously on the calling worker thread
     * (`save_relay_session_resume`), retrying `playing.json` when a prior checkpoint left
     * `mark_waiting` set. Prefer [onResume] from Android lifecycle callbacks.
     */
    fun resume(): String = backend.resume(manifestJson, savesDir)

    /**
     * Android `Activity.onResume` / `APP_CMD_RESUME` hook: schedules [resume] on this session's
     * background worker (ordered after any queued [onPause] checkpoint) and returns at once.
     */
    fun onResume(onComplete: ((String) -> Unit)? = null) {
        submitLifecycleWork(onComplete) { resume() }
    }

    /**
     * Starts an on-demand in-game checkpoint push (`save_relay_session_sync_now`, "Sync now") on
     * the library's `SyncNowSlot` worker thread and returns at once (`data.started` is `false` when
     * one is already running). Poll [status] for `data.outcome` and `data.ready`.
     */
    fun syncNow(): String = backend.syncNow(manifestJson, savesDir)

    /**
     * Reads offline session status (`save_relay_session_status`): `ready`, `ready_code`, `outcome`,
     * `outcome_code`, `booted`, `pulled`, `final_push_running`, `restored_ready`, `push_waiting`,
     * `mark_waiting`, `last_synced`, and `service`. Makes no network request.
     */
    fun status(): String = backend.status(manifestJson, savesDir)

    /**
     * Runs the session's final push when the game quits (`save_relay_session_after_game`), clearing
     * the open-elsewhere mark on success and resetting the session's play state. When [timeoutMs]
     * is `0` (the default here, for a clean quit on a worker thread), waits until the push
     * finishes; pass a positive bound (such as [FINAL_PUSH_TIMEOUT_MS]) when called from UI
     * teardown, or call [onDestroy].
     *
     * Only the object whose [beforeGame] last started the game ends its play session. On any other
     * object this changes nothing and answers `"not_booted"`, as do [onDestroy] and [close].
     */
    fun afterGame(timeoutMs: Int = 0): String {
        val game = topLevelId(manifestJson)
        if (game != null) {
            val owner = playOwners[game]
            if (owner != null && owner !== ownerToken) {
                return "{\"ok\":true,\"command\":\"session-after-game\"," +
                    "\"data\":{\"game\":${quoteJsonString(game)},\"state\":\"not_booted\"," +
                    "\"message\":\"another session object started this game\"}}"
            }
            // Before the push, so a launch that follows it keeps its own entry.
            playOwners.remove(game, ownerToken)
        }
        return backend.afterGame(manifestJson, savesDir, timeoutMs)
    }

    /**
     * Android `Activity.onDestroy` hook: detaches the prompt listener, answers any waiting (or
     * later) prompt with `"quit"` so [beforeGame] ends without syncing, stops accepting background
     * pause/resume work, and runs the bounded final push (`save_relay_session_after_game`, sharing
     * `SaveRelay.pushBounded`'s single bounded slot) for up to [timeoutMs] (default
     * [FINAL_PUSH_TIMEOUT_MS], 3000 ms). When a [beforeGame] sync is still running this answers
     * `"not_booted"`, and [beforeGame] runs the final push on its own thread once the sync ends.
     * It also answers `"not_booted"`, and changes nothing, when another object started the game since.
     */
    fun onDestroy(timeoutMs: Int = FINAL_PUSH_TIMEOUT_MS): String {
        val queueToWake: ArrayBlockingQueue<PromptReply>?
        val workerToInterrupt: Thread?
        synchronized(promptLock) {
            destroyed = true
            promptListener = null
            waitingRequest = null
            queueToWake = waitingQueue
            waitingQueue = null
            workerToInterrupt = beforeGameThread
            beforeGameThread = null
        }
        queueToWake?.offer(PromptReply(null))
        workerToInterrupt?.interrupt()
        lifecycleExecutor.shutdown()
        return afterGame(timeoutMs)
    }

    /** Equivalent to calling [onDestroy] with the default [FINAL_PUSH_TIMEOUT_MS] (3000 ms) bound. */
    override fun close() {
        onDestroy(FINAL_PUSH_TIMEOUT_MS)
    }

    /** Drain queued background/resume tasks on [lifecycleExecutor] in unit tests within [timeoutMs]. */
    internal fun awaitLifecycleIdleForTest(timeoutMs: Long = 3000L): Boolean {
        if (lifecycleExecutor.isShutdown) {
            return lifecycleExecutor.awaitTermination(timeoutMs, TimeUnit.MILLISECONDS)
        }
        val latch = CountDownLatch(1)
        return try {
            lifecycleExecutor.execute { latch.countDown() }
            latch.await(timeoutMs, TimeUnit.MILLISECONDS)
        } catch (_: RejectedExecutionException) {
            true
        }
    }

    /** Publish [requestJson] to the active prompt listener and block the worker thread until [answer] or [onDestroy] wakes it. */
    internal fun awaitPromptAnswer(requestJson: String): String? {
        val queue = ArrayBlockingQueue<PromptReply>(1)
        val listener: ((String) -> Unit)?
        synchronized(promptLock) {
            if (destroyed) {
                return QUIT_REPLY
            }
            waitingRequest = requestJson
            waitingQueue = queue
            listener = promptListener
        }
        if (listener != null) {
            deliverToListener(listener, requestJson)
        }
        val reply =
            try {
                queue.take().json
            } catch (_: InterruptedException) {
                Thread.currentThread().interrupt()
                null
            } finally {
                synchronized(promptLock) {
                    if (waitingQueue === queue) {
                        waitingQueue = null
                        waitingRequest = null
                    }
                }
            }
        return if (destroyed) QUIT_REPLY else reply
    }

    /** Queue [work] onto the single-threaded [lifecycleExecutor] unless [onDestroy] has already run. */
    private fun submitLifecycleWork(
        onComplete: ((String) -> Unit)?,
        work: () -> String,
    ) {
        if (destroyed) return
        try {
            lifecycleExecutor.execute {
                if (destroyed) return@execute
                val envelope = work()
                if (!destroyed) {
                    onComplete?.invoke(envelope)
                }
            }
        } catch (_: RejectedExecutionException) {
            // Destroyed concurrently while submitting; onDestroy runs the bounded final push.
        }
    }

    /** Invoke the host UI [listener] with [requestJson], swallowing UI exceptions so the native worker never aborts. */
    private fun deliverToListener(listener: (String) -> Unit, requestJson: String) {
        try {
            listener(requestJson)
        } catch (_: Throwable) {
            // Never allow a UI listener exception to kill the native beforeGame worker thread.
        }
    }

    /** Production [SessionBackend] marshalling UTF-8 byte arrays to and from the native JNI session functions. */
    private inner class JniBackend : SessionBackend {
        /** Encode arguments as UTF-8 bytes and invoke the native before-game session entry point. */
        override fun beforeGame(
            manifestJson: String?,
            savesDir: String?,
            askBridge: JniSessionAskBridge,
        ): String =
            nativeSessionBeforeGame(
                manifestJson?.encodeToByteArray(),
                savesDir?.encodeToByteArray(),
                askBridge,
            ).decodeToString()

        /** Encode arguments as UTF-8 bytes and invoke the native bounded after-game push entry point. */
        override fun afterGame(
            manifestJson: String?,
            savesDir: String?,
            timeoutMs: Int,
        ): String =
            nativeSessionAfterGame(
                manifestJson?.encodeToByteArray(),
                savesDir?.encodeToByteArray(),
                timeoutMs,
            ).decodeToString()

        /** Encode arguments as UTF-8 bytes and invoke the native background checkpoint entry point. */
        override fun background(manifestJson: String?, savesDir: String?): String =
            nativeSessionBackground(
                manifestJson?.encodeToByteArray(),
                savesDir?.encodeToByteArray(),
            ).decodeToString()

        /** Encode arguments as UTF-8 bytes and invoke the native resume remark/mirror entry point. */
        override fun resume(manifestJson: String?, savesDir: String?): String =
            nativeSessionResume(
                manifestJson?.encodeToByteArray(),
                savesDir?.encodeToByteArray(),
            ).decodeToString()

        /** Encode arguments as UTF-8 bytes and invoke the native manual in-game sync entry point. */
        override fun syncNow(manifestJson: String?, savesDir: String?): String =
            nativeSessionSyncNow(
                manifestJson?.encodeToByteArray(),
                savesDir?.encodeToByteArray(),
            ).decodeToString()

        /** Encode arguments as UTF-8 bytes and invoke the native non-blocking session status entry point. */
        override fun status(manifestJson: String?, savesDir: String?): String =
            nativeSessionStatus(
                manifestJson?.encodeToByteArray(),
                savesDir?.encodeToByteArray(),
            ).decodeToString()
    }

    /** Boxed nullable reply JSON placed into [ArrayBlockingQueue] (which forbids raw `null` elements). */
    private class PromptReply(val json: String?)

    /** JNI bridge to the native before-game session controller, passing UTF-8 byte arrays and [askBridge]. */
    private external fun nativeSessionBeforeGame(
        manifestJson: ByteArray?,
        savesDir: ByteArray?,
        askBridge: JniSessionAskBridge?,
    ): ByteArray

    /** JNI bridge to the native after-game bounded push controller (`timeoutMs` in milliseconds). */
    private external fun nativeSessionAfterGame(
        manifestJson: ByteArray?,
        savesDir: ByteArray?,
        timeoutMs: Int,
    ): ByteArray

    /** JNI bridge to the native pause/background checkpoint controller. */
    private external fun nativeSessionBackground(
        manifestJson: ByteArray?,
        savesDir: ByteArray?,
    ): ByteArray

    /** JNI bridge to the native foreground resume controller. */
    private external fun nativeSessionResume(
        manifestJson: ByteArray?,
        savesDir: ByteArray?,
    ): ByteArray

    /** JNI bridge to the native in-game `Sync now` controller. */
    private external fun nativeSessionSyncNow(
        manifestJson: ByteArray?,
        savesDir: ByteArray?,
    ): ByteArray

    /** JNI bridge to the native non-blocking session status query. */
    private external fun nativeSessionStatus(
        manifestJson: ByteArray?,
        savesDir: ByteArray?,
    ): ByteArray

    companion object {
        /** Default bounded wait for [onDestroy] / [close]: matches [SaveRelay.FINAL_PUSH_TIMEOUT_MS] (3000 ms). */
        const val FINAL_PUSH_TIMEOUT_MS = SaveRelay.FINAL_PUSH_TIMEOUT_MS

        /** Prompt `kind` values sent to the host prompt listener (#514, #519). */
        const val KIND_SIGN_IN = "sign_in"
        const val KIND_CONFLICT = "conflict"
        const val KIND_HELD = "held"
        const val KIND_BLOCKED = "blocked"

        /** What every prompt gets once the session is destroyed: nobody is left to ask. */
        private const val QUIT_REPLY = "{\"answer\":\"quit\"}"

        /** What [beforeGame] answers once the session is destroyed, in the library's envelope shape. */
        private const val DESTROYED_ENVELOPE =
            "{\"ok\":false,\"command\":\"session-before-game\"," +
                "\"error\":{\"code\":\"cancelled\",\"message\":\"the session was destroyed\"}}"

        /** One lock per saves folder (one per game, so never many), held for a whole launch. */
        private val launchLocks = ConcurrentHashMap<String, Any>()

        /**
         * Per game id, as the library keeps its play sessions, the [ownerToken] of the object whose
         * [beforeGame] last started the game. No entry: the library decides.
         */
        private val playOwners = ConcurrentHashMap<String, Any>()

        /** A string `"id"` field, any other string, or a bracket. Braces are escaped for Android's ICU. */
        private val ID_OR_NESTING =
            Regex(""""id"\s*:\s*"([^"\\]*+)"|"(?:[^"\\]++|\\.)*+"|[\{\}\[\]]""")

        /** The top-level `"id"` of a manifest (ids need no unescaping), or `null` if it has none. */
        private fun topLevelId(manifestJson: String): String? {
            var depth = 0
            var id: String? = null
            for (token in ID_OR_NESTING.findAll(manifestJson)) {
                when (token.value) {
                    "{", "[" -> depth++
                    "}", "]" -> depth--
                    else -> if (depth == 1) id = token.groups[1]?.value ?: id
                }
            }
            return id
        }

        private const val HEX = "0123456789abcdef"

        /** Escape and double-quote [value] as a standard RFC 8259 JSON string literal without external JSON dependencies. */
        internal fun quoteJsonString(value: String): String {
            val out = StringBuilder(value.length + 2)
            out.append('"')
            for (ch in value) {
                when (ch) {
                    '\\' -> out.append("\\\\")
                    '"' -> out.append("\\\"")
                    '\n' -> out.append("\\n")
                    '\r' -> out.append("\\r")
                    '\t' -> out.append("\\t")
                    '\b' -> out.append("\\b")
                    '\u000C' -> out.append("\\u000c")
                    else ->
                        if (ch < '\u0020') {
                            out.append("\\u00")
                            out.append(HEX[(ch.code shr 4) and 0xF])
                            out.append(HEX[ch.code and 0xF])
                        } else {
                            out.append(ch)
                        }
                }
            }
            out.append('"')
            return out.toString()
        }
    }
}

/** Seam over the six native session calls so JVM unit tests can exercise [SaveRelaySession] without loading JNI. */
internal interface SessionBackend {
    /** Run the blocking before-game pull/prompt loop and return its JSON envelope. */
    fun beforeGame(
        manifestJson: String?,
        savesDir: String?,
        askBridge: JniSessionAskBridge,
    ): String

    /** Run the bounded quit-time push (`timeoutMs`) and return its JSON envelope. */
    fun afterGame(
        manifestJson: String?,
        savesDir: String?,
        timeoutMs: Int,
    ): String

    /** Run the silent background checkpoint push and return its JSON envelope. */
    fun background(manifestJson: String?, savesDir: String?): String

    /** Re-assert this device's open-elsewhere mark and mirror catch-up on resume, returning its JSON envelope. */
    fun resume(manifestJson: String?, savesDir: String?): String

    /** Run an explicit in-game `Sync now` check/push and return its JSON envelope. */
    fun syncNow(manifestJson: String?, savesDir: String?): String

    /** Read non-blocking local session readiness and last `Sync now` outcome as a JSON envelope. */
    fun status(manifestJson: String?, savesDir: String?): String
}

/**
 * Standard UTF-8 byte-array adapter between `save_relay_jni.c`'s `session_ask` and
 * [SaveRelaySession] (#519, #779). Method [ask] is `public` on this `internal` class so its JVM
 * bytecode name is `"ask"` with descriptor `"([B)[B"`.
 */
internal class JniSessionAskBridge(private val session: SaveRelaySession) {
    /** Decode [request] from UTF-8, wipe the input buffer, block for the host answer, and return UTF-8 reply bytes. */
    fun ask(request: ByteArray): ByteArray? {
        val requestJson =
            try {
                request.decodeToString()
            } finally {
                request.fill(0)
            }
        val replyJson = session.awaitPromptAnswer(requestJson) ?: return null
        return replyJson.encodeToByteArray()
    }
}
