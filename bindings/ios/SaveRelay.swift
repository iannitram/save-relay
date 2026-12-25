import Foundation
import Security
import SaveRelayC

public struct SaveRelayRequest {
    public let method: String
    public let url: String
    public let headers: String
    public let body: Data
    public let maxResponseBytes: Int

    public init(
        method: String,
        url: String,
        headers: String,
        body: Data,
        maxResponseBytes: Int
    ) {
        self.method = method
        self.url = url
        self.headers = headers
        self.body = body
        self.maxResponseBytes = maxResponseBytes
    }
}

public struct SaveRelayResponse {
    public let status: UInt16
    public let headers: String?
    public let body: Data

    public init(status: UInt16, headers: String? = nil, body: Data = Data()) {
        self.status = status
        self.headers = headers
        self.body = body
    }
}

public protocol SaveRelayCredentials: AnyObject {
    func secret(for account: String) -> Data?
    /// Store (or replace) `secret` under `account`; `false` when it could not be stored.
    ///
    /// Besides setup, the library calls this in the middle of `pull`, `push`, `status` or a
    /// game-file call when Google Drive or Dropbox rotates the refresh token, before it uses the
    /// new access token. Returning `false` then ends that call with error code
    /// `"token_not_stored"` (class `"fatal"`) in its envelope, so the new token is never lost
    /// silently: make the store writable and call again (`"reauth_needed"` means sign in again).
    func setSecret(_ secret: String, for account: String) -> Bool
    func deleteSecret(for account: String) -> Bool
}

public protocol SaveRelayNetwork: AnyObject {
    /// Send `request` and return the answer, whatever its status; `nil` for a connection, DNS, TLS
    /// or timeout failure.
    ///
    /// Do not follow redirects: return a 3xx answer as it is, `Location` header included (with
    /// `URLSession`, call `completionHandler(nil)` in the redirect delegate method). The library
    /// judges every hop itself and cannot see one this method followed.
    func respond(to request: SaveRelayRequest) -> SaveRelayResponse?
}

/// A ready-made `SaveRelayCredentials` on the iOS Keychain: one generic-password item per account
/// (a Nextcloud app password, a Dropbox or Google Drive refresh token), filed under `service`.
/// The Keychain is the only place a secret is kept (SPEC.md M6), and nothing here prints one.
///
/// Items are readable after the first unlock since boot and never leave the device
/// (`kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly`): a push the app starts from the
/// background, with the phone locked, can still read the password, and a backup restored to
/// another device signs in again. Before the first unlock after a reboot a read answers nil,
/// which the library takes as "not signed in".
///
/// Ported from ACNH-Universal's iPad player (MIT), `KeychainStore` in
/// https://github.com/iannitram/ACNH-Universal/blob/main/crates/runtime/src/relay_ios.rs
/// (commits 51194102, e25ff5a7), which keeps its save-sync and Dropbox tokens the same way.
public final class SaveRelayKeychain: SaveRelayCredentials {
    /// The service name save-relay's own stores use (`creds::SERVICE`).
    public static let defaultService = "save-relay"

    public let service: String

    public init(service: String = SaveRelayKeychain.defaultService) {
        self.service = service
    }

    private func query(_ account: String) -> [String: Any] {
        [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
            kSecAttrAccount as String: account,
        ]
    }

    public func secret(for account: String) -> Data? {
        var request = query(account)
        request[kSecReturnData as String] = true
        request[kSecMatchLimit as String] = kSecMatchLimitOne
        var result: CFTypeRef?
        guard SecItemCopyMatching(request as CFDictionary, &result) == errSecSuccess else {
            return nil
        }
        return result as? Data
    }

    /// Adds the item, or replaces its value; either way it gets this store's accessibility, so
    /// an item an older build wrote stricter becomes readable from the background too.
    public func setSecret(_ secret: String, for account: String) -> Bool {
        let attributes: [String: Any] = [
            kSecValueData as String: Data(secret.utf8),
            kSecAttrAccessible as String: kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly,
        ]
        let updated = SecItemUpdate(query(account) as CFDictionary, attributes as CFDictionary)
        if updated == errSecSuccess { return true }
        guard updated == errSecItemNotFound else { return false }
        let item = query(account).merging(attributes) { _, new in new }
        return SecItemAdd(item as CFDictionary, nil) == errSecSuccess
    }

    /// Removing a missing item is a success.
    public func deleteSecret(for account: String) -> Bool {
        let status = SecItemDelete(query(account) as CFDictionary)
        return status == errSecSuccess || status == errSecItemNotFound
    }
}

private final class HostBox {
    let credentials: SaveRelayCredentials
    let network: SaveRelayNetwork

    init(credentials: SaveRelayCredentials, network: SaveRelayNetwork) {
        self.credentials = credentials
        self.network = network
    }
}

/// The boxes the native library may call back into. The library keeps the `user_data` of the
/// host it accepted for as long as any call may use it (a game-file download calls back for
/// minutes or hours, and a plan, pull or push for as long as one request), and it can replace the
/// host while such a call is in flight. So a box is never freed once the library has accepted it:
/// replaced boxes move to `retired` and stay allocated (a few words and the app's two objects per
/// `SaveRelay` created, so create one for the life of the app). A refused box was never handed on
/// and is released at once.
private enum ActiveHost {
    static let lock = NSLock()
    static var box: Unmanaged<HostBox>?
    static var retired: [Unmanaged<HostBox>] = []

    /// Call `native` with `retained` under the lock that also orders the swap, so the box this
    /// process keeps as current is the one the library installed last even when several
    /// instances are created at once. `native` does not call back into the app. Returns whether
    /// the library accepted the host.
    static func install(_ retained: Unmanaged<HostBox>, accept native: () -> Bool) -> Bool {
        lock.lock()
        defer { lock.unlock() }
        guard native() else {
            retained.release()
            return false
        }
        if let old = box {
            retired.append(old)
        }
        box = retained
        return true
    }
}

private func takeString(_ pointer: UnsafeMutablePointer<CChar>!) -> String {
    guard let pointer = pointer else { return "" }
    defer { save_relay_free(pointer) }
    return String(cString: pointer)
}

private func withOptionalCString<T>(
    _ value: String?,
    _ body: (UnsafePointer<CChar>?) -> T
) -> T {
    guard let value = value else { return body(nil) }
    return value.withCString { body($0) }
}

/// The `expect_build_ids` argument of the `_expecting` C functions: a JSON array of the
/// build ids, or null when there are none.
private func jsonStringArray(_ items: [String]?) -> String? {
    guard let items = items, !items.isEmpty else { return nil }
    guard let data = try? JSONSerialization.data(withJSONObject: items) else { return nil }
    return String(data: data, encoding: .utf8)
}

private func hostCredentialGet(
    _ userData: UnsafeMutableRawPointer!,
    _ account: UnsafePointer<CChar>!,
    _ buf: UnsafeMutablePointer<UInt8>!,
    _ cap: Int,
    _ len: UnsafeMutablePointer<Int>!
) -> Int32 {
    guard let userData = userData, let account = account, let buf = buf,
          let len = len else { return 2 }
    let box = Unmanaged<HostBox>.fromOpaque(userData).takeUnretainedValue()
    guard let secret = box.credentials.secret(for: String(cString: account))
    else { return 1 }
    let bytes = [UInt8](secret)
    guard bytes.count <= cap else { return 2 }
    if !bytes.isEmpty {
        bytes.withUnsafeBufferPointer {
            buf.update(from: $0.baseAddress!, count: bytes.count)
        }
    }
    len.pointee = bytes.count
    return 0
}

private func hostCredentialSet(
    _ userData: UnsafeMutableRawPointer!,
    _ account: UnsafePointer<CChar>!,
    _ secret: UnsafePointer<CChar>!
) -> Int32 {
    guard let userData = userData, let account = account, let secret = secret
    else { return 2 }
    let box = Unmanaged<HostBox>.fromOpaque(userData).takeUnretainedValue()
    let stored = box.credentials.setSecret(
        String(cString: secret),
        for: String(cString: account)
    )
    return stored ? 0 : 2
}

private func hostCredentialDelete(
    _ userData: UnsafeMutableRawPointer!,
    _ account: UnsafePointer<CChar>!
) -> Int32 {
    guard let userData = userData, let account = account else { return 2 }
    let box = Unmanaged<HostBox>.fromOpaque(userData).takeUnretainedValue()
    return box.credentials.deleteSecret(for: String(cString: account)) ? 0 : 2
}

private func hostHttp(
    _ userData: UnsafeMutableRawPointer!,
    _ request: UnsafePointer<SaveRelayHttpRequest>!,
    _ sink: OpaquePointer!
) -> Int32 {
    guard let userData = userData, let request = request, let sink = sink
    else { return 2 }
    let box = Unmanaged<HostBox>.fromOpaque(userData).takeUnretainedValue()
    let raw = request.pointee
    let method = String(cString: raw.method)
    let url = String(cString: raw.url)
    let headers = raw.headers.map { String(cString: $0) } ?? ""
    let body: Data
    if raw.body_len > 0, let pointer = raw.body {
        body = Data(bytes: pointer, count: raw.body_len)
    } else {
        body = Data()
    }
    let outgoing = SaveRelayRequest(
        method: method,
        url: url,
        headers: headers,
        body: body,
        maxResponseBytes: raw.max_response_bytes
    )
    guard let answer = box.network.respond(to: outgoing) else { return 1 }
    let headerText = answer.headers ?? ""
    let bodyBytes = [UInt8](answer.body)
    var result: Int32 = 1
    headerText.withCString { headerPointer in
        bodyBytes.withUnsafeBufferPointer { bodyPointer in
            result = save_relay_http_respond(
                sink,
                answer.status,
                headerPointer,
                bodyPointer.baseAddress,
                bodyBytes.count
            )
        }
    }
    return result == 0 ? 0 : 1
}

/// save-relay for iOS. Keep one instance for the life of the app: the native library holds one
/// host (credentials and network) at a time, and the newest instance the library accepted owns
/// it. Check `isReady` (or `initialized`) after creating one.
///
/// Threading: every method may block on the network, disk, or a game lock, so call them all off
/// the main thread. Save-sync calls for one game serialize through a per-game lock (a second call
/// waits up to 10 seconds, then answers `errorBusy`); calls for different games may run at once.
/// The game-file methods are meant to be used from several threads at once: run
/// `gameFilesDownload` on one background queue and call `gameFilesProgress` and
/// `gameFilesCancel` from others; they return at once. One download runs at a time per process.
/// `include/save_relay.h` is the reference for the contract (game-files version 7).
public final class SaveRelay {
    /// The version of the whole C interface (save sync and game files) this wrapper was written
    /// against (`save_relay_interface_version`).
    public static let expectedInterfaceVersion: Int32 = 1

    /// The game-file interface version this wrapper was written against
    /// (`save_relay_game_files_version`).
    public static let gameFilesVersion: Int32 = 7
    /// The `error.code` of a game-files answer when the service answers but this network blocks
    /// the host that serves the file bytes (class "fatal"; `error.message` ends with the host
    /// name). A device that is only offline gets "server_unreachable" (class "retryable").
    public static let errorDownloadHostBlocked = "download_host_blocked"
    /// The `error.code` when another sync holds this game's lock past the 10-second wait, or
    /// another game-file download runs (class "retryable"; retry after a short wait).
    public static let errorBusy = "busy"
    /// The `error.code` of a game-files answer when the manifest's `build_id` or
    /// `nx_game_abi` is not one the caller expects (class "fatal").
    public static let errorIncompatibleGameFiles = "incompatible_game_files"

    public let initialized: String
    /// Whether the native library accepted this instance's host. It refuses (error code "busy")
    /// while a game-file download runs; a refused instance uses the host that is already active.
    public let isReady: Bool

    public init(
        home: String,
        data: String,
        config: String,
        documents: String? = nil,
        credentials: SaveRelayCredentials,
        network: SaveRelayNetwork
    ) {
        let box = HostBox(credentials: credentials, network: network)
        let retained = Unmanaged.passRetained(box)
        var line = ""
        self.isReady = ActiveHost.install(retained) {
            line = home.withCString { homePointer in
                data.withCString { dataPointer in
                    config.withCString { configPointer in
                        withOptionalCString(documents) { documentsPointer in
                            var host = SaveRelayHost(
                                user_data: retained.toOpaque(),
                                home: homePointer,
                                data: dataPointer,
                                config: configPointer,
                                documents: documentsPointer,
                                cred_get: hostCredentialGet,
                                cred_set: hostCredentialSet,
                                cred_delete: hostCredentialDelete,
                                http: hostHttp
                            )
                            return takeString(save_relay_init(&host))
                        }
                    }
                }
            }
            return line.contains("\"ok\":true")
        }
        self.initialized = line
    }

    public func pull(
        manifestJson: String?,
        savesDir: String?,
        resolve: String? = nil
    ) -> String {
        withOptionalCString(manifestJson) { manifestPointer in
            withOptionalCString(savesDir) { savesPointer in
                withOptionalCString(resolve) { resolvePointer in
                    takeString(
                        save_relay_pull(
                            manifestPointer,
                            savesPointer,
                            resolvePointer
                        )
                    )
                }
            }
        }
    }

    public func push(
        manifestJson: String?,
        savesDir: String?,
        resolve: String? = nil
    ) -> String {
        withOptionalCString(manifestJson) { manifestPointer in
            withOptionalCString(savesDir) { savesPointer in
                withOptionalCString(resolve) { resolvePointer in
                    takeString(
                        save_relay_push(
                            manifestPointer,
                            savesPointer,
                            resolvePointer
                        )
                    )
                }
            }
        }
    }

    /// A checkpoint push, for when the app goes to the background and the game goes on: the
    /// saves go up as `push` sends them, but this device keeps its open-elsewhere mark and its
    /// play session (owner ruling 2026-12-05). Call `push` when the game really quits: only it
    /// clears the mark. The envelope is `push`'s.
    public func checkpoint(
        manifestJson: String?,
        savesDir: String?,
        resolve: String? = nil
    ) -> String {
        withOptionalCString(manifestJson) { manifestPointer in
            withOptionalCString(savesDir) { savesPointer in
                withOptionalCString(resolve) { resolvePointer in
                    takeString(
                        save_relay_checkpoint(
                            manifestPointer,
                            savesPointer,
                            resolvePointer
                        )
                    )
                }
            }
        }
    }

    /// Retry this device's open-elsewhere mark when a checkpoint could not write it back (#504).
    /// Call it on resume (the app is back in front), before `pull`, with the game id. When
    /// `status`'s `data.mark_waiting` is false it does nothing and touches no server. The `remark`
    /// envelope's `data.outcome` is `nothing_to_do`, `kept`, `elsewhere` or `moved_on`; a failed
    /// write or an unreachable server keeps the flag for the next try.
    public func remark(game: String?) -> String {
        withOptionalCString(game) { gamePointer in
            takeString(save_relay_remark(gamePointer))
        }
    }

    /// The final push of an app that is ending (`applicationWillTerminate`): `push` on a worker,
    /// waited for at most `timeoutMs` (more than 0; defaults to 3000 ms), so the caller never
    /// hangs. Returns a `push` envelope (`ok: true`) with `data.state`:
    /// - `done`: finished within the bound; `data` also carries the normal `push` report.
    /// - `late`: still running past the bound; it keeps going while the process lives, and the
    ///   push-waiting flag (`push_waiting` in `status`) stays raised until it finishes so the next
    ///   `pull` sends the saves first.
    /// - `taken`: another final push is already running (a new one is allowed once it finishes).
    ///
    /// Inner push failures within the bound and invalid arguments return the normal `push` error
    /// envelope (`ok: false`).
    public func pushBounded(
        manifestJson: String?,
        savesDir: String?,
        resolve: String? = nil,
        timeoutMs: UInt32 = 3000
    ) -> String {
        withOptionalCString(manifestJson) { manifestPointer in
            withOptionalCString(savesDir) { savesPointer in
                withOptionalCString(resolve) { resolvePointer in
                    takeString(
                        save_relay_push_bounded(
                            manifestPointer,
                            savesPointer,
                            resolvePointer,
                            timeoutMs
                        )
                    )
                }
            }
        }
    }

    public func status(manifestJson: String?, savesDir: String?) -> String {
        withOptionalCString(manifestJson) { manifestPointer in
            withOptionalCString(savesDir) { savesPointer in
                takeString(save_relay_status(manifestPointer, savesPointer))
            }
        }
    }

    /// Play anyway: `pull --anyway`, after `pull` answered `held` (another device has the game
    /// open; `data.held` names it). The saves come down past that device's open-elsewhere mark
    /// and this device writes its own. The envelope is `pull`'s.
    public func pullAnyway(
        manifestJson: String?,
        savesDir: String?,
        resolve: String? = nil
    ) -> String {
        withOptionalCString(manifestJson) { manifestPointer in
            withOptionalCString(savesDir) { savesPointer in
                withOptionalCString(resolve) { resolvePointer in
                    takeString(
                        save_relay_pull_anyway(
                            manifestPointer,
                            savesPointer,
                            resolvePointer
                        )
                    )
                }
            }
        }
    }

    /// Which copy a conflict resolves to, by the shared rule: the `resolve-conflict` envelope.
    /// `reportJson` is the `data` of a pull, push or checkpoint report; the answer's `data` is
    /// `keep-server`, `keep-local` or null (ask the player). No network.
    public func resolveConflict(reportJson: String?) -> String {
        withOptionalCString(reportJson) { reportPointer in
            takeString(save_relay_resolve_conflict(reportPointer))
        }
    }

    /// The server's history of `game` (a manifest id), newest first: the `history` envelope.
    public func history(game: String?) -> String {
        withOptionalCString(game) { gamePointer in
            takeString(save_relay_history(gamePointer))
        }
    }

    /// Bring back the history entry `entry` into `savesDir` as the newest revision: the `restore`
    /// envelope. Unsynced local changes are kept first as an entry (`data.backup`).
    public func restore(manifestJson: String?, savesDir: String?, entry: String?) -> String {
        withOptionalCString(manifestJson) { manifestPointer in
            withOptionalCString(savesDir) { savesPointer in
                withOptionalCString(entry) { entryPointer in
                    takeString(save_relay_restore(manifestPointer, savesPointer, entryPointer))
                }
            }
        }
    }

    /// Every game this device remembers, who has it open and the server's side: `where`.
    public func whereOpen() -> String {
        takeString(save_relay_where_open())
    }

    /// Sign this device out (`sign-out`): every credential of the setup goes through the
    /// credential store's `deleteSecret`, then the setup is forgotten. Saves stay.
    public func signOut() -> String {
        takeString(save_relay_sign_out())
    }

    /// Turn save sync off (`sync-off`): the sync setup is forgotten, but a game-files setup
    /// record keeps game-file installs working. Save-sync calls answer `not_set_up`.
    public func syncOff() -> String {
        takeString(save_relay_sync_off())
    }

    /// Whether this device is set up, for which service and account (`status` with no game:
    /// `data.configured`, `data.service`, `data.account`). Reads no credential and no network.
    public func accountStatus() -> String {
        takeString(save_relay_account_status())
    }

    /// The two-cloud status (`mirror status`, X10): for each game this machine knows, what the
    /// two clouds hold and the verdict (`data.games[].verdict` is `empty`, `in_sync`, `seed`,
    /// `fast_forward` or `diverged`), plus `data.primary`, `data.secondary` and the games whose
    /// second cloud is behind (`data.pending`). Read-only. Answers error code `usage` when no
    /// second cloud is set up. Blocks on two clouds: call it off the main thread.
    public func mirrorStatus() -> String {
        takeString(save_relay_mirror_status())
    }

    /// Catch up a second cloud that is behind (`mirror sync`, X10): `data.synced` names the games
    /// left level, `data.pending` the ones still behind. Call it after the app returns to the
    /// foreground. Answers error code `usage` when no second cloud is set up. Blocks on two
    /// clouds: call it off the main thread.
    public func mirrorSync() -> String {
        takeString(save_relay_mirror_sync())
    }

    /// Turn the second cloud off (`sign-out --mirror`, X10): its refresh token goes through the
    /// credential store's `deleteSecret` and `mirror.json` is forgotten; the primary and the
    /// saves stay. Blocks on the network (best-effort token revocation): call it off the main
    /// thread.
    public func mirrorOff() -> String {
        takeString(save_relay_mirror_off())
    }

    public func setup(
        server: String?,
        user: String?,
        password: String?,
        device: String? = nil,
        root: String? = nil
    ) -> String {
        withOptionalCString(server) { serverPointer in
            withOptionalCString(user) { userPointer in
                withOptionalCString(password) { passwordPointer in
                    withOptionalCString(device) { devicePointer in
                        withOptionalCString(root) { rootPointer in
                            takeString(
                                save_relay_setup(
                                    serverPointer,
                                    userPointer,
                                    passwordPointer,
                                    devicePointer,
                                    rootPointer
                                )
                            )
                        }
                    }
                }
            }
        }
    }

    public func signInStart(
        service: String?,
        redirectUri: String?,
        device: String? = nil,
        root: String? = nil
    ) -> String {
        withOptionalCString(service) { servicePointer in
            withOptionalCString(redirectUri) { redirectPointer in
                withOptionalCString(device) { devicePointer in
                    withOptionalCString(root) { rootPointer in
                        takeString(
                            save_relay_sign_in_start(
                                servicePointer,
                                redirectPointer,
                                devicePointer,
                                rootPointer
                            )
                        )
                    }
                }
            }
        }
    }

    public func signInFinish(redirectUrl: String?) -> String {
        withOptionalCString(redirectUrl) { redirectPointer in
            takeString(save_relay_sign_in_finish(redirectPointer))
        }
    }

    /// Start the second cloud's sign-in (`setup --service <gdrive|dropbox> --mirror`, X10): sign
    /// in to the primary first, then call this, then complete it with `mirrorSignInFinish`. The
    /// service must be a different one from the primary's (otherwise error code `usage`).
    /// `device` and `root` may be nil; the primary's root and device are used. Blocks while it
    /// starts the sign-in: call it off the main thread. See `docs/android.md`, "Two clouds" (the
    /// same rules apply on iOS).
    public func mirrorSignInStart(
        service: String?,
        redirectUri: String?,
        device: String? = nil,
        root: String? = nil
    ) -> String {
        withOptionalCString(service) { servicePointer in
            withOptionalCString(redirectUri) { redirectPointer in
                withOptionalCString(device) { devicePointer in
                    withOptionalCString(root) { rootPointer in
                        takeString(
                            save_relay_mirror_sign_in_start(
                                servicePointer,
                                redirectPointer,
                                devicePointer,
                                rootPointer
                            )
                        )
                    }
                }
            }
        }
    }

    /// Complete the second cloud's browser sign-in with the redirect URL returned to the app
    /// (X10). Writes `mirror.json`, not `config.json`: the primary is not touched. On a
    /// `server_unreachable` or `server_error` the pending sign-in is kept for a retry. Blocks:
    /// call it off the main thread.
    public func mirrorSignInFinish(redirectUrl: String?) -> String {
        withOptionalCString(redirectUrl) { redirectPointer in
            takeString(save_relay_mirror_sign_in_finish(redirectPointer))
        }
    }

    // MARK: Game files (resumable downloads; docs/assets.md, #305, #309, #310)
    //
    // They come from whichever service this device is signed in to or set up for (Dropbox,
    // Nextcloud or Google Drive under the drive.file scope). `destDir` is where an app's game files go; `stateDir` is
    // where the library keeps its checkpoints and `.part` files. Both are app-private folders on
    // the same file system, neither inside the other, neither the saves folder. Every method
    // answers with the usual JSON envelope; an error envelope also carries `error.class`
    // ("retryable", "not_yet_uploaded", "reauth_needed" or "fatal").
    //
    // `gameFilesDownload` blocks until the download finishes, fails or is cancelled (minutes to
    // hours): call it from a background queue, never the main thread, and poll
    // `gameFilesProgress` from another. One download runs at a time per process; a second call
    // answers error code "busy" (class "retryable"). The `SaveRelayNetwork` it runs over must
    // send the request's `Range` and `If-Match` headers, give back the 206 answer with its
    // `Content-Range`, `ETag` and `Dropbox-API-Result` headers unchanged, send
    // `Accept-Encoding: identity`, and stop reading after `maxResponseBytes + 1` bytes, returning
    // them (a longer answer is refused as too large, not retried). A file that changes on the
    // service mid-download is code "remote_changed" (class "retryable": the next call restarts
    // that file). A blocked download host is code "download_host_blocked"
    // (`SaveRelay.errorDownloadHostBlocked`, class "fatal"): tell the player to try another
    // network; a later call on a working network continues. A force-quit, a dead battery or a dropped network loses at most one
    // chunk; call `gameFilesDownload` again at the next launch and it continues. The library
    // does not schedule anything: the app decides when to download and when to call again.
    //
    // Layout: `game-files/<appId>/ios/manifest.json` with the payload under
    // `game-files/<appId>/ios/files/`; the `ios` part is the library's own, never a manifest's.
    // Without that manifest the flat folder of 1.0.0-rc.3 (`game-files/<appId>/`) is read in
    // place. An app whose files sit in a legacy folder of its own uses `gameFilesPlanLegacy`
    // and `gameFilesDownloadLegacy`.
    //
    // Pause is cancel: there is no separate pause call and no "paused" state. A cancel stops
    // the download after the chunk in flight is durable and keeps the checkpoint, and the next
    // download call continues from it; only cleanup discards the checkpoint. One download runs at
    // a time per process; a second answers "busy".
    //
    // Free space: a download that needs more bytes than the device has free answers error code
    // "storage_full" (class "fatal" until space is freed) before the file is fetched; what was
    // fetched is kept. The plan's `data.bytes_free` and `data.bytes_to_fetch` let the app ask
    // the player first.
    //
    // The instance and its credentials/network stay alive while a download runs (a method call
    // keeps `self` alive), and creating another `SaveRelay` during a download is refused.

    /// The version of the whole C interface the loaded native library speaks; compare it with
    /// `SaveRelay.expectedInterfaceVersion` at start-up and refuse a library that answers something else.
    /// Static, because the C call needs no `init`: check it before creating a `SaveRelay`.
    public static func interfaceVersion() -> Int32 {
        save_relay_interface_version()
    }

    /// The version of the game-file interface the loaded native library speaks; compare it with
    /// `SaveRelay.gameFilesVersion`.
    public func nativeGameFilesVersion() -> Int32 {
        save_relay_game_files_version()
    }

    /// What is published for this system, on the service and the second cloud: the
    /// `game-files-list` envelope (`data.games` with `app_id` and `clouds`, `data.unreachable`,
    /// `data.reauth_needed`).
    /// Makes network requests, so call it off the main thread.
    public func gameFilesList() -> String {
        takeString(save_relay_game_files_list())
    }

    /// What a download would do, from file sizes only (nothing is written). Makes one network
    /// request: call it off the main thread.
    public func gameFilesPlan(appId: String?, destDir: String?, stateDir: String?) -> String {
        withOptionalCString(appId) { appPointer in
            withOptionalCString(destDir) { destPointer in
                withOptionalCString(stateDir) { statePointer in
                    takeString(save_relay_game_files_plan(appPointer, destPointer, statePointer))
                }
            }
        }
    }

    /// Download or resume everything missing. Blocks; see the note above. A cancel makes it
    /// return with `data.state` "cancelled" after the current chunk is durable.
    public func gameFilesDownload(appId: String?, destDir: String?, stateDir: String?) -> String {
        withOptionalCString(appId) { appPointer in
            withOptionalCString(destDir) { destPointer in
                withOptionalCString(stateDir) { statePointer in
                    takeString(save_relay_game_files_download(appPointer, destPointer, statePointer))
                }
            }
        }
    }

    /// Whether `appId` is installed in `destDir` with its state in `stateDir`. Offline: reads
    /// those two folders only and makes no network request. It takes the state lock, so it may
    /// block while it finishes an interrupted update; a download holding the lock answers `busy`.
    /// Without an interrupted update it checks file sizes only (never contents), so it is safe on
    /// the UI thread. `data` is `app_id`, `ready`, `busy`, `missing` (the first missing or
    /// wrong-size file, when one is) and `hint` (a missing record points at one complete run to
    /// adopt the files).
    public func gameFilesInstalled(appId: String?, destDir: String?, stateDir: String?) -> String {
        withOptionalCString(appId) { appPointer in
            withOptionalCString(destDir) { destPointer in
                withOptionalCString(stateDir) { statePointer in
                    takeString(save_relay_game_files_installed(appPointer, destPointer, statePointer))
                }
            }
        }
    }

    /// `gameFilesInstalled` with an explicit `verify` flag (default false, the size-only check).
    /// When true, every recorded file that passed the size check is also hashed against the
    /// install record; `verified` is true only when all matched and `changed` names the first
    /// file whose SHA-256 differs. Same envelope, offline rules and state lock.
    public func gameFilesInstalledWithVerify(
        appId: String?, destDir: String?, stateDir: String?, verify: Bool = false
    ) -> String {
        withOptionalCString(appId) { appPointer in
            withOptionalCString(destDir) { destPointer in
                withOptionalCString(stateDir) { statePointer in
                    takeString(save_relay_game_files_installed_with_verify(
                        appPointer, destPointer, statePointer, verify ? 1 : 0))
                }
            }
        }
    }

    /// Verify one file the app downloaded itself (a background `URLSession`, say) and take it
    /// into the install (since version 6): the entry `path` of `manifestJson`, with its bytes
    /// at `downloadedFile` (an absolute path outside the game, state and saves folders). On ok
    /// the library owns the file and it is gone from that path; on an error it is still there,
    /// unless it had already reached the game folder or an update that had begun its commit.
    /// While `data.ready` is false, `data.missing` names the first manifest file still to hand
    /// over. A file in the game folder that matches neither the manifest nor the install record
    /// is never replaced: its path answers `destination_conflict` until that file is moved away
    /// or removed. Blocks while it hashes: never call it on the main thread.
    public func gameFilesPublishExternal(
        appId: String?, destDir: String?, stateDir: String?, manifestJson: String?,
        path: String?, downloadedFile: String?
    ) -> String {
        withOptionalCString(appId) { appPointer in
            withOptionalCString(destDir) { destPointer in
                withOptionalCString(stateDir) { statePointer in
                    withOptionalCString(manifestJson) { manifestPointer in
                        withOptionalCString(path) { pathPointer in
                            withOptionalCString(downloadedFile) { filePointer in
                                takeString(
                                    save_relay_game_files_publish_external(
                                        appPointer, destPointer, statePointer,
                                        manifestPointer, pathPointer, filePointer))
                            }
                        }
                    }
                }
            }
        }
    }

    /// `gameFilesPlan` for an app whose files sit in a legacy folder (`legacyRoot`, such as
    /// `acnh-universal-game/ios`): the manifest is `<legacyRoot>/manifest.json` and the payload
    /// sits beside it. Read in place; nothing on the service is moved. `legacyRoot` is a plain
    /// relative path from the app's own code, never from a manifest.
    public func gameFilesPlanLegacy(
        appId: String?, destDir: String?, stateDir: String?, legacyRoot: String?
    ) -> String {
        withOptionalCString(appId) { appPointer in
            withOptionalCString(destDir) { destPointer in
                withOptionalCString(stateDir) { statePointer in
                    withOptionalCString(legacyRoot) { rootPointer in
                        takeString(
                            save_relay_game_files_plan_legacy(
                                appPointer, destPointer, statePointer, rootPointer))
                    }
                }
            }
        }
    }

    /// `gameFilesDownload` for an app whose files sit in a legacy folder (see
    /// `gameFilesPlanLegacy`), with the same rules: it blocks, one download runs at a time, a
    /// cancel keeps the checkpoint. A partial legacy folder installs the files that are there
    /// and ends in "not_yet_uploaded"; a later call continues.
    public func gameFilesDownloadLegacy(
        appId: String?, destDir: String?, stateDir: String?, legacyRoot: String?
    ) -> String {
        withOptionalCString(appId) { appPointer in
            withOptionalCString(destDir) { destPointer in
                withOptionalCString(stateDir) { statePointer in
                    withOptionalCString(legacyRoot) { rootPointer in
                        takeString(
                            save_relay_game_files_download_legacy(
                                appPointer, destPointer, statePointer, rootPointer))
                    }
                }
            }
        }
    }

    /// `gameFilesPlan` with build id and ABI expectations: `expectBuildIds` is the list of
    /// build ids this host accepts (compared without regard to case; any one matching
    /// passes), or nil for none; `expectAbi` is the runtime ABI this host accepts
    /// (compared exactly), or nil for none.
    public func gameFilesPlanExpecting(
        appId: String?,
        destDir: String?,
        stateDir: String?,
        expectBuildIds: [String]? = nil,
        expectAbi: String? = nil
    ) -> String {
        withOptionalCString(appId) { appPointer in
            withOptionalCString(destDir) { destPointer in
                withOptionalCString(stateDir) { statePointer in
                    withOptionalCString(jsonStringArray(expectBuildIds)) { expectBuildIdsPointer in
                        withOptionalCString(expectAbi) { expectAbiPointer in
                            takeString(
                                save_relay_game_files_plan_expecting(
                                    appPointer, destPointer, statePointer,
                                    expectBuildIdsPointer, expectAbiPointer))
                        }
                    }
                }
            }
        }
    }

    /// `gameFilesDownload` with build id and ABI expectations: `expectBuildIds` is the
    /// list of build ids this host accepts (compared without regard to case; any one
    /// matching passes), or nil for none; `expectAbi` is the runtime ABI this host
    /// accepts (compared exactly), or nil for none.
    public func gameFilesDownloadExpecting(
        appId: String?,
        destDir: String?,
        stateDir: String?,
        expectBuildIds: [String]? = nil,
        expectAbi: String? = nil
    ) -> String {
        withOptionalCString(appId) { appPointer in
            withOptionalCString(destDir) { destPointer in
                withOptionalCString(stateDir) { statePointer in
                    withOptionalCString(jsonStringArray(expectBuildIds)) { expectBuildIdsPointer in
                        withOptionalCString(expectAbi) { expectAbiPointer in
                            takeString(
                                save_relay_game_files_download_expecting(
                                    appPointer, destPointer, statePointer,
                                    expectBuildIdsPointer, expectAbiPointer))
                        }
                    }
                }
            }
        }
    }

    /// `gameFilesPlanLegacy` with build id and ABI expectations: `legacyRoot` names
    /// the legacy folder; `expectBuildIds` is the list of build ids this host accepts
    /// (compared without regard to case; any one matching passes), or nil for none;
    /// `expectAbi` is the runtime ABI this host accepts (compared exactly), or nil
    /// for none.
    public func gameFilesPlanLegacyExpecting(
        appId: String?,
        destDir: String?,
        stateDir: String?,
        legacyRoot: String?,
        expectBuildIds: [String]? = nil,
        expectAbi: String? = nil
    ) -> String {
        withOptionalCString(appId) { appPointer in
            withOptionalCString(destDir) { destPointer in
                withOptionalCString(stateDir) { statePointer in
                    withOptionalCString(legacyRoot) { rootPointer in
                        withOptionalCString(jsonStringArray(expectBuildIds)) { expectBuildIdsPointer in
                            withOptionalCString(expectAbi) { expectAbiPointer in
                                takeString(
                                    save_relay_game_files_plan_legacy_expecting(
                                        appPointer, destPointer, statePointer,
                                        rootPointer, expectBuildIdsPointer,
                                        expectAbiPointer))
                            }
                        }
                    }
                }
            }
        }
    }

    /// `gameFilesDownloadLegacy` with build id and ABI expectations: `legacyRoot`
    /// names the legacy folder; `expectBuildIds` is the list of build ids this
    /// host accepts (compared without regard to case; any one matching passes),
    /// or nil for none; `expectAbi` is the runtime ABI this host accepts
    /// (compared exactly), or nil for none.
    public func gameFilesDownloadLegacyExpecting(
        appId: String?,
        destDir: String?,
        stateDir: String?,
        legacyRoot: String?,
        expectBuildIds: [String]? = nil,
        expectAbi: String? = nil
    ) -> String {
        withOptionalCString(appId) { appPointer in
            withOptionalCString(destDir) { destPointer in
                withOptionalCString(stateDir) { statePointer in
                    withOptionalCString(legacyRoot) { rootPointer in
                        withOptionalCString(jsonStringArray(expectBuildIds)) { expectBuildIdsPointer in
                            withOptionalCString(expectAbi) { expectAbiPointer in
                                takeString(
                                    save_relay_game_files_download_legacy_expecting(
                                        appPointer, destPointer, statePointer,
                                        rootPointer, expectBuildIdsPointer,
                                        expectAbiPointer))
                            }
                        }
                    }
                }
            }
        }
    }

    /// `gameFilesDownload` with the game files installed read-only (since version 7): once the
    /// download is complete the files the manifest names, and the folders that hold only them,
    /// have no write permission. `legacyRoot`, `expectBuildIds` and `expectAbi` are those of
    /// `gameFilesDownloadLegacyExpecting`; a nil `legacyRoot` is the standard layout. Use it
    /// for every download of an install that should stay read-only: a plain one keeps the lock
    /// only once a read-only one has completed and only while the folder paths stay the same
    /// (iOS can give the app container a new path). There is no unlock. A lock that cannot be
    /// set answers `io`, with the files already installed. `include/save_relay.h` says what is
    /// never locked and how to remove a locked install. Blocks: call it off the main thread.
    public func gameFilesDownloadReadOnly(
        appId: String?,
        destDir: String?,
        stateDir: String?,
        legacyRoot: String? = nil,
        expectBuildIds: [String]? = nil,
        expectAbi: String? = nil
    ) -> String {
        withOptionalCString(appId) { appPointer in
            withOptionalCString(destDir) { destPointer in
                withOptionalCString(stateDir) { statePointer in
                    withOptionalCString(legacyRoot) { rootPointer in
                        withOptionalCString(jsonStringArray(expectBuildIds)) { expectBuildIdsPointer in
                            withOptionalCString(expectAbi) { expectAbiPointer in
                                takeString(
                                    save_relay_game_files_download_read_only(
                                        appPointer, destPointer, statePointer,
                                        rootPointer, expectBuildIdsPointer,
                                        expectAbiPointer))
                            }
                        }
                    }
                }
            }
        }
    }

    /// The latest progress of the running or last download (`data` is null before any): `state`
    /// ("running", "complete", "cancelled" or "error"), `app_id`, `files_done`, `files_total`,
    /// `bytes_done`, `bytes_total`, `current`. Returns at once; poll about twice a second from a
    /// queue other than the one running the download.
    public func gameFilesProgress() -> String {
        takeString(save_relay_game_files_progress())
    }

    /// Stop the running download after its current chunk is durable; a later download continues.
    /// `data.running` says whether a download was running. A cancel while none runs is not
    /// remembered for the next one: if you cancel a download you have only just handed to another
    /// queue, keep your own flag and do not start it, or cancel again once `gameFilesProgress`
    /// shows it running. Returns at once.
    public func gameFilesCancel() -> String {
        takeString(save_relay_game_files_cancel())
    }

    /// Remove the checkpoints and `.part` files in `stateDir` (never the game folder). Answers
    /// "busy" while a download runs. `data.cleaned` is false, and nothing was removed, while an
    /// unfinished update is waiting for a game folder that is not there.
    public func gameFilesCleanup(stateDir: String?) -> String {
        withOptionalCString(stateDir) { statePointer in
            takeString(save_relay_game_files_cleanup(statePointer))
        }
    }

    /// Compatibility (#324): download the files of an inline manifest through the same engine and
    /// with the same rules as `gameFilesDownload` (background queue, one download at a time per
    /// process, resumable). `gameFilesCancel` stops it too (it returns with `complete` false); it reports no progress. New
    /// code uses
    /// `gameFilesDownload`.
    public func downloadGameFiles(manifestJson: String?, destDir: String?) -> String {
        withOptionalCString(manifestJson) { manifestPointer in
            withOptionalCString(destDir) { destPointer in
                takeString(save_relay_download_game_files(manifestPointer, destPointer))
            }
        }
    }

    /// Compatibility (#324): what `destDir` already holds of an inline manifest, read offline.
    public func gameFilesStatus(manifestJson: String?, destDir: String?) -> String {
        withOptionalCString(manifestJson) { manifestPointer in
            withOptionalCString(destDir) { destPointer in
                takeString(save_relay_game_files_status(manifestPointer, destPointer))
            }
        }
    }
}
