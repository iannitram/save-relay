/*
 * SPDX-License-Identifier: MIT
 *
 * The Java twin of save-relay's Kotlin wrapper (SaveRelay.kt), for apps built without Kotlin:
 * the same natives, threading, close-waits-for-download rule and answers. Adapted from
 * iannitram/ACNH-Universal android/java/org/saverelay/SaveRelay.java at
 * d088071a0c69674ad3d38ca55c1cb2a9a44c6b2e (MIT; see NOTICE); that copy passes Java strings,
 * while these natives pass UTF-8 bytes as save-relay's JNI shim now does (#779).
 */
package org.saverelay;

import java.nio.charset.StandardCharsets;
import java.util.Arrays;
import java.util.List;
import java.util.Objects;

/**
 * save-relay for Android. Create one instance for the process and keep it: the native library
 * holds one host (credentials and network) at a time, and the newest successfully initialised
 * instance owns it.
 *
 * <p>Threading: every method may block on the network, disk, or a game lock, so call all of them
 * off the main thread. Save-sync calls for one game serialize through a per-game lock (a second
 * call waits up to 10 seconds, then answers {@link #ERROR_BUSY}); calls for different games may
 * run at once. The game-file methods are meant to be used from several threads at once: run
 * {@link #gameFilesDownload} on one background thread and call {@link #gameFilesProgress} and
 * {@link #gameFilesCancel} from others; they return at once. One download runs at a time per
 * process. See {@code include/save_relay.h} for the full contract (version 1).
 *
 * <p>Java has no default arguments: pass {@code null} where the Kotlin wrapper has a default.
 */
public final class SaveRelay implements AutoCloseable {
    /** The whole-interface version this wrapper was written against. */
    public static final int INTERFACE_VERSION = 1;

    /** The game-file interface version this wrapper was written against. */
    public static final int GAME_FILES_VERSION = 7;

    /** The home-network hub interface version this wrapper was written against. */
    public static final int HUB_VERSION = 1;

    /** The usual bound of {@link #pushBounded}: what a destroyed activity can spare. */
    public static final int FINAL_PUSH_TIMEOUT_MS = 3000;

    /**
     * The {@code error.code} of a game-files answer when the service answers but this network
     * blocks the host that serves the file bytes (class {@code fatal}). A device that is only
     * offline gets {@code server_unreachable} (class {@code retryable}).
     */
    public static final String ERROR_DOWNLOAD_HOST_BLOCKED = "download_host_blocked";

    /** The {@code error.code} when a game lock or the download slot is taken: retry later. */
    public static final String ERROR_BUSY = "busy";

    /** The {@code error.code} when a manifest's build id or ABI is not one the caller expects. */
    public static final String ERROR_INCOMPATIBLE_GAME_FILES = "incompatible_game_files";

    /** How often {@link #close} repeats its cancel while it waits for a download. */
    private static final long CANCEL_REPEAT_MS = 200L;

    private static final Object REGISTRY = new Object();
    private static SaveRelay current;

    /** The answer of the native init (an envelope). */
    public final String initialized;

    /**
     * Whether the library accepted this instance's host. A refused instance ({@code busy},
     * because a download was running) is not connected: create it again once the download has
     * returned.
     */
    public final boolean isReady;

    private final Object lifecycle = new Object();
    private int activeDownloads;
    private boolean closeRequested;

    /** {@code documents} may be null; every other argument is required. */
    public SaveRelay(
            String home, String data, String config, String documents, SaveRelayHost host) {
        Objects.requireNonNull(home, "home");
        Objects.requireNonNull(data, "data");
        Objects.requireNonNull(config, "config");
        Objects.requireNonNull(host, "host");
        SaveRelayLibrary.ensureLoaded();
        // The library and this class change the current host under one lock, so several
        // instances created at once agree with the library on which one is current.
        synchronized (REGISTRY) {
            initialized = take(
                    nativeInit(
                            utf8(home),
                            utf8(data),
                            utf8(config),
                            utf8(documents),
                            new JniHostBridge(host)));
            isReady = initialized.contains("\"ok\":true");
            // Only an instance the library accepted owns the host: a refused one must never
            // tear down the running download's host.
            if (isReady) {
                current = this;
            }
        }
    }

    /** {@link #initialized}, under the name Java callers of the Kotlin class use. */
    public String getInitialized() {
        return initialized;
    }

    /** {@link #isReady}, under the name Java callers of the Kotlin class use. */
    public boolean isReady() {
        return isReady;
    }

    /**
     * Selects the native library loaded on first use (by default
     * {@link SaveRelayLibrary#DEFAULT_NAME}). Call before the first {@link SaveRelay} is created
     * or {@link #interfaceVersion} is called; for a game that links save-relay's JNI glue into
     * its own native library (never also ship {@code libsave_relay.so}: two copies hold two
     * hosts).
     */
    public static void useLibrary(String name) {
        SaveRelayLibrary.useLibrary(name);
    }

    /**
     * The version of the whole C interface the loaded library speaks; compare it with
     * {@link #INTERFACE_VERSION} at start-up and refuse a library that answers something else.
     */
    public static int interfaceVersion() {
        SaveRelayLibrary.ensureLoaded();
        return nativeInterfaceVersion();
    }

    /** Brings the server's saves down: the {@code pull} envelope. */
    public String pull(String manifestJson, String savesDir, String resolve) {
        return take(nativePull(utf8(manifestJson), utf8(savesDir), utf8(resolve)));
    }

    /** Sends this device's saves up: the {@code push} envelope. */
    public String push(String manifestJson, String savesDir, String resolve) {
        return take(nativePush(utf8(manifestJson), utf8(savesDir), utf8(resolve)));
    }

    /**
     * A checkpoint push, for when the app goes to the background and the game goes on: the saves go
     * up as {@link #push} sends them, but this device keeps its open-elsewhere mark and its play
     * session. Call {@link #push} when the game really quits: only it clears the mark. The envelope
     * is {@code push}'s.
     */
    public String checkpoint(String manifestJson, String savesDir, String resolve) {
        return take(nativeCheckpoint(utf8(manifestJson), utf8(savesDir), utf8(resolve)));
    }

    /**
     * Retries this device's open-elsewhere mark when a checkpoint could not write it back (#504).
     * Call it on resume, before {@link #pull}, with the game id. When {@link #status}'s
     * {@code data.mark_waiting} is false it does nothing and touches no server. The {@code remark}
     * envelope's {@code data.outcome} is {@code nothing_to_do}, {@code kept}, {@code elsewhere} or
     * {@code moved_on}; a failed write or an unreachable server keeps the flag for the next try.
     */
    public String remark(String game) {
        return take(nativeRemark(utf8(game)));
    }

    /**
     * The final push of an activity that is being destroyed: {@link #push} on a worker, waited for
     * at most {@code timeoutMs} (more than 0; pass
     * {@link #FINAL_PUSH_TIMEOUT_MS} for the usual bound),
     * so the caller never hangs. Returns a {@code push} envelope ({@code ok: true}) with
     * {@code data.state}: {@code done} (finished within the bound; {@code data} also carries the
     * normal report), {@code late} (still running; it keeps going while the process lives, and
     * {@code push_waiting} in {@link #status} stays raised until it finishes so the next
     * {@link #pull} sends the saves
     * first) or {@code taken} (another final push is already running).
     * Inner failures within the bound and invalid arguments return the {@code push} error envelope.
     * See {@code docs/android.md}.
     */
    public String pushBounded(String manifestJson, String savesDir, String resolve, int timeoutMs) {
        return take(
                nativePushBounded(
                        utf8(manifestJson),
                        utf8(savesDir),
                        utf8(resolve),
                        timeoutMs));
    }

    /** Where this device and the server stand: the {@code status} envelope. */
    public String status(String manifestJson, String savesDir) {
        return take(nativeStatus(utf8(manifestJson), utf8(savesDir)));
    }

    /**
     * Play anyway: {@code pull --anyway}, after {@link #pull} answered {@code held} (another device
     * has the game open; {@code data.held} names it). The saves come down past that device's
     * open-elsewhere mark and this device writes its own. The envelope is {@code pull}'s.
     */
    public String pullAnyway(String manifestJson, String savesDir, String resolve) {
        return take(nativePullAnyway(utf8(manifestJson), utf8(savesDir), utf8(resolve)));
    }

    /**
     * Which copy a conflict resolves to, by the shared rule: the {@code resolve-conflict} envelope.
     * {@code reportJson} is the {@code data} of a pull, push or checkpoint report; the answer's
     * {@code data} is {@code keep-server}, {@code keep-local} or null (ask the player). No network.
     */
    public String resolveConflict(String reportJson) {
        return take(nativeResolveConflict(utf8(reportJson)));
    }

    /** The server's history of {@code game} (a manifest id), newest first: {@code history}. */
    public String history(String game) {
        return take(nativeHistory(utf8(game)));
    }

    /**
     * Brings back the history entry {@code entry} into {@code savesDir} as the newest revision: the
     * {@code restore} envelope. Unsynced local changes are kept first as an entry
     * ({@code data.backup}).
     */
    public String restore(String manifestJson, String savesDir, String entry) {
        return take(nativeRestore(utf8(manifestJson), utf8(savesDir), utf8(entry)));
    }

    /** Every game this device remembers, who has it open and the server's side: {@code where}. */
    public String whereOpen() {
        return take(nativeWhereOpen());
    }

    /**
     * Signs this device out ({@code sign-out}): every credential of the setup goes through
     * {@link SaveRelayHost#credentialDelete}, then the setup is forgotten. Saves stay.
     */
    public String signOut() {
        return take(nativeSignOut());
    }

    /**
     * Turns save sync off ({@code sync-off}): the sync setup is forgotten, but a game-files setup
     * record keeps game-file installs working. Save-sync calls answer {@code not_set_up}.
     */
    public String syncOff() {
        return take(nativeSyncOff());
    }

    /**
     * Whether this device is set up, for which service and account ({@code status} with no game).
     * Reads no credential and no network.
     */
    public String accountStatus() {
        return take(nativeAccountStatus());
    }

    /**
     * The two-cloud status ({@code mirror status}): for each game this machine knows, what the two
     * clouds hold and the verdict, plus {@code data.primary}, {@code data.secondary} and
     * {@code data.pending}. Read-only. Answers error code {@code usage} when no second cloud is set
     * up. Blocks on two clouds: call it off the main thread.
     */
    public String mirrorStatus() {
        return take(nativeMirrorStatus());
    }

    /**
     * Catches up a second cloud that is behind ({@code mirror sync}): {@code data.synced} names the
     * games left level,
     * {@code data.pending} the ones still behind. Call it after the app returns to
     * the foreground. Answers {@code usage} when no second cloud is set up. Blocks on two clouds.
     */
    public String mirrorSync() {
        return take(nativeMirrorSync());
    }

    /**
     * Turns the second cloud off ({@code sign-out --mirror}): its refresh token goes through
     * {@link SaveRelayHost#credentialDelete} and {@code mirror.json} is forgotten; the primary and
     * the saves stay. Blocks on the network: call it off the main thread.
     */
    public String mirrorOff() {
        return take(nativeMirrorOff());
    }

    /**
     * Sets up a WebDAV (Nextcloud) account. The password's byte copy is zeroed after the call; the
     * {@code String} itself cannot be. {@code device} and {@code root} may be null.
     */
    public String setup(
            String server, String user, String password, String device, String root) {
        byte[] passwordBytes = utf8(password);
        try {
            return take(
                    nativeSetup(
                            utf8(server),
                            utf8(user),
                            passwordBytes,
                            utf8(device),
                            utf8(root)));
        } finally {
            wipe(passwordBytes);
        }
    }

    /**
     * Starts a browser sign-in (OAuth) for {@code service}; {@code device} and {@code root} may be
     * null.
     */
    public String signInStart(String service, String redirectUri, String device, String root) {
        return take(nativeSignInStart(utf8(service), utf8(redirectUri), utf8(device), utf8(root)));
    }

    /**
     * Completes browser OAuth using the redirect URL returned to the app.
     *
     * <p>On Android 15+, reply to the loopback redirect and bring the app back to the foreground
     * before calling this method. On {@code server_unreachable} or {@code server_error},
     * save-relay keeps the pending sign-in so the caller can retry. See {@code docs/android.md}.
     */
    public String signInFinish(String redirectUrl) {
        byte[] redirectBytes = utf8(redirectUrl);
        try {
            return take(nativeSignInFinish(redirectBytes));
        } finally {
            wipe(redirectBytes);
        }
    }

    /**
     * Starts the second cloud's sign-in ({@code setup --mirror}): sign in to the primary first. The
     * service must differ from the primary's (otherwise {@code usage}). {@code device} and
     * {@code root} may be null. Call it off the main thread. See {@code docs/android.md}, "Two
     * clouds".
     */
    public String mirrorSignInStart(
            String service, String redirectUri, String device, String root) {
        return take(
                nativeMirrorSignInStart(
                        utf8(service),
                        utf8(redirectUri),
                        utf8(device),
                        utf8(root)));
    }

    /**
     * Completes the second cloud's browser sign-in. Writes {@code mirror.json}: the primary is not
     * touched. Return to the app first, as for {@link #signInFinish}. Call it off the main thread.
     */
    public String mirrorSignInFinish(String redirectUrl) {
        byte[] redirectBytes = utf8(redirectUrl);
        try {
            return take(nativeMirrorSignInFinish(redirectBytes));
        } finally {
            wipe(redirectBytes);
        }
    }

    // Game files: resumable downloads (docs/assets.md). destDir is where an app's files go and
    // stateDir where the library keeps its checkpoints and .part files: app-private, on the same
    // file system, neither inside the other, and neither inside a saves folder. Every answer is
    // the usual JSON envelope; an error also carries error.class. Pause is cancel: the next
    // download call continues from the checkpoint, and only cleanup discards it. One download
    // runs at a time per process; a second answers "busy". include/save_relay.h is the
    // reference.

    /**
     * The game-file interface version the loaded library speaks; see {@link #GAME_FILES_VERSION}.
     */
    public int gameFilesVersion() {
        return nativeGameFilesVersion();
    }

    /**
     * What is published for this system, on the service and the second cloud: {@code
     * game-files-list}. Makes network requests, so call it off the main thread.
     */
    public String gameFilesList() {
        return take(nativeGameFilesList());
    }

    /**
     * What a download would do, from file sizes only (nothing is written). Makes one network
     * request: call it off the main thread.
     */
    public String gameFilesPlan(String appId, String destDir, String stateDir) {
        return take(nativeGameFilesPlan(utf8(appId), utf8(destDir), utf8(stateDir)));
    }

    /**
     * Downloads or resumes everything missing. Blocks until it finishes, fails or is cancelled
     * (minutes to hours): run it on a background thread (a foreground service for gigabytes) and
     * poll {@link #gameFilesProgress} from another. A second call while one runs answers
     * {@code busy} (class {@code retryable}). A cancel stops it after the current chunk is durable
     * and the answer's {@code data.state} is {@code cancelled}; call it again and it continues.
     *
     * <p>The host's {@link SaveRelayHost#http} must send the request's {@code Range} and
     * {@code If-Match} headers, return the 206 answer with its {@code Content-Range}, {@code ETag}
     * and {@code Dropbox-API-Result} headers unchanged, use {@code Accept-Encoding: identity} and
     * {@code Content-Type: application/octet-stream}, and stop reading after
     * {@code maxResponseBytes + 1} bytes, returning them. A blocked download host is code
     * {@link #ERROR_DOWNLOAD_HOST_BLOCKED} (class {@code fatal}).
     *
     * <p>{@link #close} while this runs cancels it and releases the host only after it has
     * returned.
     */
    public String gameFilesDownload(
            final String appId,
            final String destDir,
            final String stateDir) {
        return trackedDownload("game-files-download", new DownloadCall() {
            @Override
            public String run() {
                return take(
                        nativeGameFilesDownload(
                                utf8(appId),
                                utf8(destDir),
                                utf8(stateDir)));
            }
        });
    }

    /**
     * Verifies one file the app downloaded itself and takes it into the install (since game-files
     * version 6): the entry {@code path} of {@code manifestJson}, with its bytes at
     * {@code downloadedFile} (an absolute path outside the game, state and saves folders). On ok
     * the library owns the file and it is gone from that path;
     * on an error it is still there, unless it
     * had already reached the game folder or an update that had begun its commit. While
     * {@code data.ready} is false, {@code data.missing} names the first manifest file still to hand
     * over. Blocks while it hashes: call it off the main thread.
     */
    public String gameFilesPublishExternal(
            String appId,
            String destDir,
            String stateDir,
            String manifestJson,
            String path,
            String downloadedFile) {
        return take(
                nativeGameFilesPublishExternal(
                        utf8(appId),
                        utf8(destDir),
                        utf8(stateDir),
                        utf8(manifestJson),
                        utf8(path),
                        utf8(downloadedFile)));
    }

    /**
     * Whether {@code appId} is installed. Offline, sizes only; it takes the state lock, so it may
     * block while it finishes an interrupted update.
     */
    public String gameFilesInstalled(String appId, String destDir, String stateDir) {
        return take(nativeGameFilesInstalled(utf8(appId), utf8(destDir), utf8(stateDir)));
    }

    /**
     * {@link #gameFilesInstalled} with an explicit {@code verify} flag: when true, every recorded
     * file is also hashed against the install record.
     */
    public String gameFilesInstalledWithVerify(
            String appId,
            String destDir,
            String stateDir,
            boolean verify) {
        return take(
                nativeGameFilesInstalledWithVerify(
                        utf8(appId),
                        utf8(destDir),
                        utf8(stateDir),
                        verify));
    }

    /**
     * {@link #gameFilesPlan} for an app whose files sit in a legacy folder ({@code legacyRoot}): a
     * plain relative path from the app's own code, never from a manifest. Read in place.
     */
    public String gameFilesPlanLegacy(
            String appId,
            String destDir,
            String stateDir,
            String legacyRoot) {
        return take(
                nativeGameFilesPlanLegacy(
                        utf8(appId),
                        utf8(destDir),
                        utf8(stateDir),
                        utf8(legacyRoot)));
    }

    /**
     * {@link #gameFilesDownload} for a legacy folder, with the same rules. A partial legacy folder
     * installs the files that are there and ends in {@code not_yet_uploaded}.
     */
    public String gameFilesDownloadLegacy(
            final String appId,
            final String destDir,
            final String stateDir,
            final String legacyRoot) {
        return trackedDownload("game-files-download", new DownloadCall() {
            @Override
            public String run() {
                return take(
                        nativeGameFilesDownloadLegacy(
                                utf8(appId),
                                utf8(destDir),
                                utf8(stateDir),
                                utf8(legacyRoot)));
            }
        });
    }

    /**
     * {@link #gameFilesPlan} with build id and ABI expectations: {@code expectBuildIds} lists the
     * build ids this host accepts (without regard to case), or null for none; {@code expectAbi} the
     * runtime ABI it accepts, or null.
     */
    public String gameFilesPlanExpecting(
            String appId,
            String destDir,
            String stateDir,
            List<String> expectBuildIds,
            String expectAbi) {
        return take(
                nativeGameFilesPlanExpecting(
                        utf8(appId),
                        utf8(destDir),
                        utf8(stateDir),
                        utf8(jsonStringArray(expectBuildIds)),
                        utf8(expectAbi)));
    }

    /** {@link #gameFilesDownload} with the expectations of {@link #gameFilesPlanExpecting}. */
    public String gameFilesDownloadExpecting(
            final String appId,
            final String destDir,
            final String stateDir,
            final List<String> expectBuildIds,
            final String expectAbi) {
        return trackedDownload("game-files-download", new DownloadCall() {
            @Override
            public String run() {
                return take(
                        nativeGameFilesDownloadExpecting(
                                utf8(appId),
                                utf8(destDir),
                                utf8(stateDir),
                                utf8(jsonStringArray(expectBuildIds)),
                                utf8(expectAbi)));
            }
        });
    }

    /** {@link #gameFilesPlanLegacy} with the expectations of {@link #gameFilesPlanExpecting}. */
    public String gameFilesPlanLegacyExpecting(
            String appId,
            String destDir,
            String stateDir,
            String legacyRoot,
            List<String> expectBuildIds,
            String expectAbi) {
        return take(
                nativeGameFilesPlanLegacyExpecting(
                        utf8(appId),
                        utf8(destDir),
                        utf8(stateDir),
                        utf8(legacyRoot),
                        utf8(jsonStringArray(expectBuildIds)),
                        utf8(expectAbi)));
    }

    /**
     * {@link #gameFilesDownloadLegacy} with the expectations of {@link #gameFilesPlanExpecting}.
     */
    public String gameFilesDownloadLegacyExpecting(
            final String appId,
            final String destDir,
            final String stateDir,
            final String legacyRoot,
            final List<String> expectBuildIds,
            final String expectAbi) {
        return trackedDownload("game-files-download", new DownloadCall() {
            @Override
            public String run() {
                return take(
                        nativeGameFilesDownloadLegacyExpecting(
                                utf8(appId),
                                utf8(destDir),
                                utf8(stateDir),
                                utf8(legacyRoot),
                                utf8(jsonStringArray(expectBuildIds)),
                                utf8(expectAbi)));
            }
        });
    }

    /**
     * {@link #gameFilesDownload} with the game files installed read-only (since game-files version
     * 7): once the download is complete the files the manifest names, and the folders that hold
     * only them, have no write permission. A null {@code legacyRoot} is the standard layout, and
     * null expectations check nothing. Use it for every download of an install that should stay
     * read-only: a plain one keeps the lock only once a read-only one has completed and only while
     * the folder paths stay the same. There is no unlock. A lock that cannot be set answers {@code
     * io}, with the files already installed. {@code include/save_relay.h} says what is never locked
     * and how to remove a locked install. Blocks: call it off the main thread.
     */
    public String gameFilesDownloadReadOnly(
            final String appId,
            final String destDir,
            final String stateDir,
            final String legacyRoot,
            final List<String> expectBuildIds,
            final String expectAbi) {
        return trackedDownload("game-files-download", new DownloadCall() {
            @Override
            public String run() {
                return take(
                        nativeGameFilesDownloadReadOnly(
                                utf8(appId),
                                utf8(destDir),
                                utf8(stateDir),
                                utf8(legacyRoot),
                                utf8(jsonStringArray(expectBuildIds)),
                                utf8(expectAbi)));
            }
        });
    }

    /**
     * The latest progress of the running or last download ({@code data} is null before any).
     * Returns at once; poll about twice a second from another thread.
     */
    public String gameFilesProgress() {
        return take(nativeGameFilesProgress());
    }

    /**
     * Stops the running download after its current chunk is durable; a later download continues. A
     * cancel while none runs is not remembered for the next one. Returns at once.
     */
    public String gameFilesCancel() {
        return take(nativeGameFilesCancel());
    }

    /**
     * Removes the checkpoints and {@code .part} files in {@code stateDir} (never the game folder).
     * Answers {@code busy} while a download runs.
     */
    public String gameFilesCleanup(String stateDir) {
        return take(nativeGameFilesCleanup(utf8(stateDir)));
    }

    /**
     * Compatibility (#324): downloads the files of an inline manifest, with the same rules as
     * {@link #gameFilesDownload}; it reports no progress. New code uses
     * {@link #gameFilesDownload}.
     */
    public String downloadGameFiles(
            final String manifestJson,
            final String destDir) {
        return trackedDownload("game-files", new DownloadCall() {
            @Override
            public String run() {
                return take(
                        nativeDownloadGameFiles(
                                utf8(manifestJson),
                                utf8(destDir)));
            }
        });
    }

    /** Compatibility (#324): what {@code destDir} holds of an inline manifest, read offline. */
    public String gameFilesStatus(String manifestJson, String destDir) {
        return take(nativeGameFilesStatus(utf8(manifestJson), utf8(destDir)));
    }

    // Home-network hub (#532, #534, #535): discover a build computer over mDNS, pair once by
    // six-digit numeric comparison, and pull published game files into destDir staged under
    // stateDir, sharing the one-download-at-a-time game-files slot.

    /**
     * The hub interface version the loaded library speaks ({@code 1} with the {@code hub} feature,
     * {@code 0} without; compare with {@link #HUB_VERSION}).
     */
    public int hubVersion() {
        return nativeHubVersion();
    }

    /** {@link #hubDiscover(String, int, MulticastLockProvider)} without a multicast lock. */
    public String hubDiscover(String appId, int timeoutMs) {
        return hubDiscover(appId, timeoutMs, MulticastLockProvider.NOOP);
    }

    /**
     * Discovers home-network hubs over mDNS serving {@code appId} for this platform, waiting up to
     * {@code timeoutMs} milliseconds ({@code hub-find}). Acquires {@code multicastLock} before
     * browsing and releases it afterwards. A {@code timeoutMs} of 0 validates {@code appId} and
     * returns no hubs without starting mDNS. Call off the main thread.
     */
    public String hubDiscover(
            String appId, int timeoutMs, MulticastLockProvider multicastLock) {
        Objects.requireNonNull(appId, "appId");
        Objects.requireNonNull(multicastLock, "multicastLock");
        HubMulticastLock lock = acquireQuietly(multicastLock);
        try {
            return take(nativeHubDiscover(utf8(appId), timeoutMs));
        } finally {
            releaseQuietly(lock);
        }
    }

    /**
     * The remembered paired hub and peer names for {@code appId}, from disk ({@code hub-paired}).
     */
    public String hubPaired(String appId) {
        Objects.requireNonNull(appId, "appId");
        return take(nativeHubPaired(utf8(appId)));
    }

    /**
     * Starts six-digit numeric-comparison pairing with {@code hubName} at home-network
     * {@code <ip:port>} {@code address} ({@code hub-pair} with {@code data.digits}); complete with
     * {@link #hubPairFinish}. Call off the main thread.
     */
    public String hubPairStart(String appId, String address, String hubName) {
        Objects.requireNonNull(appId, "appId");
        Objects.requireNonNull(address, "address");
        Objects.requireNonNull(hubName, "hubName");
        return take(nativeHubPairStart(utf8(appId), utf8(address), utf8(hubName)));
    }

    /**
     * Finishes the pairing started by {@link #hubPairStart}: {@code true} confirms the codes match
     * and stores the key; {@code false} declines without storing anything. Call off the main
     * thread.
     */
    public String hubPairFinish(boolean accept) {
        return take(nativeHubPairFinish(accept ? 1 : 0));
    }

    /** {@link #hubPull(String, String, String, String, MulticastLockProvider)} without a lock. */
    public String hubPull(
            String appId, String address, String destDir, String stateDir) {
        return hubPull(appId, address, destDir, stateDir, MulticastLockProvider.NOOP);
    }

    /**
     * Pulls the published game-files build for {@code appId} from a paired hub into
     * {@code destDir}, staging resumably under {@code stateDir} ({@code hub-pull}). {@code address}
     * may be null or {@code ""} to find the paired hub (under {@code multicastLock}), or an
     * explicit {@code "<ip>:<port>"}. Shares the
     * one-download-at-a-time slot: poll {@link #hubProgress} and
     * cancel with {@link #hubCancel} from another thread.
     */
    public String hubPull(
            final String appId,
            final String address,
            final String destDir,
            final String stateDir,
            final MulticastLockProvider multicastLock) {
        Objects.requireNonNull(appId, "appId");
        Objects.requireNonNull(destDir, "destDir");
        Objects.requireNonNull(stateDir, "stateDir");
        Objects.requireNonNull(multicastLock, "multicastLock");
        return trackedDownload("hub-pull", new DownloadCall() {
            @Override
            public String run() {
                // Only finding the hub needs multicast: an explicit address takes no lock.
                HubMulticastLock lock = address == null || SaveRelayLibrary.isBlank(address)
                        ? acquireQuietly(multicastLock)
                        : null;
                try {
                    return take(
                            nativeHubPull(
                                    utf8(appId),
                                    utf8(address),
                                    utf8(destDir),
                                    utf8(stateDir)));
                } finally {
                    releaseQuietly(lock);
                }
            }
        });
    }

    /** The progress of the running or last hub pull: {@link #gameFilesProgress}. */
    public String hubProgress() {
        return gameFilesProgress();
    }

    /** Cancels an in-flight hub pull: {@link #gameFilesCancel}. */
    public String hubCancel() {
        return gameFilesCancel();
    }

    /**
     * Cancels a running download, waits until its call has returned and then releases the native
     * host, so a new {@link SaveRelay} created right afterwards is accepted. It can therefore
     * block: call it off the main thread whenever a download may be running. An interrupt does
     * not cut the wait short; the thread's interrupt flag is set again on return. Idempotent.
     */
    @Override
    public void close() {
        boolean interrupted = false;
        synchronized (lifecycle) {
            if (closeRequested) {
                return;
            }
            closeRequested = true;
            // A cancel that arrives before the download call has claimed the library's run slot
            // is not remembered, so keep asking until the call has returned.
            while (activeDownloads > 0) {
                take(nativeGameFilesCancel());
                try {
                    lifecycle.wait(CANCEL_REPEAT_MS);
                } catch (InterruptedException e) {
                    interrupted = true;
                }
            }
        }
        releaseHost();
        if (interrupted) {
            Thread.currentThread().interrupt();
        }
    }

    /** One download call, run by {@link #trackedDownload}. */
    interface DownloadCall {
        String run();
    }

    /** Runs a download call, counting it so {@link #close} cannot release the host under it. */
    String trackedDownload(String command, DownloadCall call) {
        synchronized (lifecycle) {
            if (closeRequested) {
                String cls = command.startsWith("game-files") ? "\"class\":\"fatal\"," : "";
                return "{\"ok\":false,\"command\":\"" + command + "\",\"error\":{" + cls
                        + "\"code\":\"usage\",\"message\":\"SaveRelay is closed\"}}";
            }
            activeDownloads++;
        }
        try {
            return call.run();
        } finally {
            synchronized (lifecycle) {
                activeDownloads--;
                lifecycle.notifyAll();
            }
        }
    }

    private void releaseHost() {
        synchronized (REGISTRY) {
            if (current == this) {
                current = null;
                nativeShutdown();
            }
        }
    }

    private String take(long pointer) {
        if (pointer == 0L) {
            return "";
        }
        try {
            return new String(nativeRead(pointer), StandardCharsets.UTF_8);
        } finally {
            nativeFree(pointer);
        }
    }

    private static byte[] utf8(String text) {
        return text == null ? null : text.getBytes(StandardCharsets.UTF_8);
    }

    private static void wipe(byte[] bytes) {
        if (bytes != null) {
            Arrays.fill(bytes, (byte) 0);
        }
    }

    /** A lock that cannot be had never stops the discovery. */
    static HubMulticastLock acquireQuietly(MulticastLockProvider provider) {
        try {
            return provider.acquire();
        } catch (Throwable ignored) {
            return null;
        }
    }

    /** Releasing never hides the call's answer or failure. */
    static void releaseQuietly(HubMulticastLock lock) {
        if (lock != null) {
            try {
                lock.release();
            } catch (Throwable ignored) {
                // Best effort.
            }
        }
    }

    /**
     * The {@code expect_build_ids} argument of the {@code _expecting} natives: a JSON array of
     * the build ids, or null when there are none.
     */
    static String jsonStringArray(List<String> items) {
        if (items == null || items.isEmpty()) {
            return null;
        }
        StringBuilder out = new StringBuilder("[");
        for (String item : items) {
            if (out.length() > 1) {
                out.append(',');
            }
            appendJsonString(out, item);
        }
        return out.append(']').toString();
    }

    private static void appendJsonString(StringBuilder out, String value) {
        out.append('"');
        for (int i = 0; i < value.length(); i++) {
            char ch = value.charAt(i);
            switch (ch) {
                case '\\':
                    out.append("\\\\");
                    break;
                case '"':
                    out.append("\\\"");
                    break;
                case '\n':
                    out.append("\\n");
                    break;
                case '\r':
                    out.append("\\r");
                    break;
                case '\t':
                    out.append("\\t");
                    break;
                case '\b':
                    out.append("\\b");
                    break;
                default:
                    if (ch < 0x20) {
                        // Form feed too: the same six characters as the Kotlin wrapper writes.
                        out.append("\\u00")
                                .append(Character.forDigit(ch >> 4, 16))
                                .append(Character.forDigit(ch & 0xF, 16));
                    } else {
                        out.append(ch);
                    }
            }
        }
        out.append('"');
    }

    private native long nativeInit(
            byte[] home,
            byte[] data,
            byte[] config,
            byte[] documents,
            JniHostBridge host);

    private native byte[] nativeRead(long pointer);

    private native void nativeFree(long pointer);

    private native void nativeShutdown();

    private native long nativePull(byte[] manifestJson, byte[] savesDir, byte[] resolve);

    private native long nativePush(byte[] manifestJson, byte[] savesDir, byte[] resolve);

    private native long nativeCheckpoint(byte[] manifestJson, byte[] savesDir, byte[] resolve);

    private native long nativeRemark(byte[] game);

    private native long nativePushBounded(
            byte[] manifestJson,
            byte[] savesDir,
            byte[] resolve,
            int timeoutMs);

    private native long nativeStatus(byte[] manifestJson, byte[] savesDir);

    private native long nativePullAnyway(byte[] manifestJson, byte[] savesDir, byte[] resolve);

    private native long nativeResolveConflict(byte[] reportJson);

    private native long nativeHistory(byte[] game);

    private native long nativeRestore(byte[] manifestJson, byte[] savesDir, byte[] entry);

    private native long nativeWhereOpen();

    private native long nativeSignOut();

    private native long nativeSyncOff();

    private native long nativeAccountStatus();

    private native long nativeMirrorStatus();

    private native long nativeMirrorSync();

    private native long nativeMirrorOff();

    private native long nativeSetup(
            byte[] server,
            byte[] user,
            byte[] password,
            byte[] device,
            byte[] root);

    private native long nativeSignInStart(
            byte[] service,
            byte[] redirectUri,
            byte[] device,
            byte[] root);

    private native long nativeSignInFinish(byte[] redirectUrl);

    private native long nativeMirrorSignInStart(
            byte[] service,
            byte[] redirectUri,
            byte[] device,
            byte[] root);

    private native long nativeMirrorSignInFinish(byte[] redirectUrl);

    private native long nativeGameFilesPlan(byte[] appId, byte[] destDir, byte[] stateDir);

    private native long nativeGameFilesDownload(byte[] appId, byte[] destDir, byte[] stateDir);

    private native long nativeGameFilesInstalled(byte[] appId, byte[] destDir, byte[] stateDir);

    private native long nativeGameFilesPublishExternal(
            byte[] appId,
            byte[] destDir,
            byte[] stateDir,
            byte[] manifestJson,
            byte[] path,
            byte[] downloadedFile);

    private native long nativeGameFilesInstalledWithVerify(
            byte[] appId,
            byte[] destDir,
            byte[] stateDir,
            boolean verify);

    private native long nativeGameFilesPlanLegacy(
            byte[] appId,
            byte[] destDir,
            byte[] stateDir,
            byte[] legacyRoot);

    private native long nativeGameFilesDownloadLegacy(
            byte[] appId,
            byte[] destDir,
            byte[] stateDir,
            byte[] legacyRoot);

    private native long nativeGameFilesPlanExpecting(
            byte[] appId,
            byte[] destDir,
            byte[] stateDir,
            byte[] expectBuildIds,
            byte[] expectAbi);

    private native long nativeGameFilesDownloadExpecting(
            byte[] appId,
            byte[] destDir,
            byte[] stateDir,
            byte[] expectBuildIds,
            byte[] expectAbi);

    private native long nativeGameFilesPlanLegacyExpecting(
            byte[] appId,
            byte[] destDir,
            byte[] stateDir,
            byte[] legacyRoot,
            byte[] expectBuildIds,
            byte[] expectAbi);

    private native long nativeGameFilesDownloadLegacyExpecting(
            byte[] appId,
            byte[] destDir,
            byte[] stateDir,
            byte[] legacyRoot,
            byte[] expectBuildIds,
            byte[] expectAbi);

    private native long nativeGameFilesDownloadReadOnly(
            byte[] appId,
            byte[] destDir,
            byte[] stateDir,
            byte[] legacyRoot,
            byte[] expectBuildIds,
            byte[] expectAbi);

    private native long nativeGameFilesProgress();

    private native long nativeGameFilesCancel();

    private native long nativeGameFilesCleanup(byte[] stateDir);

    private native int nativeGameFilesVersion();

    private native long nativeGameFilesList();

    private native long nativeDownloadGameFiles(byte[] manifestJson, byte[] destDir);

    private native long nativeGameFilesStatus(byte[] manifestJson, byte[] destDir);

    private native int nativeHubVersion();

    private native long nativeHubDiscover(byte[] appId, int timeoutMs);

    private native long nativeHubPaired(byte[] appId);

    private native long nativeHubPairStart(byte[] appId, byte[] address, byte[] hubName);

    private native long nativeHubPairFinish(int accept);

    private native long nativeHubPull(
            byte[] appId,
            byte[] address,
            byte[] destDir,
            byte[] stateDir);

    private static native int nativeInterfaceVersion();
}
