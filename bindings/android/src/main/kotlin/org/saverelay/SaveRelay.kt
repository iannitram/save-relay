package org.saverelay

/**
 * save-relay for Android. Create one instance for the process and keep it (an application-level
 * singleton): the native library holds one host (credentials and network) at a time, and the
 * newest successfully initialised instance owns it.
 *
 * Threading: every method may block on the network, disk, or a game lock, so call all of them
 * off the main thread. Save-sync calls for one game serialize through a per-game lock (a second
 * call waits up to 10 seconds, then answers [ERROR_BUSY]); calls for different games may run at
 * once. The game-file methods are meant to be used from several threads at once: run
 * [gameFilesDownload] on one background thread (a foreground service for gigabytes) and call
 * [gameFilesProgress] and [gameFilesCancel] from others; they return at once. One download runs
 * at a time per process. See `include/save_relay.h` for the full contract (version 1).
 */
class SaveRelay(
    home: String,
    data: String,
    config: String,
    documents: String? = null,
    host: SaveRelayHost,
) : AutoCloseable {
    init {
        SaveRelayLibrary.ensureLoaded()
    }

    /**
     * The answer of the native init. The library and this wrapper's own bookkeeping change the
     * current host under one lock, so several instances created at once agree with the library
     * on which one is current.
     */
    val initialized: String =
        synchronized(registry) {
            take(
                nativeInit(
                    home.encodeToByteArray(),
                    data.encodeToByteArray(),
                    config.encodeToByteArray(),
                    documents?.encodeToByteArray(),
                    JniHostBridge(host),
                ),
            ).also { line ->
                // Only an instance the library accepted owns the host: a refused one (`busy`,
                // while a download runs) must never tear down the running download's host.
                if (line.contains("\"ok\":true")) current = this
            }
        }

    /**
     * Whether the library accepted this instance's host. A refused instance (`busy`, because a
     * download was running) is not connected: its calls would use whichever host is active, so
     * create it again once the download has returned.
     */
    val isReady: Boolean = initialized.contains("\"ok\":true")

    @Suppress("PLATFORM_CLASS_MAPPED_TO_KOTLIN")
    private val lifecycle = java.lang.Object()
    private var activeDownloads = 0
    private var closeRequested = false

    fun pull(manifestJson: String?, savesDir: String?, resolve: String? = null): String =
        take(
            nativePull(
                manifestJson?.encodeToByteArray(),
                savesDir?.encodeToByteArray(),
                resolve?.encodeToByteArray(),
            ),
        )

    fun push(manifestJson: String?, savesDir: String?, resolve: String? = null): String =
        take(
            nativePush(
                manifestJson?.encodeToByteArray(),
                savesDir?.encodeToByteArray(),
                resolve?.encodeToByteArray(),
            ),
        )

    /**
     * A checkpoint push, for when the app goes to the background and the game goes on: the
     * saves go up as [push] sends them, but this device keeps its open-elsewhere mark and its
     * play session (owner ruling 2026-12-05). Call [push] when the game really quits: only it
     * clears the mark. The envelope is [push]'s.
     */
    fun checkpoint(manifestJson: String?, savesDir: String?, resolve: String? = null): String =
        take(
            nativeCheckpoint(
                manifestJson?.encodeToByteArray(),
                savesDir?.encodeToByteArray(),
                resolve?.encodeToByteArray(),
            ),
        )

    /**
     * Retries this device's open-elsewhere mark when a checkpoint could not write it back
     * (#504). Call it on resume (the app is back in front), before [pull], with the game id. When
     * [status]'s `data.mark_waiting` is false it does nothing and touches no server. The `remark`
     * envelope's `data.outcome` is `nothing_to_do`, `kept`, `elsewhere` or `moved_on`; a failed
     * write or an unreachable server keeps the flag for the next try.
     */
    fun remark(game: String?): String = take(nativeRemark(game?.encodeToByteArray()))

    /**
     * The final push of an activity that is being destroyed: [push] on a worker, waited for at
     * most [timeoutMs] (more than 0; defaults to [FINAL_PUSH_TIMEOUT_MS], 3000 ms), so the caller
     * never hangs. Returns a `push` envelope (`ok: true`) with `data.state`:
     * - `done`: finished within the bound; `data` also carries the normal [push] report.
     * - `late`: still running past the bound; it keeps going while the process lives, and the
     *   push-waiting flag (`push_waiting` in [status]) stays raised until it finishes so the next
     *   [pull] sends the saves first.
     * - `taken`: another final push is already running (a new one is allowed once it finishes).
     *
     * Inner push failures within the bound and invalid arguments return the normal `push` error
     * envelope (`ok: false`). See `docs/android.md`.
     */
    fun pushBounded(
        manifestJson: String?,
        savesDir: String?,
        resolve: String? = null,
        timeoutMs: Int = FINAL_PUSH_TIMEOUT_MS,
    ): String =
        take(
            nativePushBounded(
                manifestJson?.encodeToByteArray(),
                savesDir?.encodeToByteArray(),
                resolve?.encodeToByteArray(),
                timeoutMs,
            ),
        )

    fun status(manifestJson: String?, savesDir: String?): String =
        take(nativeStatus(manifestJson?.encodeToByteArray(), savesDir?.encodeToByteArray()))

    /**
     * Play anyway: `pull --anyway`, after [pull] answered `held` (another device has the game
     * open; `data.held` names it). The saves come down past that device's open-elsewhere mark
     * and this device writes its own. The envelope is [pull]'s.
     */
    fun pullAnyway(manifestJson: String?, savesDir: String?, resolve: String? = null): String =
        take(
            nativePullAnyway(
                manifestJson?.encodeToByteArray(),
                savesDir?.encodeToByteArray(),
                resolve?.encodeToByteArray(),
            ),
        )

    /**
     * Which copy a conflict resolves to, by the shared rule: the `resolve-conflict` envelope.
     * [reportJson] is the `data` of a pull, push or checkpoint report; the answer's `data` is
     * `keep-server`, `keep-local` or null (ask the player). No network.
     */
    fun resolveConflict(reportJson: String?): String =
        take(nativeResolveConflict(reportJson?.encodeToByteArray()))

    /** The server's history of [game] (a manifest id), newest first: the `history` envelope. */
    fun history(game: String?): String = take(nativeHistory(game?.encodeToByteArray()))

    /**
     * Brings back the history entry [entry] into [savesDir] as the newest revision: the `restore`
     * envelope. Unsynced local changes are kept first as an entry (`data.backup`).
     */
    fun restore(manifestJson: String?, savesDir: String?, entry: String?): String =
        take(
            nativeRestore(
                manifestJson?.encodeToByteArray(),
                savesDir?.encodeToByteArray(),
                entry?.encodeToByteArray(),
            ),
        )

    /** Every game this device remembers, who has it open and the server's side: `where`. */
    fun whereOpen(): String = take(nativeWhereOpen())

    /**
     * Signs this device out (`sign-out`): every credential of the setup goes through
     * [SaveRelayHost.credentialDelete], then the setup is forgotten. Saves stay.
     */
    fun signOut(): String = take(nativeSignOut())

    /**
     * Turns save sync off (`sync-off`): the sync setup is forgotten, but a game-files setup
     * record keeps game-file installs working. Save-sync calls answer `not_set_up`.
     */
    fun syncOff(): String = take(nativeSyncOff())

    /**
     * Whether this device is set up, for which service and account (`status` with no game:
     * `data.configured`, `data.service`, `data.account`). Reads no credential and no network.
     */
    fun accountStatus(): String = take(nativeAccountStatus())

    /**
     * The two-cloud status (`mirror status`, X10): for each game this machine knows, what the two
     * clouds hold and the verdict (`data.games[].verdict` is `empty`, `in_sync`, `seed`,
     * `fast_forward` or `diverged`), plus `data.primary`, `data.secondary` and the games whose
     * second cloud is behind (`data.pending`). Read-only. Answers error code `usage` when no
     * second cloud is set up. Blocks on two clouds: call it off the main thread.
     */
    fun mirrorStatus(): String = take(nativeMirrorStatus())

    /**
     * Catches up a second cloud that is behind (`mirror sync`, X10): `data.synced` names the
     * games left level, `data.pending` the ones still behind. Call it after the app returns to
     * the foreground. Answers error code `usage` when no second cloud is set up. Blocks on two
     * clouds: call it off the main thread.
     */
    fun mirrorSync(): String = take(nativeMirrorSync())

    /**
     * Turns the second cloud off (`sign-out --mirror`, X10): its refresh token goes through
     * [SaveRelayHost.credentialDelete] and `mirror.json` is forgotten; the primary and the
     * saves stay. Blocks on the network (best-effort token revocation): call it off the main
     * thread.
     */
    fun mirrorOff(): String = take(nativeMirrorOff())

    fun setup(
        server: String?,
        user: String?,
        password: String?,
        device: String? = null,
        root: String? = null,
    ): String {
        val passwordBytes = password?.encodeToByteArray()
        return try {
            take(
                nativeSetup(
                    server?.encodeToByteArray(),
                    user?.encodeToByteArray(),
                    passwordBytes,
                    device?.encodeToByteArray(),
                    root?.encodeToByteArray(),
                ),
            )
        } finally {
            passwordBytes?.fill(0)
        }
    }

    fun signInStart(
        service: String?,
        redirectUri: String?,
        device: String? = null,
        root: String? = null,
    ): String =
        take(
            nativeSignInStart(
                service?.encodeToByteArray(),
                redirectUri?.encodeToByteArray(),
                device?.encodeToByteArray(),
                root?.encodeToByteArray(),
            ),
        )

    /**
     * Completes browser OAuth using the redirect URL returned to the app.
     *
     * On Android 15+, reply to the loopback redirect and bring the app back to the foreground
     * before calling this method (backgrounded apps without a foreground service have outbound
     * DNS/HTTP blocked). On `server_unreachable` or `server_error`, save-relay keeps the pending
     * sign-in so the caller can retry briefly once foreground network access is restored.
     * See `docs/android.md`.
     */
    fun signInFinish(redirectUrl: String?): String {
        val redirectBytes = redirectUrl?.encodeToByteArray()
        return try {
            take(nativeSignInFinish(redirectBytes))
        } finally {
            redirectBytes?.fill(0)
        }
    }

    /**
     * Starts the second cloud's sign-in (`setup --service <gdrive|dropbox> --mirror`, X10): sign
     * in to the primary first, then call this, then complete it with [mirrorSignInFinish]. The
     * service must be a different one from the primary's (otherwise error code `usage`). `device`
     * and `root` may be null; the primary's root and device are used. Blocks while it starts the
     * sign-in: call it off the main thread. See `docs/android.md`, "Two clouds".
     */
    fun mirrorSignInStart(
        service: String?,
        redirectUri: String?,
        device: String? = null,
        root: String? = null,
    ): String =
        take(
            nativeMirrorSignInStart(
                service?.encodeToByteArray(),
                redirectUri?.encodeToByteArray(),
                device?.encodeToByteArray(),
                root?.encodeToByteArray(),
            ),
        )

    /**
     * Completes the second cloud's browser sign-in with the redirect URL returned to the app
     * (X10). Writes `mirror.json`, not `config.json`: the primary is not touched. On Android 15+,
     * return to the app before calling this, as [signInFinish]; a `server_unreachable` or
     * `server_error` keeps the pending sign-in for a retry. Blocks: call it off the main thread.
     */
    fun mirrorSignInFinish(redirectUrl: String?): String {
        val redirectBytes = redirectUrl?.encodeToByteArray()
        return try {
            take(nativeMirrorSignInFinish(redirectBytes))
        } finally {
            redirectBytes?.fill(0)
        }
    }

    // Game files: resumable downloads (docs/assets.md, #305, #309, #310). They come from whichever
    // service this device is signed in to or set up for: the Dropbox App folder, the Nextcloud
    // WebDAV files root, or My Drive under `drive.file`, with the same calls and answers for every
    // service. `destDir` is where an app's files go and `stateDir` where the library keeps its
    // checkpoints and `.part` files: app-private, on the same file system, neither inside the
    // other, and neither inside a saves folder (`destDir` may hold one, if no file of the
    // manifest lands in or above it). Every answer is the usual JSON envelope; an error also
    // carries `error.class`
    // ("retryable", "not_yet_uploaded", "reauth_needed" or "fatal"). Contract version
    // [GAME_FILES_VERSION]; the header `include/save_relay.h` is the reference.
    //
    // Layout: `game-files/<appId>/android/manifest.json` with the payload under
    // `game-files/<appId>/android/files/`; the `android` part is the library's own, never a
    // manifest's. Without that manifest the flat folder of 1.0.0-rc.3 (`game-files/<appId>/`) is
    // read in place. An app whose files sit in a legacy folder of its own uses
    // [gameFilesPlanLegacy] and [gameFilesDownloadLegacy].
    //
    // Pause is cancel: there is no separate pause call and no "paused" state. A cancel stops
    // the download after the chunk in flight is durable and keeps the checkpoint, and the next
    // download call continues from it; only cleanup discards the checkpoint. One download runs at
    // a time per process; a second answers "busy".
    //
    // Free space: a download that needs more bytes than the device has free answers error code
    // `storage_full` (class `fatal` until space is freed) before the file is fetched; what was
    // fetched is kept. The plan's `data.bytes_free` and `data.bytes_to_fetch` let the app ask
    // the player first.

    /** The version of the game-file interface the loaded native library speaks (see [GAME_FILES_VERSION]). */
    fun gameFilesVersion(): Int = nativeGameFilesVersion()

    /**
     * What is published for this system, on the service and the second cloud: the
     * `game-files-list` envelope (`data.games` with `app_id` and `clouds`, `data.unreachable`,
     * `data.reauth_needed`).
     * Makes network requests, so call it off the main thread.
     */
    fun gameFilesList(): String = take(nativeGameFilesList())

    /**
     * What a download would do, from file sizes only (nothing is written). Makes one network
     * request: call it off the main thread.
     */
    fun gameFilesPlan(appId: String?, destDir: String?, stateDir: String?): String =
        take(
            nativeGameFilesPlan(
                appId?.encodeToByteArray(),
                destDir?.encodeToByteArray(),
                stateDir?.encodeToByteArray(),
            ),
        )

    /**
     * Downloads or resumes everything missing. Blocks until it finishes, fails or is cancelled
     * (minutes to hours): run it on a background thread, never the main thread (a foreground
     * service for gigabytes), and poll [gameFilesProgress] from another. One download runs at
     * a time per process; a second call answers error code `busy` (class `retryable`) and
     * leaves the running one alone. A cancel ([gameFilesCancel]) stops it after the current
     * chunk is durable and the answer's `data.state` is `cancelled`; a killed process or a
     * dropped network loses at most one chunk. Call it again and it continues.
     *
     * The host's `SaveRelayHost.http` must send the request's `Range` and `If-Match` headers,
     * return the 206 answer with its `Content-Range`, `ETag` and `Dropbox-API-Result` headers
     * unchanged, use `Accept-Encoding: identity` and `Content-Type: application/octet-stream`
     * (a bodiless POST otherwise gets a form type and a 400 from Dropbox), and stop reading after
     * `maxResponseBytes + 1` bytes, returning them (a longer answer is refused as too large, not
     * retried). A file that changes on the service mid-download is code `remote_changed`
     * (class `retryable`: the next call restarts that file). A blocked download host is code
     * [ERROR_DOWNLOAD_HOST_BLOCKED] (class `fatal`): tell the player to try another network; a
     * later call on a working network continues.
     *
     * [close] while this runs cancels it and releases the host only after it has returned.
     */
    fun gameFilesDownload(appId: String?, destDir: String?, stateDir: String?): String =
        trackedDownload("game-files-download") {
            take(
                nativeGameFilesDownload(
                    appId?.encodeToByteArray(),
                    destDir?.encodeToByteArray(),
                    stateDir?.encodeToByteArray(),
                ),
            )
        }

    /**
     * Verify one file the app downloaded itself and take it into the install
     * (`save_relay_game_files_publish_external`, since version 6): the entry [path] of
     * [manifestJson], with its bytes at [downloadedFile] (an absolute path outside the game,
     * state and saves folders). On ok the library owns the file and it is gone from that path;
     * on an error it is still there, unless it had already reached the game folder or an update
     * that had begun its commit. While `data.ready` is false, `data.missing` names the first
     * manifest file still to hand over. A file in the game folder that matches neither the
     * manifest nor the install record is never replaced: its path answers `destination_conflict`
     * until that file is moved away or removed. Blocks while it hashes: call it off the main
     * thread.
     */
    fun gameFilesPublishExternal(
        appId: String?,
        destDir: String?,
        stateDir: String?,
        manifestJson: String?,
        path: String?,
        downloadedFile: String?,
    ): String =
        take(
            nativeGameFilesPublishExternal(
                appId?.encodeToByteArray(),
                destDir?.encodeToByteArray(),
                stateDir?.encodeToByteArray(),
                manifestJson?.encodeToByteArray(),
                path?.encodeToByteArray(),
                downloadedFile?.encodeToByteArray(),
            ),
        )

    /**
     * Whether [appId] is installed in [destDir] with its state in [stateDir]. Offline: reads
     * those two folders only and makes no network request. It takes the state lock, so it may
     * block while it finishes an interrupted update; a download holding the lock answers `busy`.
     * Without an interrupted update it checks file sizes only (never contents), so it is safe on
     * the UI thread. `data` is `app_id`, `ready`, `busy`, `missing` (the first missing or
     * wrong-size file, when one is) and `hint` (a missing record points at one complete run to
     * adopt the files).
     */
    fun gameFilesInstalled(appId: String?, destDir: String?, stateDir: String?): String =
        take(
            nativeGameFilesInstalled(
                appId?.encodeToByteArray(),
                destDir?.encodeToByteArray(),
                stateDir?.encodeToByteArray(),
            ),
        )

    /**
     * [gameFilesInstalled] with an explicit `verify` flag (default false, the size-only check):
     * when true, every recorded file that passed the size check is also hashed against the
     * install record, so `verified` is true only when all matched and `changed` names the first
     * file whose SHA-256 differs. Same envelope, offline rules and state lock.
     */
    fun gameFilesInstalledWithVerify(
        appId: String?,
        destDir: String?,
        stateDir: String?,
        verify: Boolean = false,
    ): String =
        take(
            nativeGameFilesInstalledWithVerify(
                appId?.encodeToByteArray(),
                destDir?.encodeToByteArray(),
                stateDir?.encodeToByteArray(),
                verify,
            ),
        )

    /**
     * [gameFilesPlan] for an app whose files sit in a legacy folder (`legacyRoot`, for ACNH
     * `acnh-universal-game/android`): the manifest is `<legacyRoot>/manifest.json` and the
     * payload sits beside it. Read in place; nothing on the service is moved. `legacyRoot` is a
     * plain relative path from the app's own code, never from a manifest.
     */
    fun gameFilesPlanLegacy(
        appId: String?,
        destDir: String?,
        stateDir: String?,
        legacyRoot: String?,
    ): String =
        take(
            nativeGameFilesPlanLegacy(
                appId?.encodeToByteArray(),
                destDir?.encodeToByteArray(),
                stateDir?.encodeToByteArray(),
                legacyRoot?.encodeToByteArray(),
            ),
        )

    /**
     * [gameFilesDownload] for an app whose files sit in a legacy folder (see
     * [gameFilesPlanLegacy]), with the same rules: it blocks, one download runs at a time, a
     * cancel keeps the checkpoint. A partial legacy folder installs the files that are there
     * and ends in `not_yet_uploaded`; a later call continues.
     */
    fun gameFilesDownloadLegacy(
        appId: String?,
        destDir: String?,
        stateDir: String?,
        legacyRoot: String?,
    ): String =
        trackedDownload("game-files-download") {
            take(
                nativeGameFilesDownloadLegacy(
                    appId?.encodeToByteArray(),
                    destDir?.encodeToByteArray(),
                    stateDir?.encodeToByteArray(),
                    legacyRoot?.encodeToByteArray(),
                ),
            )
        }

    /**
     * [gameFilesPlan] with build id and ABI expectations: `expectBuildIds` is the list of
     * build ids this host accepts (compared without regard to case; any one matching
     * passes), or null for none; `expectAbi` is the runtime ABI this host accepts
     * (compared exactly), or null for none.
     */
    fun gameFilesPlanExpecting(
        appId: String?,
        destDir: String?,
        stateDir: String?,
        expectBuildIds: List<String>? = null,
        expectAbi: String? = null,
    ): String =
        take(
            nativeGameFilesPlanExpecting(
                appId?.encodeToByteArray(),
                destDir?.encodeToByteArray(),
                stateDir?.encodeToByteArray(),
                jsonStringArray(expectBuildIds)?.encodeToByteArray(),
                expectAbi?.encodeToByteArray(),
            ),
        )

    /**
     * [gameFilesDownload] with build id and ABI expectations: `expectBuildIds` is the
     * list of build ids this host accepts (compared without regard to case; any one
     * matching passes), or null for none; `expectAbi` is the runtime ABI this host
     * accepts (compared exactly), or null for none.
     */
    fun gameFilesDownloadExpecting(
        appId: String?,
        destDir: String?,
        stateDir: String?,
        expectBuildIds: List<String>? = null,
        expectAbi: String? = null,
    ): String =
        trackedDownload("game-files-download") {
            take(
                nativeGameFilesDownloadExpecting(
                    appId?.encodeToByteArray(),
                    destDir?.encodeToByteArray(),
                    stateDir?.encodeToByteArray(),
                    jsonStringArray(expectBuildIds)?.encodeToByteArray(),
                    expectAbi?.encodeToByteArray(),
                ),
            )
        }

    /**
     * [gameFilesPlanLegacy] with build id and ABI expectations: `legacyRoot` names the
     * legacy folder, `expectBuildIds` is the list of build ids this host accepts (compared
     * without regard to case; any one matching passes), or null for none; `expectAbi`
     * is the runtime ABI this host accepts (compared exactly), or null for none.
     */
    fun gameFilesPlanLegacyExpecting(
        appId: String?,
        destDir: String?,
        stateDir: String?,
        legacyRoot: String?,
        expectBuildIds: List<String>? = null,
        expectAbi: String? = null,
    ): String =
        take(
            nativeGameFilesPlanLegacyExpecting(
                appId?.encodeToByteArray(),
                destDir?.encodeToByteArray(),
                stateDir?.encodeToByteArray(),
                legacyRoot?.encodeToByteArray(),
                jsonStringArray(expectBuildIds)?.encodeToByteArray(),
                expectAbi?.encodeToByteArray(),
            ),
        )

    /**
     * [gameFilesDownloadLegacy] with build id and ABI expectations: `legacyRoot` names
     * the legacy folder, `expectBuildIds` is the list of build ids this host accepts
     * (compared without regard to case; any one matching passes), or null for none;
     * `expectAbi` is the runtime ABI this host accepts (compared exactly), or null for
     * none.
     */
    fun gameFilesDownloadLegacyExpecting(
        appId: String?,
        destDir: String?,
        stateDir: String?,
        legacyRoot: String?,
        expectBuildIds: List<String>? = null,
        expectAbi: String? = null,
    ): String =
        trackedDownload("game-files-download") {
            take(
                nativeGameFilesDownloadLegacyExpecting(
                    appId?.encodeToByteArray(),
                    destDir?.encodeToByteArray(),
                    stateDir?.encodeToByteArray(),
                    legacyRoot?.encodeToByteArray(),
                    jsonStringArray(expectBuildIds)?.encodeToByteArray(),
                    expectAbi?.encodeToByteArray(),
                ),
            )
        }

    /**
     * [gameFilesDownload] with the game files installed read-only (since version 7): once the
     * download is complete the files the manifest names, and the folders that hold only them,
     * have no write permission. `legacyRoot`, `expectBuildIds` and `expectAbi` are those of
     * [gameFilesDownloadLegacyExpecting]; a null `legacyRoot` is the standard layout. Use it
     * for every download of an install that should stay read-only: a plain one keeps the lock
     * only once a read-only one has completed and only while the folder paths stay the same.
     * There is no unlock. A lock that cannot be set answers `io`, with the files already
     * installed. `include/save_relay.h` says what is never locked and how to remove a locked
     * install. Blocks: call it off the main thread.
     */
    fun gameFilesDownloadReadOnly(
        appId: String?,
        destDir: String?,
        stateDir: String?,
        legacyRoot: String? = null,
        expectBuildIds: List<String>? = null,
        expectAbi: String? = null,
    ): String =
        trackedDownload("game-files-download") {
            take(
                nativeGameFilesDownloadReadOnly(
                    appId?.encodeToByteArray(),
                    destDir?.encodeToByteArray(),
                    stateDir?.encodeToByteArray(),
                    legacyRoot?.encodeToByteArray(),
                    jsonStringArray(expectBuildIds)?.encodeToByteArray(),
                    expectAbi?.encodeToByteArray(),
                ),
            )
        }

    /**
     * The latest progress of the running or last download (`data` is null before any): `state`
     * (`running`, `complete`, `cancelled` or `error`), `app_id`, `files_done`, `files_total`,
     * `bytes_done`, `bytes_total`, `current`. Returns at once; poll about twice a second from a
     * thread other than the one running the download.
     */
    fun gameFilesProgress(): String = take(nativeGameFilesProgress())

    /**
     * Stops the running download after its current chunk is durable (its [gameFilesDownload]
     * call then returns `cancelled`); a later download continues. `data.running` says whether a
     * download was running. A cancel while none runs is not remembered for the next one: if you
     * cancel a download you have only just handed to another thread, keep your own flag and do
     * not start it, or cancel again once [gameFilesProgress] shows it running. Returns at once.
     */
    fun gameFilesCancel(): String = take(nativeGameFilesCancel())

    /**
     * Removes the checkpoints and `.part` files in [stateDir] (never the game folder). Answers
     * `busy` while a download runs. `data.cleaned` is false, and nothing was removed, while an
     * unfinished update is waiting for a game folder that is not there.
     */
    fun gameFilesCleanup(stateDir: String?): String =
        take(nativeGameFilesCleanup(stateDir?.encodeToByteArray()))

    /**
     * Compatibility (#324): downloads the files of an inline manifest, through the same engine
     * and with the same rules as [gameFilesDownload] (background thread, one download at a time
     * per process, resumable). [gameFilesCancel] stops it too (it returns with `complete` false); it reports no
     * progress. New code uses
     * [gameFilesDownload].
     */
    fun downloadGameFiles(manifestJson: String?, destDir: String?): String =
        trackedDownload("game-files") {
            take(
                nativeDownloadGameFiles(
                    manifestJson?.encodeToByteArray(),
                    destDir?.encodeToByteArray(),
                ),
            )
        }

    /** Compatibility (#324): what [destDir] holds of an inline manifest, read offline. */
    fun gameFilesStatus(manifestJson: String?, destDir: String?): String =
        take(
            nativeGameFilesStatus(
                manifestJson?.encodeToByteArray(),
                destDir?.encodeToByteArray(),
            ),
        )

    // Home-network hub (#532, #534, #535): discover a build computer over mDNS, pair once by
    // six-digit numeric comparison, and pull published game files into `destDir` staged under
    // `stateDir`, sharing the one-download-at-a-time game-files slot (`hubProgress` / `hubCancel`).
    // Adapted from iannitram/ACNH-Universal at d088071a0c69674ad3d38ca55c1cb2a9a44c6b2e (MIT; see
    // NOTICE): crates/runtime/src/hub_android.rs and runtime/src/hub_android.cpp.

    /**
     * The version of the home-network hub interface the loaded native library speaks (`1` when
     * built with the `hub` feature, `0` when built without it; compare with [HUB_VERSION]).
     */
    fun hubVersion(): Int = nativeHubVersion()

    /**
     * Discovers home-network hubs over mDNS serving [appId] for this platform, waiting up to
     * [timeoutMs] milliseconds (`"hub-find"` envelope). Acquires [multicastLock] before browsing
     * and releases it in `finally`; on Android, prefer the `SaveRelay.hubDiscover(context, appId,
     * timeoutMs)` extension in `HubMulticastLock.kt`, which holds a `WifiManager.MulticastLock`
     * automatically. When [timeoutMs] is `0`, validates [appId] and returns an empty `hubs` list
     * without starting mDNS. Call off the main thread.
     */
    fun hubDiscover(
        appId: String,
        timeoutMs: Int,
        multicastLock: MulticastLockProvider = MulticastLockProvider.NOOP,
    ): String =
        discoverWithMulticastLock(multicastLock) {
            take(nativeHubDiscover(appId.encodeToByteArray(), timeoutMs))
        }

    /**
     * Reads the remembered paired hub (`hub.json`) and paired peer names (`peers.json`) for [appId]
     * from local disk without running mDNS (`"hub-paired"` envelope: `app_id`, `hub_name`,
     * `hub_address`, `peers`).
     */
    fun hubPaired(appId: String): String = take(nativeHubPaired(appId.encodeToByteArray()))

    /**
     * Starts two-step six-digit numeric-comparison pairing with [hubName] at home-network
     * `<ip:port>` [address] for [appId] (`"hub-pair"` envelope with `data.digits`). Ends any
     * unanswered previous pairing attempt as Back first; complete with [hubPairFinish]. Call off
     * the main thread.
     */
    fun hubPairStart(
        appId: String,
        address: String,
        hubName: String,
    ): String =
        take(
            nativeHubPairStart(
                appId.encodeToByteArray(),
                address.encodeToByteArray(),
                hubName.encodeToByteArray(),
            ),
        )

    /**
     * Finishes the pairing attempt started by [hubPairStart] (`"hub-pair"` envelope): `true`
     * confirms Codes match and stores the pairing key in [SaveRelayHost.credentialSet] plus
     * `peers.json` and `hub.json`; `false` declines as Back without storing anything. Call off the
     * main thread.
     */
    fun hubPairFinish(accept: Boolean): String = take(nativeHubPairFinish(if (accept) 1 else 0))

    /**
     * Pulls the published game-files build for [appId] from a paired home-network hub into
     * [destDir], staging resumably under [stateDir] (`"hub-pull"` envelope). [address] may be
     * `null` or `""` to resolve the paired hub automatically (acquiring [multicastLock] so live
     * mDNS discovery receives multicast replies on Android; prefer the
     * `SaveRelay.hubPull(context, appId, address, destDir, stateDir)` extension in
     * `HubMulticastLock.kt`), or an explicit `"<ip>:<port>"` (which skips [multicastLock]).
     * Shares the one-download-at-a-time game-files slot: poll [hubProgress] (or
     * [gameFilesProgress]) and cancel with [hubCancel] (or [gameFilesCancel]) from another thread.
     */
    fun hubPull(
        appId: String,
        address: String?,
        destDir: String,
        stateDir: String,
        multicastLock: MulticastLockProvider = MulticastLockProvider.NOOP,
    ): String =
        trackedDownload("hub-pull") {
            pullWithMulticastLock(address, multicastLock) {
                take(
                    nativeHubPull(
                        appId.encodeToByteArray(),
                        address?.encodeToByteArray(),
                        destDir.encodeToByteArray(),
                        stateDir.encodeToByteArray(),
                    ),
                )
            }
        }

    /**
     * Latest progress of the running or last hub pull (delegates to [gameFilesProgress], since
     * [hubPull] shares the game-files download slot).
     */
    fun hubProgress(): String = gameFilesProgress()

    /**
     * Requests cancellation of an in-flight hub pull after the current chunk is durable (delegates
     * to [gameFilesCancel], since [hubPull] shares the game-files download slot).
     */
    fun hubCancel(): String = gameFilesCancel()

    /**
     * Cancels a running download, waits until its call has returned (it is cancelled first, so
     * that is after the current chunk plus, at worst, a retry wait) and then releases the native
     * host. Because it returns only after the host is released, a new [SaveRelay] created right
     * afterwards is accepted. It can therefore block: call it off the main thread whenever a
     * download may be running. Without a running download it returns at once. Idempotent.
     */
    override fun close() {
        synchronized(lifecycle) {
            if (closeRequested) return
            closeRequested = true
            // A cancel that arrives before the download call has claimed the library's run slot
            // is not remembered, so keep asking until the call has returned.
            while (activeDownloads > 0) {
                take(nativeGameFilesCancel())
                lifecycle.wait(CANCEL_REPEAT_MS)
            }
        }
        releaseHost()
    }

    /** Runs a download call, counting it so [close] cannot release the host under it. */
    private fun trackedDownload(command: String, call: () -> String): String {
        synchronized(lifecycle) {
            if (closeRequested) {
                val cls = if (command.startsWith("game-files")) "\"class\":\"fatal\"," else ""
                return "{\"ok\":false,\"command\":\"$command\",\"error\":{$cls" +
                    "\"code\":\"usage\",\"message\":\"SaveRelay is closed\"}}"
            }
            activeDownloads++
        }
        try {
            return call()
        } finally {
            synchronized(lifecycle) {
                activeDownloads--
                lifecycle.notifyAll()
            }
        }
    }

    private fun releaseHost() {
        synchronized(registry) {
            if (current === this) {
                current = null
                nativeShutdown()
            }
        }
    }

    private fun take(pointer: Long): String {
        if (pointer == 0L) return ""
        return try {
            nativeRead(pointer).decodeToString()
        } finally {
            nativeFree(pointer)
        }
    }

    private external fun nativeInit(
        home: ByteArray,
        data: ByteArray,
        config: ByteArray,
        documents: ByteArray?,
        host: JniHostBridge,
    ): Long

    private external fun nativeRead(pointer: Long): ByteArray

    private external fun nativeFree(pointer: Long)

    private external fun nativeShutdown()

    private external fun nativePull(
        manifestJson: ByteArray?,
        savesDir: ByteArray?,
        resolve: ByteArray?,
    ): Long

    private external fun nativePush(
        manifestJson: ByteArray?,
        savesDir: ByteArray?,
        resolve: ByteArray?,
    ): Long

    private external fun nativeCheckpoint(
        manifestJson: ByteArray?,
        savesDir: ByteArray?,
        resolve: ByteArray?,
    ): Long

    private external fun nativeRemark(game: ByteArray?): Long

    private external fun nativePushBounded(
        manifestJson: ByteArray?,
        savesDir: ByteArray?,
        resolve: ByteArray?,
        timeoutMs: Int,
    ): Long

    private external fun nativeStatus(manifestJson: ByteArray?, savesDir: ByteArray?): Long

    private external fun nativePullAnyway(
        manifestJson: ByteArray?,
        savesDir: ByteArray?,
        resolve: ByteArray?,
    ): Long

    private external fun nativeResolveConflict(reportJson: ByteArray?): Long

    private external fun nativeHistory(game: ByteArray?): Long

    private external fun nativeRestore(
        manifestJson: ByteArray?,
        savesDir: ByteArray?,
        entry: ByteArray?,
    ): Long

    private external fun nativeWhereOpen(): Long

    private external fun nativeSignOut(): Long

    private external fun nativeSyncOff(): Long

    private external fun nativeAccountStatus(): Long

    private external fun nativeMirrorStatus(): Long

    private external fun nativeMirrorSync(): Long

    private external fun nativeMirrorOff(): Long

    private external fun nativeSetup(
        server: ByteArray?,
        user: ByteArray?,
        password: ByteArray?,
        device: ByteArray?,
        root: ByteArray?,
    ): Long

    private external fun nativeSignInStart(
        service: ByteArray?,
        redirectUri: ByteArray?,
        device: ByteArray?,
        root: ByteArray?,
    ): Long

    private external fun nativeSignInFinish(redirectUrl: ByteArray?): Long

    private external fun nativeMirrorSignInStart(
        service: ByteArray?,
        redirectUri: ByteArray?,
        device: ByteArray?,
        root: ByteArray?,
    ): Long

    private external fun nativeMirrorSignInFinish(redirectUrl: ByteArray?): Long

    private external fun nativeGameFilesPlan(
        appId: ByteArray?,
        destDir: ByteArray?,
        stateDir: ByteArray?,
    ): Long

    private external fun nativeGameFilesDownload(
        appId: ByteArray?,
        destDir: ByteArray?,
        stateDir: ByteArray?,
    ): Long

    private external fun nativeGameFilesInstalled(
        appId: ByteArray?,
        destDir: ByteArray?,
        stateDir: ByteArray?,
    ): Long

    private external fun nativeGameFilesPublishExternal(
        appId: ByteArray?,
        destDir: ByteArray?,
        stateDir: ByteArray?,
        manifestJson: ByteArray?,
        path: ByteArray?,
        downloadedFile: ByteArray?,
    ): Long

    private external fun nativeGameFilesInstalledWithVerify(
        appId: ByteArray?,
        destDir: ByteArray?,
        stateDir: ByteArray?,
        verify: Boolean,
    ): Long

    private external fun nativeGameFilesPlanLegacy(
        appId: ByteArray?,
        destDir: ByteArray?,
        stateDir: ByteArray?,
        legacyRoot: ByteArray?,
    ): Long

    private external fun nativeGameFilesDownloadLegacy(
        appId: ByteArray?,
        destDir: ByteArray?,
        stateDir: ByteArray?,
        legacyRoot: ByteArray?,
    ): Long

    private external fun nativeGameFilesPlanExpecting(
        appId: ByteArray?,
        destDir: ByteArray?,
        stateDir: ByteArray?,
        expectBuildIds: ByteArray?,
        expectAbi: ByteArray?,
    ): Long

    private external fun nativeGameFilesDownloadExpecting(
        appId: ByteArray?,
        destDir: ByteArray?,
        stateDir: ByteArray?,
        expectBuildIds: ByteArray?,
        expectAbi: ByteArray?,
    ): Long

    private external fun nativeGameFilesPlanLegacyExpecting(
        appId: ByteArray?,
        destDir: ByteArray?,
        stateDir: ByteArray?,
        legacyRoot: ByteArray?,
        expectBuildIds: ByteArray?,
        expectAbi: ByteArray?,
    ): Long

    private external fun nativeGameFilesDownloadLegacyExpecting(
        appId: ByteArray?,
        destDir: ByteArray?,
        stateDir: ByteArray?,
        legacyRoot: ByteArray?,
        expectBuildIds: ByteArray?,
        expectAbi: ByteArray?,
    ): Long

    private external fun nativeGameFilesDownloadReadOnly(
        appId: ByteArray?,
        destDir: ByteArray?,
        stateDir: ByteArray?,
        legacyRoot: ByteArray?,
        expectBuildIds: ByteArray?,
        expectAbi: ByteArray?,
    ): Long

    private external fun nativeGameFilesProgress(): Long

    private external fun nativeGameFilesCancel(): Long

    private external fun nativeGameFilesCleanup(stateDir: ByteArray?): Long

    private external fun nativeGameFilesVersion(): Int

    private external fun nativeGameFilesList(): Long

    private external fun nativeDownloadGameFiles(manifestJson: ByteArray?, destDir: ByteArray?): Long

    private external fun nativeGameFilesStatus(manifestJson: ByteArray?, destDir: ByteArray?): Long

    /** Native JNI bridge to `save_relay_hub_version`. */
    private external fun nativeHubVersion(): Int

    /** Native JNI bridge to `save_relay_hub_discover`. */
    private external fun nativeHubDiscover(appId: ByteArray?, timeoutMs: Int): Long

    /** Native JNI bridge to `save_relay_hub_paired`. */
    private external fun nativeHubPaired(appId: ByteArray?): Long

    /** Native JNI bridge to `save_relay_hub_pair_start`. */
    private external fun nativeHubPairStart(
        appId: ByteArray?,
        address: ByteArray?,
        hubName: ByteArray?,
    ): Long

    /** Native JNI bridge to `save_relay_hub_pair_finish`. */
    private external fun nativeHubPairFinish(accept: Int): Long

    /** Native JNI bridge to `save_relay_hub_pull`. */
    private external fun nativeHubPull(
        appId: ByteArray?,
        address: ByteArray?,
        destDir: ByteArray?,
        stateDir: ByteArray?,
    ): Long

    companion object {
        /** The whole-interface version this wrapper was written against (`save_relay_interface_version`). */
        const val INTERFACE_VERSION = 1

        /** The game-file interface version this wrapper was written against (`save_relay_game_files_version`). */
        const val GAME_FILES_VERSION = 7

        /** The home-network hub interface version this wrapper was written against (`save_relay_hub_version`). */
        const val HUB_VERSION: Int = 1

        /** The wait [pushBounded] uses by default: what a destroyed activity can spare. */
        const val FINAL_PUSH_TIMEOUT_MS = 3000

        /**
         * Selects the native library name loaded on first use (by default
         * [SaveRelayLibrary.DEFAULT_NAME], `"save_relay"`). Call before the first [SaveRelay] is
         * created or [interfaceVersion] is called; for a game that links save-relay's JNI glue
         * into its own native library (never also ship `libsave_relay.so`: two copies hold two
         * hosts).
         */
        @JvmStatic
        fun useLibrary(name: String) = SaveRelayLibrary.useLibrary(name)

        /**
         * The version of the whole C interface (save sync and game files) the loaded native library
         * speaks; compare it with [INTERFACE_VERSION] at start-up, before creating a [SaveRelay],
         * and refuse a library that answers something else.
         */
        @JvmStatic
        fun interfaceVersion(): Int {
            SaveRelayLibrary.ensureLoaded()
            return nativeInterfaceVersion()
        }

        @JvmStatic
        private external fun nativeInterfaceVersion(): Int

        /**
         * The `error.code` of a game-files answer when the service answers but this network blocks
         * the host that serves the file bytes (class `fatal`; `error.message` ends with the host
         * name). A device that is only offline gets `server_unreachable` (class `retryable`).
         */
        const val ERROR_DOWNLOAD_HOST_BLOCKED = "download_host_blocked"

        /**
         * The `error.code` when another sync holds this game's lock past the 10-second wait, or
         * another game-file download runs (`class` is `retryable`; retry after a short wait).
         */
        const val ERROR_BUSY = "busy"

        /**
         * The `error.code` of a game-files answer when the manifest's `build_id` or
         * `nx_game_abi` is not one the caller expects (class "fatal").
         */
        const val ERROR_INCOMPATIBLE_GAME_FILES = "incompatible_game_files"

        /** How often [close] repeats its cancel while it waits for a download to return. */
        private const val CANCEL_REPEAT_MS = 200L

        private val registry = Any()
        private var current: SaveRelay? = null
    }
}

/**
 * UTF-8 byte-array adapter between `save_relay_jni.c` and [SaveRelayHost] (#779), so JNI callbacks
 * never go through Modified UTF-8 (`NewStringUTF`) and secret/header arrays are zeroed after use.
 */
internal class JniHostBridge(private val host: SaveRelayHost) {
    fun credentialGet(account: ByteArray): ByteArray? =
        host.credentialGet(account.decodeToString())

    fun credentialSet(account: ByteArray, secret: ByteArray): Boolean =
        try {
            host.credentialSet(account.decodeToString(), secret.decodeToString())
        } finally {
            secret.fill(0)
        }

    fun credentialDelete(account: ByteArray): Boolean =
        host.credentialDelete(account.decodeToString())

    fun http(
        method: ByteArray,
        url: ByteArray,
        headers: ByteArray?,
        body: ByteArray,
        maxResponseBytes: Long,
    ): ByteArray? =
        try {
            host.http(
                method.decodeToString(),
                url.decodeToString(),
                headers?.decodeToString(),
                body,
                maxResponseBytes,
            )
        } finally {
            headers?.fill(0)
        }
}

private const val HEX_DIGITS = "0123456789abcdef"

/** The `expect_build_ids` argument of the `_expecting` externals: a JSON array of the
 * build ids, or null when there are none. */
internal fun jsonStringArray(items: List<String>?): String? {
    if (items == null || items.isEmpty()) return null
    return items.joinToString(prefix = "[", separator = ",", postfix = "]") { jsonString(it) }
}

private fun jsonString(value: String): String {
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
                    out.append(HEX_DIGITS[(ch.code shr 4) and 0xF])
                    out.append(HEX_DIGITS[ch.code and 0xF])
                } else {
                    out.append(ch)
                }
        }
    }
    out.append('"')
    return out.toString()
}

/**
 * Releasable handle for a Wi-Fi multicast lock held across a single [SaveRelay.hubDiscover] call
 * (#535). Kept free of `android.*` types so JVM tests compile and run without `android.jar`.
 */
fun interface HubMulticastLock {
    /** Releases the held multicast lock once mDNS browsing finishes. */
    fun release()
}

/**
 * Seam supplying a [HubMulticastLock] around [SaveRelay.hubDiscover] (#535). On Android,
 * `HubMulticastLock.kt` supplies `WifiManager.MulticastLock`; JVM tests inject a recording fake.
 */
fun interface MulticastLockProvider {
    /** Acquires a multicast lock for mDNS discovery, or returns `null` if unavailable or denied. */
    fun acquire(): HubMulticastLock?

    companion object {
        /** No-op provider used when the caller manages multicast state externally or on the JVM. */
        val NOOP: MulticastLockProvider = MulticastLockProvider { null }
    }
}

/**
 * Minimal platform adapter over a Wi-Fi multicast lock (`WifiManager.MulticastLock` on Android),
 * allowing [multicastLockProvider] to be verified in pure-JVM tests without `android.jar` (#535).
 */
internal interface RawMulticastLock {
    /** Configures whether the lock is reference-counted (save-relay uses `false`). */
    fun setReferenceCounted(refCounted: Boolean)

    /** Requests multicast packet delivery from the Wi-Fi stack. */
    fun acquire()

    /** Whether the lock is currently held. */
    val isHeld: Boolean

    /** Releases multicast packet delivery back to the Wi-Fi stack. */
    fun release()
}

/**
 * Builds a [MulticastLockProvider] over [factory]: disables reference counting, calls
 * [RawMulticastLock.acquire], returns `null` without throwing if Wi-Fi is absent or
 * `CHANGE_WIFI_MULTICAST_STATE` is denied, and releases the lock only while held (#535).
 */
internal fun multicastLockProvider(factory: () -> RawMulticastLock?): MulticastLockProvider =
    MulticastLockProvider {
        val raw =
            try {
                factory()
            } catch (_: Throwable) {
                null
            } ?: return@MulticastLockProvider null
        try {
            raw.setReferenceCounted(false)
            raw.acquire()
            HubMulticastLock {
                if (raw.isHeld) {
                    raw.release()
                }
            }
        } catch (_: Throwable) {
            null
        }
    }

/**
 * Acquires a [HubMulticastLock] from [provider] before invoking [discover] and guarantees its
 * release in `finally` even when [discover] throws (#535). Lock acquire/release exceptions never
 * abort [discover] or mask its return value.
 */
internal fun <T> discoverWithMulticastLock(
    provider: MulticastLockProvider,
    discover: () -> T,
): T {
    val lock =
        try {
            provider.acquire()
        } catch (_: Throwable) {
            null
        }
    return try {
        discover()
    } finally {
        if (lock != null) {
            try {
                lock.release()
            } catch (_: Throwable) {
                // Best-effort release: never mask the discovery answer or failure.
            }
        }
    }
}

/**
 * Runs [pull] under [discoverWithMulticastLock] only when [address] is `null` or blank (so live
 * `hub::find_paired` mDNS discovery receives multicast packets on Android), and runs [pull]
 * directly without acquiring a multicast lock when an explicit `<ip:port>` [address] is given.
 */
internal fun <T> pullWithMulticastLock(
    address: String?,
    provider: MulticastLockProvider,
    pull: () -> T,
): T =
    if (address.isNullOrBlank()) {
        discoverWithMulticastLock(provider, pull)
    } else {
        pull()
    }
