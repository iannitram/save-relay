# iOS integration guide

iOS apps call save-relay through the Swift wrapper in `bindings/ios/SaveRelay.swift` and the Clang module `SaveRelayC` (`bindings/ios/module.modulemap`), linked against `libsave_relay.a` built with `--no-default-features --features ffi` (`include/save_relay.h`).

**Status: not device-verified; After 1.0.** iOS (`M18`, `#289`, `#370`) moved to After 1.0 by owner ruling on 2026-12-05 (`SPEC.md`). CI cross-compiles `libsave_relay.a` for `aarch64-apple-ios`, compiles `bindings/ios/SaveRelay.swift` with `bindings/ios/SaveRelayLifecycle.swift` and type-checks `bindings/ios/example/RelayCheck.swift` against the iOS SDK (`arm64-apple-ios15.0`), and runs the lifecycle helper's tests on macOS with a fake task source and relay, but there is no simulator slice or XCFramework and **no run on an iPhone or iPad has been recorded in this repo**.

## Linking the library and the Swift wrapper

**Target and minimum OS.** `aarch64-apple-ios` (64-bit ARM physical devices), iOS 15 or later: there is no simulator slice (`x86_64-apple-ios` or `aarch64-apple-ios-sim`) and no XCFramework. The release workflow sets `IPHONEOS_DEPLOYMENT_TARGET: "15.0"` for the Rust build and compiles the Swift wrapper with `-target arm64-apple-ios15.0`; the device harness (`bindings/ios/example/README.md`) also targets iOS 15 or later.

Each release tag carries `save-relay-<version>-aarch64-apple-ios.zip` (`.github/workflows/release.yml`). Verify it against `SHA256SUMS` before unzipping:

```sh
shasum -a 256 -c --ignore-missing SHA256SUMS
```

Inside the zip:

| Entry | What |
|---|---|
| `lib/libsave_relay.a` | static library for `aarch64-apple-ios` (`--no-default-features --features ffi`) |
| `include/save_relay.h` | the C interface header |
| `bindings/ios/SaveRelay.swift` | the Swift wrapper (`SaveRelay`, `SaveRelayKeychain`, `SaveRelayCredentials`, `SaveRelayNetwork`, `SaveRelayRequest`, `SaveRelayResponse`) |
| `bindings/ios/SaveRelayLifecycle.swift` | the lifecycle helper (`SaveRelayLifecycle`, see [Background tasks](#background-tasks)) |
| `bindings/ios/module.modulemap` | Clang module `SaveRelayC` importing `../../include/save_relay.h` |
| `LICENSE`, `NOTICE` | save-relay's licence and third-party notices |

### Xcode setup

1. Add `bindings/ios/SaveRelay.swift` to the app target (and `bindings/ios/SaveRelayLifecycle.swift` for the lifecycle helper) and add `lib/libsave_relay.a` under **Frameworks, Libraries, and Embedded Content**.
2. Set **Import Paths** (`SWIFT_INCLUDE_PATHS`) to the extracted `bindings/ios` directory. Keep `module.modulemap` and `../../include/save_relay.h` at the release zip's original relative paths so `import SaveRelayC` resolves.
3. Build for a physical arm64 device.

To build the static library from source instead:

```sh
IPHONEOS_DEPLOYMENT_TARGET=15.0 cargo build --locked --release --lib --target aarch64-apple-ios --no-default-features --features ffi
```

A source build without the release workflow's Google Actions secrets has no Google Drive client secrets embedded (`src/clients.rs`) and cannot sign in to Google Drive.

### Interface version check at start-up

Before creating a `SaveRelay` instance (which calls `save_relay_init`), check that the linked library matches the wrapper (`docs/adr/0007-compatibility-rule.md`):

```swift
precondition(SaveRelay.interfaceVersion() == SaveRelay.expectedInterfaceVersion) // 1
```

If the app uses the game-file installer, also check `relay.nativeGameFilesVersion() == SaveRelay.gameFilesVersion` (`7`).

## Host callbacks and lifetime

Create **one** `SaveRelay` instance for the life of the app and check `relay.isReady` (or `relay.initialized`) after initialization:

```swift
let relay = SaveRelay(
    home: appSupport.path,
    data: appSupport.appendingPathComponent("relay-data").path,
    config: appSupport.appendingPathComponent("relay-config").path,
    credentials: SaveRelayKeychain(),
    network: myNetwork
)
precondition(relay.isReady, relay.initialized) // refused with "busy" during a download
```

- **Host lifetime.** The native library keeps the active `SaveRelayHost` until replaced, and `save_relay_init` refuses replacement with `"busy"` while a game-file download runs. Inside `SaveRelay.swift`, accepted host boxes stay retained for the life of the process so in-flight calls never touch freed memory.
- **Callbacks return normally.** `include/save_relay.h` forbids unwinding across Rust frames (no Objective-C exception, C++ exception, or `longjmp`). Swift functions passed through `SaveRelayCredentials` and `SaveRelayNetwork` are non-throwing and already satisfy this rule.
- **Threading.** Every `SaveRelay` method may block on disk or network: call them off the main thread. Only `gameFilesProgress()` and `gameFilesCancel()` return immediately and are meant to be called from another queue while `gameFilesDownload` runs.

### Network callback (`SaveRelayNetwork`)

Implement `SaveRelayNetwork.respond(to request: SaveRelayRequest) -> SaveRelayResponse?`. Return `nil` on a connection, DNS, TLS, or timeout failure; return a `SaveRelayResponse` for any HTTP status code. `bindings/ios/example/RelayCheck.swift` shows a synchronous `URLSessionDataDelegate` adapter (`CheckTransfer`) for HTTPS save sync; production apps and game-file downloads must follow the rules in `include/save_relay.h` and `SaveRelay.swift`:

- **Do not follow redirects.** In `urlSession(_:task:willPerformHTTPRedirection:newRequest:completionHandler:)`, call `completionHandler(nil)`. The core judges 3xx responses itself; following a redirect can rewrite WebDAV methods (`PROPFIND`, `PUT`) or send `Authorization` to another host.
- **Preserve headers and disable transparent decompression.** Forward all request headers (including `Range` and `If-Match`), send `Accept-Encoding: identity`, and return the response's headers (especially `Content-Range`, `ETag`, and `Dropbox-API-Result`) untouched.
- **Honor `request.maxResponseBytes`.** When `maxResponseBytes > 0`, read at most `maxResponseBytes + 1` bytes, stop reading, and still hand those bytes back in `SaveRelayResponse` rather than returning `nil`. `save_relay_http_respond` refuses any body longer than `maxResponseBytes` and records it as too large (`range_unsupported` for a range response or `manifest_invalid` for a manifest) instead of retrying it as a dropped connection. (Note: `RelayCheck.swift`'s test-only `CheckTransfer` cancels on overflow as a transport failure because it only runs save sync.)
- **No secret logging.** Never log `Authorization` headers, cookies, tokens, or request/response bodies.

### Credentials callback (`SaveRelayCredentials`)

Implement `secret(for:)`, `setSecret(_:for:)`, and `deleteSecret(for:)`, or use `SaveRelayKeychain` below.

- **Mid-call token rotation.** `setSecret(_:for:)` is called not only during `setup` and `signInFinish`, but also mid-call during `pull`, `push`, `checkpoint`, `status`, or game-file calls whenever Google Drive or Dropbox rotates a refresh token, before the library uses the new access token. Returning `false` stops the call with error code `"token_not_stored"` (class `"fatal"`) so the rotated token is never lost silently.

## Keychain credential store (`SaveRelayKeychain`)

`bindings/ios/SaveRelay.swift` provides `SaveRelayKeychain`, a ready-made `SaveRelayCredentials` backed by the iOS Keychain (ported from ACNH-Universal's iPad player `KeychainStore`, commits `51194102` and `e25ff5a7`; not yet verified on an iOS device in this repo).

- Stores one `kSecClassGenericPassword` item per account under `service` (default `SaveRelayKeychain.defaultService`, `"save-relay"`).
- Sets `kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly` on both `SecItemAdd` and `SecItemUpdate`:
  - Credentials remain readable during background pushes after the first unlock since boot, even while the device is locked.
  - Items do not migrate in backups to another device; a restored device signs in again.
  - Before the first unlock after a reboot, `secret(for:)` returns `nil`, which the library treats as not signed in.
- `deleteSecret(for:)` treats `errSecItemNotFound` as success.
- Credentials stay in the Keychain only and are never written to files or logs.

## Folders

Keep all paths inside the app's private container (for example under `FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]`):

- Save-relay's `home`, `data`, and `config` folders (and optional `documents`) separate from the game's `savesDir`.
- For game-file downloads, separate `destDir` and `stateDir` on the same volume, neither inside the other, and neither inside a saves folder (`include/save_relay.h`). `destDir` may contain a saves subfolder only when no manifest path lands in or above it.

## Sign-in

- **Nextcloud:** call `setup(server:user:password:device:root:)` off the main thread. The password goes only to `setSecret(_:for:)`.
- **Google Drive / Dropbox:** call `signInStart(service:redirectUri:device:root:)` (`"gdrive"` or `"dropbox"`), open `data.url` in the app's browser session (PKCE), and pass the returned redirect URL to `signInFinish(redirectUrl:)`. If `signInFinish` fails with `server_unreachable` or `server_error`, the pending sign-in is kept so the app can retry with the same redirect URL.
- **Account status and sign-out:** `accountStatus()` reads local config only (`configured`, `service`, `account`) without touching the Keychain or network. `signOut()` deletes credentials via `deleteSecret(for:)` before clearing config, leaving saves untouched.

## When to pull, checkpoint, and push

Follow the phone lifecycle (`SPEC.md` Q11 as amended by owner ruling 2026-12-05, "Keep the lock until quit"; `include/save_relay.h`; `bindings/ios/SaveRelay.swift`). Run them off the main thread, except the final push, which holds the terminating thread for a bounded time. Two calls for one game serialize through a per-game lock: the second waits up to 10 seconds, then answers `busy`.

| Moment | Call | Notes |
|---|---|---|
| Before Play | `pull(manifestJson:savesDir:resolve:)` | Run on a background queue before starting the game. `conflict`: ask the player, then call `pull` again with `"keep-server"` or `"keep-local"`. `held`: show `data.held` and offer Wait (poll `status` until `held` is `null`) or Play anyway (`pullAnyway`). After an in-step result, attempts to write this device's open-elsewhere mark; inspect `data.message` for bookkeeping failures. |
| App moves to background while game keeps running | `checkpoint(manifestJson:savesDir:resolve:)` | Uploads saves without clearing this device's open-elsewhere mark or play session (`#364`). Another device still sees the game as open here. |
| App terminates (`applicationWillTerminate`) | `pushBounded(manifestJson:savesDir:resolve:timeoutMs:)` | Runs `push` on a worker thread and waits up to `timeoutMs` (default `3000`, must be `> 0`) so termination does not hang (`#365`). Returns `data.state`: `"done"` (with the `push` report), `"late"` (still running while the process lives, `push_waiting` stays raised), or `"taken"` (another final push is already running). |
| Explicit in-app quit | `push(manifestJson:savesDir:resolve:)` | Clears this device's open-elsewhere mark and play session on success. Do not `checkpoint` afterwards until the next Play's pull: a checkpoint writes the mark back. With the lifecycle helper, call its `quit()` instead ([Background tasks](#background-tasks)). |
| Next launch after an interrupted push | `status(manifestJson:savesDir:)` / `pull(...)` | `push`, `checkpoint`, and `pushBounded` attempt to raise a durable `push-waiting/<game>.json` marker before sending and clear it once saves are in step. `status` reports `data.push_waiting`. The next `pull` uses normal sync rules: local-only changes upload, divergent changes conflict, and another device's mark can return `held`. The marker does not override those rules. |

- **Slots:** There is no slot parameter in the Swift wrapper. Put `<game id>-slot-<n>` (`n` from 1 to 10; 64 characters max including `-slot-<n>`) in `manifestJson`'s `id`, pass that slot's folder as `savesDir`, and pass the same suffixed id to `history(game:)` (`#313`).
- **History and restore:** `history(game:)`, `restore(manifestJson:savesDir:entry:)`, and `whereOpen()`.

## Background tasks

`bindings/ios/SaveRelayLifecycle.swift` wraps the lifecycle calls above in UIKit background tasks. It is built and tested in CI only; **it is not verified on a device**, so how much time iOS grants, and whether a push finishes in it, is not known.

```swift
let lifecycle = SaveRelayLifecycle(
    relay: relay, tasks: UIKitBackgroundTaskSource(application: .shared),
    game: "example-game", manifestJson: manifest, savesDir: saves.path)
```

| App moment | Helper call | What it does |
|---|---|---|
| Before each Play | `pull(resolve:)`, `pullAnyway(resolve:)` | The wrapper's calls, run on the helper's serial worker after anything already queued there, so a pull for the next Play waits for a quit push that has not finished. The call holds your thread until the pull has answered: call it from a background queue, not the main thread. It may be called from a `quit` or `syncNow` completion: it then runs at once, and a quit push still queued is sent just before it. The helper calls nothing below until one has answered `ok` with `noop`, `adopted`, `pulled` or `pushed`. A new pull stops the sending again until it has answered so (`held`, `conflict`, `offline` and errors do not); when pulls overlap, the last one to run decides. |
| `didEnterBackgroundNotification` | `didEnterBackground()` | Returns at once; `checkpoint` runs on the helper's serial worker inside a background task. |
| `willEnterForegroundNotification` | `willEnterForeground()` | Returns at once; `remark` on the worker. |
| Explicit in-app quit | `quit(completion:)` | Returns at once; `push` on the worker inside a background task, after anything already queued there. Nothing more is sent until the next successful pull, and a pull made after this call runs after the push. `false` when no game was running. `completion` runs on the worker queue. |
| `applicationWillTerminate` | `willTerminate()` | `pushBounded(timeoutMs: 3000)` on the calling thread, inside a background task that ends on any answer. Nothing is sent after it. |
| A "Sync now" button | `syncNow(completion:)` | `checkpoint` on the worker inside a background task, one at a time; `false` when refused. `completion` runs on the worker queue. It gets `nil` when the checkpoint was not sent, because the game was quit, the app is ending or a new pull started before its turn. Do not show `nil` as saved: a new pull that answered `held`, `conflict`, `offline` or an error sent nothing. |

The helper sends only while a game is running: from a pull that left the saves in step until `quit()`, `willTerminate()` or the next pull. **Quit through the helper, not with `relay.push` directly.** `push` clears this device's open-elsewhere mark; if the helper still took the game for running, its next checkpoint would write the mark back and other devices would be told the game is open here. After `quit()` (or before any successful pull) backgrounding, the foreground mark retry, `willTerminate()` and `syncNow` call nothing.

**Pull for the next Play through the helper too, not with `relay.pull` directly.** The helper's pull waits on the worker for a quit push still queued there. A `relay.pull` on another thread can run before that push; the push would then clear the open-elsewhere mark and end the play session of the game the pull just started, and other devices would see it as free. The same holds for the next Play after a `relay.push` of your own: wait for it to return first.

Each task is ended exactly once, by the work or by the expiration handler. Expiry ends the task only: it does not stop a call that is running. The helper does not look at the envelopes of `checkpoint`, `remark` or `pushBounded`; a push that did not finish stays marked in `status` (`data.push_waiting`). `quit` and `syncNow` hand their envelopes back. iOS does not promise to call `applicationWillTerminate`, for example when it kills a suspended app.

## Game-file downloads and background limits

- **Layout:** On iOS, `gameFilesPlan(appId:destDir:stateDir:)` and `gameFilesDownload(appId:destDir:stateDir:)` read `game-files/<appId>/ios/manifest.json` and `game-files/<appId>/ios/files/...` (`ios` is chosen by the library via `HostOs::current()`, never from a manifest). If no `ios` manifest exists, the flat rc.3 folder `game-files/<appId>/` is read in place. For an app in its own legacy folder (such as `acnh-universal-game/ios`), call `gameFilesPlanLegacy` and `gameFilesDownloadLegacy`.
- **Progress, pause, and cleanup:** `gameFilesDownload` blocks for minutes to hours. Run it on a background queue, poll `gameFilesProgress()` about twice a second from another queue, and stop it with `gameFilesCancel()`. **Pause is cancel:** there is no separate pause call and no `"paused"` state; cancel keeps resumable checkpoints, and the next `gameFilesDownload` resumes from them. `gameFilesCleanup(stateDir:)` explicitly discards checkpoints and `.part` files. The engine also removes completed, obsolete, corrupt, or identity-mismatched partials. One download runs at a time per process (`"busy"`).
- **Storage and blocked networks:** Check `data.bytes_free` and `data.bytes_to_fetch` from `gameFilesPlan` before starting; running out of device space answers `"storage_full"` (class `"fatal"` until space is freed) and keeps the checkpoint. If a network blocks the service's content host while its API host still answers, the error code is `SaveRelay.errorDownloadHostBlocked` (`"download_host_blocked"`, class `"fatal"`).
- **Read-only install:** `relay.gameFilesDownloadReadOnly(appId:destDir:stateDir:)` downloads as `gameFilesDownload` does and leaves the installed files without write permission (optional `legacyRoot`, `expectBuildIds`, `expectAbi`). Use it for every download, updates included: `gameFilesDownload` keeps the lock only once a read-only download has completed and only while the folder paths stay the same, and iOS can give the app container a new path. To remove the game, give yourself write permission on its folders first. Set `isExcludedFromBackup` on the game folder itself, which is never locked, rather than on the locked files. Not device-verified; see [`assets.md`](assets.md#read-only-install-497).
- **iOS background limits:** Downloads run synchronously on the caller's queue; `pushBounded` starts a worker thread. The library schedules no iOS background tasks of its own, and the helper above covers save sync only, not downloads. iOS background execution is not guaranteed, and the OS can suspend or kill the app during a download or a `"late"` final push. Each resumable chunk is synced before its checkpoint is updated; cancellation during final verification can require fetching the final chunk again. Call `gameFilesDownload` again at the next launch or when iOS grants execution time to continue. Kill and power-loss durability remain unverified on devices.
- **Background `URLSession` downloads (not device-verified):** an app that transfers the files itself hands each finished one to `relay.gameFilesPublishExternal(appId:destDir:stateDir:manifestJson:path:downloadedFile:)` (`#370`), which checks size and SHA-256 and publishes it; see [`assets.md`](assets.md#one-file-the-app-downloaded-370). In `urlSession(_:downloadTask:didFinishDownloadingTo:)`, first move the file to a folder of your own outside the game, state and saves folders (iOS deletes the temporary file when that method returns), then call off the main thread. The library does the check and publication only: the transfer itself, its delegate and its scheduling are the app's.

## Device verification status

`bindings/ios/example/` contains a SwiftUI test harness (`RelayCheck.swift` and `README.md`) for Nextcloud (`#289`), Dropbox and Google Drive (`#401`); it covers all three services and has still not been run on a device. The following have **not** been run or verified on an iOS device in this repo:

- Nextcloud save-sync round trip on an iPhone (`#289`);
- Google Drive and Dropbox browser sign-in (`signInStart` / `signInFinish`) on iOS;
- `SaveRelayKeychain` behavior across device lock, reboot, and backup/restore;
- `checkpoint` and `pushBounded` during real iOS backgrounding and `applicationWillTerminate`, with or without `SaveRelayLifecycle`'s background tasks, and its Sync now;
- game-file downloads, resume durability across real iOS suspension or termination, and `storage_full` / `download_host_blocked` on a device.
