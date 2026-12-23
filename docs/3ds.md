# 3DS and Azahar: proposed transport design

> **Superseded for the 3DS ↔ Azahar on Android route** by [ADR 0005](adr/0005-3ds-direct-to-dropbox.md) (2026-12-05): the console talks to Dropbox directly, with no bridge. The bridge design below stays as the fallback if the console's TLS proof fails (#341).

The save-set contract both sides use (game id, `savedata/` and `extdata/<id>/`, metadata, first sync) is `docs/3ds-layouts.md` (#393).

This is a design for [#300](https://github.com/iannitram/save-relay/issues/300), not a shipped feature. Implementation is tracked by [#319](https://github.com/iannitram/save-relay/issues/319). No real 3DS, emulator, TLS, or account validation has been performed for this proposal. The Android route is the Azahar-Universal link guide below; the console's direct route is "Signing in on the console" to "When devkitPro is down"; the bridge fallback is the last section, ["The bridge fallback (#319)"](#the-bridge-fallback-319).

## Linking save-relay into Azahar-Universal

The Android app in [Azahar-Universal](https://github.com/iannitram/Azahar-Universal) links save-relay from its release asset; no source copy of save-relay is made in the fork. [ADR 0006](adr/0006-fork-azahar-for-3ds-sync.md) is the decision, and [The 3DS save set and layouts](3ds-layouts.md) is the contract both sides follow.

**The release asset.** Pin the first published release after **`v1.0.0-rc.4`** and take its **`save-relay-<version>-aarch64-linux-android.aar`**. Do not pin `v1.0.0-rc.4`: it has no GitHub release, and it lacks the `mirror*` bindings the fork calls. `v1.0.0-rc.3` and earlier have no `.aar`. Check the file against the release's `SHA256SUMS` before use. The asset is arm64-v8a only, and its manifest sets **minimum API level 29 (Android 10)**, so the fork keeps `minSdk = 29` or higher and includes `arm64-v8a` in its ABI filter. In the fork, `src/android/app/save-relay.properties` holds `version`, `url` and `sha256`; release mode downloads the `.aar`, verifies the SHA-256, and uses its `classes.jar` and `jni/arm64-v8a/libsave_relay.so` as they are. The `-PsaveRelayDir=...` path is the fork's local-source development mode, not this release link.

**Calls, in the order the fork uses them.** The `.aar` carries every call the fork needs: the build check found none missing, and `resolveConflict` was added since (#673). The calls are:

| Call | When the fork uses it |
|---|---|
| `SaveRelay.setup(server, user, password, device, root)` | One-time password setup for the chosen service (Nextcloud's WebDAV, or an app password). |
| `SaveRelay.signInStart(service, redirectUri, device, root)` / `SaveRelay.signInFinish(redirectUrl)` | Dropbox or Google Drive browser sign-in: start it, then finish with the redirect the app received. On Android 15+, return the app to the foreground before `signInFinish`. |
| `SaveRelay.pull(manifestJson, savesDir, resolve)` | Before a title starts. Start the game only on `ok` (or when save sync is not set up). `conflict`: ask and pull again with `keep-server` or `keep-local`. `held`: show the other device and offer `pullAnyway`. Offline: retry rather than start on old saves. |
| `SaveRelay.push(manifestJson, savesDir, resolve)` | After the title stops. A successful push clears this device's open-elsewhere mark. Use `pushBounded` when an activity is being destroyed. |
| `SaveRelay.checkpoint(manifestJson, savesDir, resolve)` | When the app goes to the background while the game keeps running: the saves go up, but this device keeps its mark and play session. |
| `SaveRelay.remark(game)` | On resume, before a pull, when `status` reports `data.mark_waiting`: retry the open-elsewhere mark a checkpoint could not write. |
| `SaveRelay.status(manifestJson, savesDir)` | Next start, before a pull: read `data.push_waiting` (a pull then uploads local saves first) and `data.mark_waiting`. |
| `SaveRelay.resolveConflict(reportJson)` | After `conflict`: pass the answer's `data` object. `data` is `keep-server` or `keep-local` (pass it back as `resolve`), or null (ask the player). The shared rule, no network. |
| `SaveRelay.history(game)` | List the server's history of the relay game, newest first. |
| `SaveRelay.restore(manifestJson, savesDir, entry)` | Bring a history entry back as the newest revision; unsynced local changes are kept first as an entry. |

**Nextcloud sign-in (`#669`).** Nextcloud has no browser step. The Save sync screen calls `SaveRelay.setup(server, user, password, device, root)` on a worker thread in place of `signInStart` and `signInFinish`, and `SaveRelay.signOut` clears the sign-in. The library refuses an address that does not start with `http://` or `https://`, and it accepts a plain `http://` address: the app password and the saves then cross that network unencrypted (risk K15 in `ROADMAP.md`). Only the command line warns about it: `save-relay setup` adds a warning line to its text output for a plain `http://` address outside localhost and private addresses (`http_warning` in `src/webdav.rs`). The JSON envelope that `SaveRelay.setup` answers carries no warning, so the app checks the address itself before the call. The Azahar-Universal fork does: it refuses `http://` except for `localhost` and `127.0.0.1`.

**Two-cloud mirror calls (`#732` / X24).** Once a primary cloud is signed in, the fork adds and maintains a second cloud through the same `.aar` (see also `docs/android.md` § Two clouds):

| Call | When the fork uses it |
|---|---|
| `SaveRelay.mirrorSignInStart(service, redirectUri, device = null, root = null)` / `SaveRelay.mirrorSignInFinish(redirectUrl)` | Start and finish browser sign-in for a second cloud (a service different from the primary; `mirrorSignInFinish` writes `mirror.json` without touching `config.json`). On Android 15+, return the app to the foreground before `mirrorSignInFinish`. |
| `SaveRelay.mirrorStatus()` | Read-only two-cloud status for the Save sync screen (`data.primary`, `data.secondary`, `data.games[]`, and `data.pending`). Answers error code `usage` when no second cloud is set up. |
| `SaveRelay.mirrorSync()` | Call off the main thread when the app returns to the foreground (or when the user taps catch-up) to reconcile any games whose second cloud is behind (`data.synced`, `data.pending`). |
| `SaveRelay.mirrorOff()` | Turn off the second cloud (`sign-out --mirror`): removes its credential and `mirror.json` while keeping the primary cloud and local saves intact. |

After `SaveRelay.push` or `SaveRelay.checkpoint` (and `SaveRelay.pull`) when a second cloud is configured, the fork reads `data.mirror.pending` from the returned JSON envelope; when `true`, the second cloud is behind and the fork prompts or runs `SaveRelay.mirrorSync()` once back in the foreground.

**Game-library calls, in order (`#733` / X25).** The fork installs prepared 3DS library entries from whichever configured cloud is reachable (automatically using the mirrored source when both clouds are signed in, X14). The Android library reads and lists the `android` folder, `game-files/<appId>/android/manifest.json` and `files/`, published with `game-files publish <appId> android`; the `3ds` folder holds the console app's split CIA pieces, not the fork's files. The downloaded files are mapped into the fork's games folder:

| Call | When the fork uses it |
|---|---|
| `SaveRelay.gameFilesList()` | What to show: `data.games` (each `app_id` with its `clouds`), `data.unreachable` (clouds that did not answer) and `data.reauth_needed` (clouds that want a new sign-in), off the main thread. One cloud that answers is enough when the other did not answer or wants a new sign-in; an error envelope means that none answered, or that a cloud gave an answer the library cannot use (class `fatal`), even if the other cloud answered. An app with only the flat rc.3 layout or another system's folder is not listed. Google Drive with `drive.file` lists only what this OAuth client published. Since game-files version 5. |
| `SaveRelay.gameFilesPlan(appId, destDir, stateDir)` | Inspect what a download would fetch and check `data.bytes_free` / `data.bytes_to_fetch` before writing anything. |
| `SaveRelay.gameFilesInstalled(appId, destDir, stateDir)` | Offline check (sizes only, safe before showing the library state) for whether `appId` is already installed in `destDir`; use `SaveRelay.gameFilesInstalledWithVerify(appId, destDir, stateDir, verify)` when a full SHA-256 pass is requested. |
| `GameFilesWorker` / `GameFilesDownloadJob` (`SaveRelay.gameFilesDownload(appId, destDir, stateDir)`) | Run the resumable, verified download off the main thread over the mirrored source (`GameFilesDownload.install` / `GameFilesDownload.start` schedules `GameFilesDownloadJob` on Android 14+ or `GameFilesDownloadService` earlier, driving `GameFilesWorker` around `gameFilesDownload`). |
| `SaveRelay.gameFilesProgress()` | Poll from another thread while a download runs (`state`, `app_id`, `files_done`, `files_total`, `bytes_done`, `bytes_total`, `current`). |
| `SaveRelay.gameFilesCancel()` | Pause/stop the running download after the current chunk is durable, keeping checkpoints and `.part` files so a later `gameFilesDownload` resumes. |
| `SaveRelay.gameFilesCleanup(stateDir)` | Discard checkpoints and `.part` files in `stateDir` when abandoning an incomplete download (never touches `destDir`). |

Removing an installed game in the fork deletes **only** its install folder (`destDir`) and **never** touches saves (`savedata/` or `extdata/`).

**Game id and folders.** Every synced title is one relay game, `3ds-<title id>`, with the title id as 16 lowercase hex digits (`3ds-00040000e00abc00`); only application titles (high half `00040000`) get one. Save data is `savedata/<path>` and extdata is `extdata/<extdata id, 8 lowercase hex>/<path>` in the set. On Azahar under the Storage Access Framework user folder:

- save data: `sdmc/Nintendo 3DS/<32 zeros>/<32 zeros>/title/00040000/<title id low>/data/00000001/<path>`;
- extdata: `sdmc/Nintendo 3DS/<32 zeros>/<32 zeros>/extdata/00000000/<ID, 8 hex>/user/<path>` (match the folder without regard to case, write upper case).

Archive metadata (`data/00000001.metadata`, and the extdata folder's `metadata`, `icon` and `boss/`) never goes in the set. A pull into a title that lacks the save's metadata is refused with "start the game once". The extdata id rule, the pending extdata retry and the full mapping are in [The 3DS save set and layouts](3ds-layouts.md).

**Conflicts: newest wins, the older copy is kept.** The 3DS route has one rule, `threeds::tie`: the newest copy wins, the older copy remains a restorable backup, and a tie goes to the service's copy. On a first sync with no last-synced record the service's copy is preferred and the local copy goes to the backups. When `pull`, `push` or `checkpoint` reports `conflict`, the fork passes the report's `data` to `SaveRelay.resolveConflict` (`save_relay_resolve_conflict` in C), sends the `keep-server` or `keep-local` it answers back as `resolve`, and asks the player only on null; it must not invent its own policy. The losing copy stays in history and can be brought back with `restore`. See [ADR 0006](adr/0006-fork-azahar-for-3ds-sync.md) and [The 3DS save set and layouts](3ds-layouts.md).

**No game data.** No game files, saves from real games, `boot9.bin`, `movable.sed`, `seeddb.bin`, `aes_keys.txt`, seeds or other keys or dumps go into the fork, this repo, a PR, CI, a release, a log or an issue. Tests and build checks use invented title ids (unique ids `0xE00000` to `0xEFFFFF`) and synthetic bytes only. The owner's own dumps stay on the owner's storage for the device gate.

**Fork state and open issues.** The fork's ROADMAP (at its `master`, `9d3bb72`) records as merged: the save map ([#23](https://github.com/iannitram/Azahar-Universal/issues/23)), the Nextcloud WebDAV host ([#30](https://github.com/iannitram/Azahar-Universal/issues/30)), the sync-hook follow-ups ([#26](https://github.com/iannitram/Azahar-Universal/issues/26), [#31](https://github.com/iannitram/Azahar-Universal/issues/31), [#32](https://github.com/iannitram/Azahar-Universal/issues/32)), the sync hooks themselves ([#4](https://github.com/iannitram/Azahar-Universal/issues/4), closed, with [PR #25](https://github.com/iannitram/Azahar-Universal/pull/25) among its sync PRs; someone with fork access confirms that PR reads MERGED), the Dropbox sign-in and sign-out ([#27](https://github.com/iannitram/Azahar-Universal/issues/27), closed), the conflict rule and backups ([#6](https://github.com/iannitram/Azahar-Universal/issues/6), closed), the background checkpoint ([#12](https://github.com/iannitram/Azahar-Universal/issues/12), closed), the design pass ([#10](https://github.com/iannitram/Azahar-Universal/issues/10), closed 2026-12-18 at 2800x1752 and 1080x2400, fixes in fork PRs #75, #76 and #78), the Nextcloud sign-in ([#29](https://github.com/iannitram/Azahar-Universal/issues/29), closed; live container check on 2026-12-18), Wave 3 PRs #62 to #66, the Android CI (`android-fork.yml`, jobs `android` and `android-linked`) and the upstream-sync guide (`docs/upstream-sync.md`). The second upstream sync is merged ([PR #84](https://github.com/iannitram/Azahar-Universal/pull/84)). The two-cloud mirror (`#732` / X24, fork PR #68) and the Game Library install (`#733` / X25, fork PR #67) are merged on the fork's `master`; their Galaxy Tab S12+ check is owed under X27. Still open in the fork: the published `.aar` pin ([#2](https://github.com/iannitram/Azahar-Universal/issues/2) and [#8](https://github.com/iannitram/Azahar-Universal/issues/8), save-relay [#683](https://github.com/iannitram/save-relay/issues/683)), and the device gate ([#9](https://github.com/iannitram/Azahar-Universal/issues/9)). Merged since, at the fork's `master` `53ebea6`: the fork settles conflicts through `resolveConflict` and its own newest-wins comparison is gone (save-relay [#673](https://github.com/iannitram/save-relay/issues/673)), its Game Library lists what is published through `gameFilesList` (save-relay [#733](https://github.com/iannitram/save-relay/issues/733)), both in [PR #86](https://github.com/iannitram/Azahar-Universal/pull/86), and it calls `remark` on resume (save-relay [#676](https://github.com/iannitram/save-relay/issues/676), [PR #85](https://github.com/iannitram/Azahar-Universal/pull/85)). The fork's CI passed on PR #86. These three issues stay open for the check on a real device, which has not been run.

## Signing in on the console

Under [ADR 0005](adr/0005-3ds-direct-to-dropbox.md), the 3DS console app talks to Dropbox directly without a bridge. Because the console has no usable browser for OAuth, `3ds/src/signin.rs` (#619) implements a host-testable Dropbox OAuth 2.0 + PKCE (`S256`) sign-in core built on save-relay's existing `src/oauth.rs` helpers (`DROPBOX`, `authorize_url`, `finish_code`):

1. **Start (`signin::start`):** generates 32 random bytes for the PKCE verifier (43 unreserved base64url characters), its `S256` challenge, a random `state`, and the Dropbox authorization URL for save-relay's App folder scope (`account_info.read files.metadata.read files.metadata.write files.content.read files.content.write`) with `token_access_type=offline`, no `redirect_uri`, and no verifier or client secret in the URL.
2. **QR payload and link (`signin::qr_payload`, `signin::short_link`):** `qr_payload` returns the exact UTF-8 URL bytes for the console screen layer (a separate issue) to encode as a QR code, without pulling a QR rendering dependency into `3ds/`. `short_link` returns the same URL unchanged because save-relay does not use a third-party URL shortener in the sign-in flow.
3. **Approve and enter the code:** the person scans the QR code (or opens the link) on a phone, approves access to the save-relay App folder on Dropbox, and types or pastes the resulting authorization code on the console.
4. **Exchange and atomic token storage (`signin::finish`, `signin::TokenStore`):** `finish` exchanges the code and PKCE verifier through `save_relay::oauth::finish_code` over the caller's `Transport` (`CurlTransport` on the console). Only the refresh token is persisted on disk, written atomically to a sibling temp file in the same folder, flushed/synced, and renamed into place (`0600` on Unix hosts, `0700` for newly created folders; on the console's FAT32 SD card there are no Unix permission bits and the app asks for none, so protection relies on Dropbox's App folder scope and revocation from Dropbox or sign-out). A refused, empty, or expired code writes no token file; a half-written temp file or truncated target file is never read back as a token; when the token file is absent, a whole copy left by an interrupted write is put back; nothing logs the code, verifier, or any token.

### Google Drive: the device-code flow (X19)

The console signs in to Google Drive with no browser too, through the device-code flow save-relay already uses for Steam's Game Mode: `3ds/src/drive_signin.rs` (X19, superseding the Drive half of #398; the Nextcloud half is below) is built on save-relay's `src/oauth.rs` helpers (`GOOGLE`, `start_code`, `finish_code_with_sleep`) with the "TVs and Limited Input devices" client `save_relay::clients::GOOGLE_DEVICE` and the `drive.file` scope only:

1. **Start (`drive_signin::start`):** asks Google's device endpoint for a device code and returns the `DriveSession`: the short user code to show on the console screen, the page (`https://www.google.com/device`) and its exact bytes as a QR payload (`qr_payload`, the same rule as Dropbox; the console screen layer renders it, and this crate pulls in no QR dependency), and when the sign-in expires.
2. **Approve on a phone:** the owner opens the page on a phone, types the code, and approves the narrow `drive.file` access (only the files this app created, never the rest of the Drive).
3. **Poll and store (`drive_signin::finish`):** polls the token endpoint every interval seconds through the caller's sleep until the person approved, was refused, or the code expired, then stores only the refresh token, alone, through the same `signin::TokenStore` (the same atomic write and framing) in its own file `sdmc:/3ds/save-relay/gdrive.token` (`drive_signin::DRIVE_TOKEN_PATH`), beside, never inside, the Dropbox token file. An expired session, a refusal, or a reply without a refresh token is `Error::SignInFailed` and writes no file; nothing logs the device code or any token.

To revoke: remove save-relay's access at [myaccount.google.com](https://myaccount.google.com/) under Third-party access, or delete the token file on the SD card.

### Nextcloud: an app password (#398, after 1.0)

Built and host-tested, **not run on a console**; it stays after 1.0 (SPEC.md). `3ds/src/nextcloud_signin.rs` takes the server address, the user name and an app password made in Nextcloud, typed on the console keyboard (no QR entry). Only `https://` is accepted, private addresses included, and the address may not carry a user name, a query, a fragment or control characters; these are refused before any request. A depth-0 `PROPFIND` of the account's files root must answer before anything is stored, so a wrong password or address, or a certificate that does not check out, stores nothing. The three values go into one file, `sdmc:/3ds/save-relay/nextcloud.token`, written and read by `signin::TokenStore`'s atomic write and framing, under the same SD-card rules (#880): when a power loss cuts a replace short, the newest whole copy beside it is put back the next time the app reads the sign-in. Error texts and logs name neither the server, the user name nor the password.

**The app password on the SD card can be read by anything that runs on the console**, and by anyone who has the card: the FAT32 card has no permissions. Sign-out (`X`) deletes the file and any copy beside it (`.nextcloud.token.tmp`, `.nextcloud.token.old`); revoke the app password in Nextcloud to end its access. One trace stays after sign-out: an unsalted SHA-256 of the server address and user name in `data/3ds-records-services.json`, which lets the next sign-in to the same account keep its last-synced records. It does not hold the app password, but someone with the card can use it to confirm a guessed address and user name. To remove it, delete that file and the folder `data/last` together while signed out; the next sign-in then starts fresh. Not the file alone: a card without it is taken for one from before the file, and a Dropbox or Google Drive sign-in would trust the old records.

A file that cannot be read (cut off, or edited to an address `NextcloudAccount` refuses) may still hold the app password. The Nextcloud row then says **File unreadable**, and `X` deletes the file whether or not another cloud is signed in. The notice about it is shown once, when the file is found, so a sync's own result stays on screen.

**Switching services starts fresh on the console (#398).** The last-synced records under `data/last` say which revision of a service's entries the console holds; they mean nothing on another service, where an older save can carry a higher revision number. `App::match_records_to_services` therefore keeps the services the records came from in `data/3ds-records-services.json` (`dropbox`, `gdrive`, or `nextcloud:` and a hash of the server address and user name; Dropbox and Google Drive carry no account, because the console holds only their refresh tokens). When none of the signed-in services is in that file, it drops the last-synced, session, waiting and pending records of every title before anything is compared, after `finish_interrupted_syncs` has settled a sync cut short. A card whose records predate the file keeps them for Dropbox and Google Drive and drops them for Nextcloud. Signing out and in again to the same service keeps the records, and so does adding the second cloud of a mirror or signing out of one of two. If the records cannot be dropped, nothing syncs until they are. The file is flushed to the card before it is renamed into place. When the card will not read it, nothing is dropped and nothing syncs until it can be read; a file that is there but damaged names no service, so the console starts fresh and writes a new one.

After a switch each title is compared as on a console that never synced it: equal saves are adopted, and different ones are a conflict settled by the first-sync rule (`threeds::tie`: the service's copy is taken). The console's save goes to the new service's history, and the notice names the entry to restore. Saves are not copied from the old service (SPEC.md, Won'ts). To keep the console's saves, switch while the new service holds no save of those titles and push from the console first.

Titles push and pull through the same `sync::push_title` and `sync::pull_title` as one Dropbox or Google Drive cloud, over save-relay's `WebDav`, with the same conflict rule and rollback. Nextcloud syncs alone: it is never mirrored, `clouds.json` refuses it beside another cloud, and with both kinds of sign-in file on the card nothing syncs until one is signed out. Game installs from Nextcloud are not built. A server with a private or self-signed certificate is refused by design (the console trusts the bundled Mozilla list only). The TLS proof app does not probe a Nextcloud host: the proof against the owner's server and a round trip on the device are still to do.

### Syncing saves across both clouds (X22)

When both Dropbox and Google Drive are signed in on the console, `3ds/src/sync.rs` (X22, #730) mirrors each title's saves across both clouds through `save_relay::mirror::run`:

- **Writing on the SD card (`save_relay::local::card_rules_apply`, #880):** the console is in Rust's `unix` family, but by a reading of libctru v2.7.0 and the standard library its card has less: no `chmod` or `fchmod`, a folder cannot be opened to flush it, a rename onto a name that exists may be refused, and there are no file locks and no file times. There the app and the core ask for none of these: no file mode is set; the core's local records are a temporary file, a flush and a rename, not `craft_atomic`; no file lock is taken (the lock file is still made; the app is one copy that syncs one title at a time); a download keeps no modified time. Every file that is replaced goes through `local::rename_replacing`: the old file is moved to `.<name>.old`, the new one renamed into place, and the old one removed, or put back when that rename fails. A power loss between the two renames leaves no file under the real name, with the old content in `.<name>.old`. For a token file, `nextcloud.token` included, the app puts the newest whole copy back the next time it reads the sign-in, and deletes the other (`signin::TokenStore::load`); for any other file nothing reads it back, and the next replace of that file removes it. Off the console none of this applies. Host tests turn these rules on; none of it has run on a console.
- **Cloud selection (`sdmc:/3ds/save-relay/clouds.json`, `sync::SDMC_CLOUDS_PATH`):** `CloudsSettings` (`format: 1`, `primary`: `"dropbox"`, `"gdrive"` or `"nextcloud"`, `dropbox: bool`, `gdrive: bool`, and `nextcloud: bool`, left out while off) records which clouds are enabled and which is primary (`ConsoleCloud::pair` orders the two `Remote` backends into a `mirror::run::Pair`). It is written atomically via a sibling temp file, sync, and rename, and **never** stores a token or secret: any JSON carrying token/secret keys (`token`, `refresh`, `access`, `secret`, `password`, `code`, `verifier`) or unknown fields is refused with `Error::StateInvalid`. Refresh tokens stay alone in `sdmc:/3ds/save-relay/dropbox.token` and `sdmc:/3ds/save-relay/gdrive.token`.
- **Push to both (`sync::push_title_mirrored`):** stages the title's save data and extdata dated `saved_at`, runs `mirror::run::push_mirrored`, settles any both-changed conflict through `threeds::tie::resolve_conflict`, replicates both the winning state and any conflict-loser backup entry across both clouds, and writes the winning copy back into the console's archives when the service wins. If the second cloud is unreachable, the push succeeds via the reachable cloud and marks the title in `LocalStore::mirror_pending` so `sync::retry_title_pending` catches the second cloud up once it returns.
- **Pull from either (`sync::pull_title_mirrored`):** reconciles best-effort first, pulls from the primary or falls back to the secondary when the primary is unreachable (`Mirrored::served_by`), stages first, commits each modified archive once, and restores every archive in memory (along with local sync records and any newly written mark) if any write, delete, or commit fails (#666).

### What was not run on a real console

- Only host unit and integration tests have been run (`cargo test --manifest-path 3ds/Cargo.toml`), using `save_relay::fake::FakeDropbox`, `save_relay::fake::FakeDrive`, and local temporary folders, plus CI compilation for `armv6k-nintendo-3ds` in the `threeds-console` job.
- **Not run on a real Nintendo 3DS or New 3DS XL.**
- Not exercised over `CurlTransport` on real hardware with a live TLS handshake to `api.dropboxapi.com` or `oauth2.googleapis.com`, nor against a live Dropbox or Google account.

## Publishing a game for the console

The console app installs games from the cloud (roadmap X16; the installer itself is X20). A 3DS card is FAT32, which holds no single file over 4 GiB, and the console's installer wants resumable, individually verified pieces, so a game's CIA is cut into pieces before it is published. `save-relay 3ds pack` splits one CIA into `title.cia.000`, `title.cia.001`, ... of `--piece-mib` each (default 256; a piece is at most 2 GiB, so it always fits), hashes each piece with SHA-256 and writes `install.json` beside them. The tool does no cryptography and reads no keys: it does not build a CIA from a cartridge dump — that conversion needs keys and is made outside this repo.

The steps, on the owner's computer:

1. Cut the CIA into pieces and write `install.json` into a fresh (or empty) folder:

   ```sh
   save-relay 3ds pack game.cia --title-id 00040000e00abc00 --version 0 --out prepared
   ```

   `--title-id` is the title's 16 hex digits, `--version` the title version to record, and `--install-bytes` may name the size the console checks its free space against (the CIA's own size when left out, the conservative figure).

2. Publish the folder to both clouds (the `3ds` folder token is #723; `--mirror` is X13):

   ```sh
   save-relay game-files publish the-game 3ds --folder prepared --mirror
   ```

The published layout is the game-files one under the `3ds` folder:

```text
game-files/<app>/3ds/manifest.json
game-files/<app>/3ds/files/install.json
game-files/<app>/3ds/files/title.cia.NNN
```

`manifest.json` lists every piece with its size and SHA-256, so the console's installer fetches each piece in a resumable way and verifies it before installing.

## Installing a game

Under the same direct-to-service route (ADR 0005), the console app installs a published game from the owner's own service with a small installer of its own, `3ds/src/install.rs` (X20, X21, #728). The 3DS cannot use `gamefiles::engine` (it needs Unix file calls the console does not have), so this core sits over the same `GameSource` the three clouds already implement — including the `MirrorSource` that reads "either cloud" (X14) — and over an `InstallTarget`, the console's install service behind a trait (X21). It does not touch the console's real title install here; that is a separate issue.

1. **Plan (`install::plan`).** The game must be published: `game-files/<app-id>/3ds/manifest.json` must exist (X16 writes it last, so it is the "complete" marker), and the document is `game-files/<app-id>/3ds/files/install.json` (the format X16 writes: title id, version, installed size and a piece list of name, size and SHA-256). Pieces are `game-files/<app-id>/3ds/files/<name>`. From the documents alone it computes `need_bytes = sum(piece sizes) + install_bytes + FREE_MARGIN` (8 MiB), then refuses, before a byte is fetched: an installed version `>=` the document's version (`AlreadyInstalled`; an older installed version proceeds as an update), then a card without `need_bytes` free (`NoSpace`).
2. **Resumable, verified download.** Each piece is fetched in small ranges from the length already on the card into `staging/<name>.part` (a dropped connection resumes inside the piece), hashed as it arrives, and renamed to `staging/<name>` only when its SHA-256 matches the document. A mismatch removes the `.part` (`Corrupt`), a source error keeps it (`Source`), a piece already named `staging/<name>` is not fetched again, and `stop` ends the run `Cancelled` at the next piece boundary with the pieces kept.
3. **One install, then cleanup.** Only once every piece is verified on the card is the install begun (`begin`), and the pieces are read in order in small buffers and streamed into `write`. A `write` or `finish` error calls `cancel` exactly once, returns `Target`, and keeps the verified pieces for the next try. On success the pieces are deleted.

### What was not run on a real console

- Only host unit and integration tests have been run (`cargo test --manifest-path 3ds/Cargo.toml install` and `cargo test --manifest-path 3ds/Cargo.toml app`), with in-memory or fake `GameSource` and `InstallTarget` implementations over invented bytes.
- The console's real install target (`3ds/src/ctr_am.rs`, X21, #729: `CtrTarget` over libctru's AM service and `FSUSER_GetSdmcArchiveResource`) is compiled in the `threeds-console` CI job only and **has not been run on a real 3DS console**: no game has been installed by it. SD-card installs only, never NAND. Before any byte reaches the install service the CIA's own title id is read from its start (`ctr_am/cia.rs`, host-tested) and a CIA that is not the title `install.json` named is refused.

## Console screens and controls (#624, #731, X23)

`3ds/src/app.rs` implements the console app's host-testable state machine and pure character-grid screen renderer (zero `ctru` dependencies) for the 400x240 top screen (`50` columns x `30` lines) and 320x240 bottom screen (`40` columns x `30` lines, 8x8 console font), while `3ds/src/ui.rs` (`#[cfg(target_os = "horizon")]`) is the thin `ctru-rs` input and drawing shell (`Console`, `Gfx`, `Hid`, `Apt`, `Soc`, `RomFS`, `SoftwareKeyboard`) driving `App` over `CurlTransport`, `CtrConsole`, and `CtrTarget`. Wi-Fi only; there is no background sync.

- **Tabs and global controls:** `L` / `R` cycles between **Titles**, **Library**, and **Settings**; `START` exits to the Homebrew Launcher.
- **Titles (`#624`):**
  - Lists application titles whose SD save/extdata archives the console can open (`sync.rs`), with skip-listed titles (`skip.rs`) marked `[skip] <name> (unavailable)` and showing their skip reason.
  - Shows a detail panel for the selected title: title ID (for example `00040000e0123400`), sync state (`in sync`, `newer on this console`, `newer on service`, `both changed`, `offline`, or `not signed in`), last device, `last pushed`, and `last pulled`.
  - `A` or `X` pushes the selected title; `Y` pulls it; `SELECT` refreshes cloud status; `B` cancels an in-progress transfer between steps before any archive commit, pairing with `pull_title` / `pull_title_mirrored`'s all-or-nothing staged rollback so cancelling never leaves a partial save.
  - A pull stages the console's own files before the engine runs, so progress not yet synced is uploaded or weighed against the service's copy and never just replaced, whichever request fails.
  - The console keeps no time for a save. The app remembers each title's save hash and when it last saw it (`sdmc:/3ds/save-relay/data/3ds-save-seen.json`, `seen.rs`), and dates a changed save to that last sight: the latest time it is certain to be newer than. So the console's copy wins only over a service copy pushed before the app last saw the old save; with no record of the title, or a clock that is unset or was set back, the service's copy wins and the console's goes to `history/`. Saves are read, and so noted, when the title list refreshes while signed in, and at each sync.
  - When a pulled set cannot be written to the console (extdata not opened yet, `B` pressed late, a failed write), the archives and the local sync records are put back, after a push as after a pull, so the next sync meets the same choice.
  - Before each sync the app keeps the title's local sync records on the card (`sdmc:/3ds/save-relay/data/3ds-sync-unfinished/<game id>.json`) and removes the file when the sync ends. The file also holds the hashes of the save the console held when the sync began, and is never rewritten: on the console a rename over an existing file is a delete and a rename, and a power loss between the two would lose the record. Right before the first write into an extdata archive the app puts an empty mark beside it (`<game id>.writing`); a write-back with no extdata leaves no mark. A file still there at the next sync of that title or at a title refresh means the console lost power or the app was closed part way (`sync::finish_interrupted_syncs`). The last-synced record is then compared with the save the console held when the sync began and with the save it holds now:
    - It describes the save from before the sync: the sync had uploaded the console's own save and the record is right. It is kept, so later play is a plain push, and after a sync on two clouds the title is recorded as pending so the other cloud is caught up.
    - It describes the save the console holds now: the service's copy was written and committed, and only the removal of the file was missed. The record is kept in the same way.
    - Otherwise the records from before the sync are put back, so a save that was never written to the console is not taken for a synced one. If the mark is there and the console's extdata is not what it was before the sync, the save may be a mix nobody played: an extdata write takes effect at once, save data only at its commit. The title is then noted in `sdmc:/3ds/save-relay/data/3ds-save-time-unknown/<game id>` and its save counts as having no known time until a sync of the title ends in step, so the service's copy wins the conflict and the mix goes to `history/`. In every other case (a cut while the save data was written, a title with no extdata in the pulled set) no mix can exist, and the save keeps its time, also when the player plays before the app is opened again.
    - Limit: if the player plays after a write-back that had changed the extdata was cut or was committed without its file removed, and no title refresh came in between, that play cannot be told from a mix and is handled as one. The newest play then goes to `history/`, not to the current entry.
    - A file that cannot be removed when a sync ends is emptied, and an empty file puts nothing back.
  - A pull onto a console that has extdata but no save data file cannot hand that extdata to the engine (extdata alone is not a save set). The extdata files the pull replaces or deletes are first copied to a safety copy (`sdmc:/3ds/save-relay/data/safety/<game id>/<UTC time>/extdata/<id>/`, the newest three kept), as the engine does for the files it replaces.
  - With two clouds, a pull that uploads (play not yet synced, or a conflict the console's copy won) reconciles the clouds again after the upload, as a push does; a cloud that cannot be reached is recorded as behind and caught up later.
  - When both sides changed since the last sync, `threeds::tie::resolve_conflict` keeps the newer copy (ties and first syncs go to the service copy) and displays `Both sides changed: kept the other copy, restore it from <backup entry>`, naming the kept loser backup entry in `history/`.
- **Library (`#731`, X23):**
  - Lists games published under `game-files/<app>/3ds/manifest.json` + `files/install.json` across the connected cloud(s), showing each game's size, SD card free space (`InstallTarget::free_bytes`), and status (`installed`, `update available`, `not installed`, or greyed/disabled `[disabled] needs <n> MB free` when `need_bytes > free_bytes`). When two clouds are connected and one is down, the library still loads cleanly from the reachable cloud.
  - `X` (or `Left` / `Right`) cycles the download `Source:` line between `either` (default when two clouds are signed in: primary falling back to the second cloud via `save_relay::gamefiles::mirror::MirrorSource`), `Dropbox`, and `Google Drive`.
  - `A` starts or resumes the install (`A : Resume (<bytes> on card)` whenever `.part` or verified piece files already sit in `sdmc:/3ds/save-relay/staging/install/<app>/`). The progress screen shows `Phase: Downloading` / `Installing`, `piece <n> of <m>`, bytes done/total, and `B : Cancel` (keeping verified/downloaded pieces on the card). Every `InstallError` variant (`NotPublished`, `NoSpace`, `AlreadyInstalled`, `Corrupt`, `Source`, `Cancelled`, `Target`) maps to a clear human-readable notice without echoing raw file or HTTP bodies.
- **Settings (`#624`, `#731`):**
  - `Up` / `Down` selects **Dropbox**, **Google Drive** or **Nextcloud** (see [Nextcloud](#nextcloud-an-app-password-398-after-10)). `A` starts no-browser sign-in (Dropbox PKCE link/QR payload with `Y` launching `SoftwareKeyboard` and masking typed code characters with `*` on screen; Google Drive device-code link/QR payload and short user code with `A` polling `drive_signin::finish`). `X` signs out, deleting `sdmc:/3ds/save-relay/dropbox.token` or `sdmc:/3ds/save-relay/gdrive.token` and any copy of it beside it (`.<name>.tmp`, `.<name>.old`), and updating `sdmc:/3ds/save-relay/clouds.json`. It also works while the cloud shows signed out, when a token file or a copy that cannot be read is still on the card. If a file cannot be deleted the notice says so, and `X` can be pressed again.
  - When both clouds are signed in, `Y` switches the primary cloud, `SELECT` runs `sync::retry_title_pending` to catch up a behind cloud (a title that fails is named in the notice and stays pending; the others are still caught up), and the status line shows `Dropbox + Google Drive: in sync` or `Google Drive behind (<n>)` / `Dropbox behind (<n>)`.
  - Refresh tokens, access tokens, PKCE verifiers, device codes, typed authorization codes, and raw save or game-file bytes never appear on screen, in logs, or in error strings (locked by `3ds/tests/app.rs`).
- **Not run on real hardware:** `3ds/src/app.rs` and `3ds/src/ui.rs` are host-tested (`cargo test --manifest-path 3ds/Cargo.toml app`) and CI-compiled (`threeds-console`) only, and **have not been run on a real 3DS console.**

## Desktop Azahar (#397, after 1.0)

`save-relay` syncs one title's save, and its extdata, between Azahar on Windows, macOS or Linux (SteamOS included) and the same relay game the console and the Android app use. Close Azahar first: `pull` and `push` refuse while it runs.

```text
save-relay 3ds list
save-relay 3ds pull <title-id>
save-relay 3ds push <title-id>
save-relay 3ds wrap <title-id>... -- <command that starts Azahar>
```

- **Azahar's folder** is found by the table in `docs/3ds-layouts.md`. Pass `--user-dir <folder>` when it is somewhere else, when more than one exists, or for a portable install on Windows outside `wrap`.
- **Start the game once first.** Without the save's `00000001.metadata` nothing is pulled.
- **Conflicts** are not asked about: a first sync takes the service's copy, else the newer copy wins and a tie goes to the service. The other copy stays in history (`save-relay history 3ds-<title id>`).
- **Extdata** is synced under the title's default id. A title whose exheader names others needs `--extdata-id <8 hex>` for each, on every command; reading exheaders is a follow-up. A title with no extdata folder yet keeps the pulled extdata waiting until the game makes one.
- **Another device has the game open:** `pull` says so and does nothing; `pull --anyway` goes on.
- **More than one Azahar on a machine** (two user folders, or two SD card folders): each keeps its own last sync, so they take turns like two devices.
- **Starting over:** `save-relay forget 3ds-<title id>` forgets the last sync of every SD card of the title on this machine (`card-last` in what it lists), so each card's next sync is a first sync. Saves on the card and on the service stay.
- **A sync that was cut short** (a power cut while a pulled save was put in place) is undone by the next sync, which then fetches the save again. If the game was played before that next sync, nothing played is removed: the card stays as it is, what the folder held before is kept beside it as `<folder>.save-relay-kept`, and the command names that folder (`kept_folders` with `--json`). Delete it once you are sure you do not need it. While the SD card folder of a cut-short sync is away, that card's sync waits for it.

Tested with synthetic folders and fake services, not against a real Azahar: the owner checks one title on each desktop platform at the 3DS gate.

## TLS proof

**Status: not yet device-verified.** `save-relay-tls-proof.3dsx` (`3ds/src/tls_proof.rs`, `3ds/src/bin/tls_proof.rs`, #623) is compiled in CI (`threeds-console`) and host-tested against local good, wrong-host, expired, and untrusted TLS certificates (`cargo test --manifest-path 3ds/Cargo.toml tls_proof`), and has **not** yet been run on a real Nintendo 3DS or New 3DS XL.

Before using any cloud sign-in or save sync on real hardware (#341), the proof app exercises `CurlTransport` (`CURLOPT_SSL_VERIFYPEER = 1`, `CURLOPT_SSL_VERIFYHOST = 2`, TLS 1.2 floor, bundled `romfs:/cacert.pem`, zero credentials sent) against six live HTTPS endpoints (the four cloud hosts the console talks to, and two bad certificates). Each line's label shows which service failed. No client id, token or secret is sent, so an HTTP `4xx` answer is expected.

- `dropbox-api`: unauthenticated `POST https://api.dropboxapi.com/2/check/user` — must complete a verified TLS 1.2+ handshake and return an HTTP status code (such as `400` or `401`) along with the negotiated TLS version and server leaf certificate subject.
- `dropbox-content`: `POST https://content.dropboxapi.com/2/files/download` with no credential — same pass rule.
- `google-oauth`: `POST https://oauth2.googleapis.com/token` with an empty form body — same pass rule.
- `google-drive`: `GET https://www.googleapis.com/drive/v3/about?fields=user` with no credential — same pass rule.
- `wrong-host`: `GET https://wrong.host.badssl.com/` — must be refused by TLS host-name verification.
- `expired-cert`: `GET https://expired.badssl.com/` — must be refused by TLS certificate expiry verification.

### Owner run steps

1. Download the `save-relay-tls-proof` artifact (`save-relay-tls-proof.3dsx`) from a green `check.yml` (`threeds-console`) run and check its SHA-256 against the hash printed in the job log.
2. Power the New 3DS XL off, take out the SD card, and copy `save-relay-tls-proof.3dsx` to `3ds/save-relay-tls-proof/save-relay-tls-proof.3dsx` on the SD card (create the folders if they are missing). Put the SD card back in.
3. Power the console on with Wi-Fi enabled and connected to the internet, open the Homebrew Launcher, and start `save-relay-tls-proof`.
4. Wait a few seconds while the six checks run. Read the result on the top screen, then press `START` to exit cleanly to the Homebrew Launcher.
5. Power the console off, open `save-relay-tls-proof.txt` from the root of the SD card (`sdmc:/save-relay-tls-proof.txt`), and paste its exact lines into [#341](https://github.com/iannitram/save-relay/issues/341) and [#623](https://github.com/iannitram/save-relay/issues/623) along with the console model, system version, custom firmware version, and Homebrew Launcher version (do not include any tokens, account details, or save files — the proof file itself never writes any token or secret).

### Pass and fail lines

All six checks passing (the four cloud hosts connected over verified TLS 1.2+ and both `badssl.com` certificates refused by TLS verification) produces:

```text
save-relay 3DS TLS proof (#623)
dropbox-api: PASS (TLSv1.2, subject: <certificate subject>, HTTP <status>)
dropbox-content: PASS (TLSv1.2, subject: <certificate subject>, HTTP <status>)
google-oauth: PASS (TLSv1.2, subject: <certificate subject>, HTTP <status>)
google-drive: PASS (TLSv1.2, subject: <certificate subject>, HTTP <status>)
wrong-host: PASS (refused: <libcurl TLS verification error>)
expired-cert: PASS (refused: <libcurl TLS verification error>)
RESULT: PASS
```

(`TLSv1.3` on any of the first four lines also passes.)

Any check failing — `dropbox-api: FAIL (...)` (or the same on `dropbox-content`, `google-oauth` or `google-drive`), `wrong-host: FAIL (accepted wrong host! ...)`, `expired-cert: FAIL (accepted expired certificate! ...)`, or `FAIL (not a TLS refusal: ...)` when Wi-Fi or DNS failed before TLS verification — ends with:

```text
RESULT: FAIL
```

If `RESULT: FAIL` persists on the console with working Wi-Fi and an accurate console clock, stop and report the output on #341 before deciding on the paired bridge fallback (#319).

## When devkitPro is down

The `threeds-console` job takes the 3ds-curl, 3ds-mbedtls and 3ds-zlib portlibs from the Actions cache (key `dkp-portlibs-<image tag>-3ds-curl-3ds-mbedtls-3ds-zlib-v1`) and only syncs from `pkg.devkitpro.org` on a cache miss (#764; the server has answered 403 to GitHub's runners). A miss logs a warning, makes four attempts at the sync and then fails the job with an error naming this section: a missing cache never skips the build or builds without the portlibs. A successful sync saves the cache for the next run. Caches made on `main` are readable from pull requests, so the first run of the job on `main` after a key change seeds it. If a miss meets an outage: wait and re-run the job (the PM's train re-runs it), or, to bypass the server for good, copy `/opt/devkitpro/portlibs` from a good run into a release asset and restore from it. The image tag (`container.image` and `DEVKITARM_IMAGE`), the package list (`PORTLIBS`) and the cache key (`PORTLIBS_KEY`) are in `check.yml`; a step fails the job if the container image, `DEVKITARM_IMAGE` and the key's image part or package part disagree, so change them together. Bump the number in the key's `-v<n>` suffix to force a rebuild of the cache. The cache is saved only after the presence check, so an install that left files missing is never cached.

## The bridge fallback (#319)

**Status (revised 2026-12-10 against `main` at `dbd9923`).** None of the bridge is built: there is no bridge program, wire protocol, pairing for this route or TLS server in this repo. It is roadmap row T8 (#319), and it is built only if the console's TLS proof fails: T14 (#623) is that proof, and the owner's pasted output on #341 decides. By the owner ruling of 2026-12-07 the bridge drops out of 1.0 if the proof passes, and stays in 1.0 as the fallback if it fails; ADR 0005 adds that the fallback is taken only on the owner's word. The device gate is G12 (#399) on either route. Everything below is the design that would be built then. Each part is marked **built** (on `main` today, with where), **future** (not built, tied to T8) or **unverified** (a prototype gate on a real console).

The design follows from three things that landed on `main` after the 2026-11-26 draft: the console's own transport and save-archive layer in `3ds/` (#406, #614, #622), the one 3DS save-set contract and conflict rule (`threeds::layout`, `threeds::tie`, #393, #428), and Azahar on Android through the Azahar-Universal fork (ADR 0006). The bridge reuses all of them and adds only what a console without a usable route to the service needs: a paired, authenticated hop to a trusted computer that holds the service sign-in.

### The route

```text
New 3DS XL (the 3ds/ app)  --HTTPS, paired-->  bridge (trusted computer, home network)  --save-relay engine-->  the service  <--  Azahar-Universal on Android
```

- **The console** runs the same `3ds/` app as the direct route (built: `ctr_fs` archives, `sync::collect_title_set`, the skip list, `CurlTransport`). On this route it holds no service credential, only its bridge device key.
- **The bridge** is a save-relay program on the owner's computer (future). It holds the service sign-in in the host credential store, as every save-relay install does, and acts as the console's agent: for each paired console it runs save-relay's own engine (`sync::pull`, `push`, `history`, `restore`) against the service, with the console's save set staged in a working folder on the bridge.
- **The service** holds each title as the relay game `3ds-<title id>` in the layout of `docs/3ds-layouts.md`, the same as on the direct route. Azahar-Universal on the tablet pulls and pushes that game itself (ADR 0006), so a save made on the console reaches Azahar through the service, and back. **The bridge never reads or writes an Azahar folder.** Desktop Azahar is #397, after 1.0, and it too would go through the service.

### Superseded since the 2026-11-26 draft

Removed from the design, with what replaced each:

| Earlier draft | Replaced by (on `main`) |
|---|---|
| libctru `httpc`/`sslc` as the console's TLS stack, its capability table, and the "trust without name checking" fallback | `CurlTransport` over the 3ds-curl and 3ds-mbedtls portlibs, certificate and host-name checks always on (`3ds/src/http.rs`; the PM's peer search on #341 ruled out `httpc`: 11 old CAs and a fixed cipher set) |
| A console client in C, and test vectors cross-checked against it | the console app is Rust (`3ds/`, on rust3ds, Cloudpoint as the template) and links save-relay, so both ends share one implementation; vectors are cross-checked against an independent one instead (section 2) |
| The bridge writing the Azahar folder on the host: the title-to-Azahar mapping file, the relay manifest `saves` path through `PathVars`, the folder swap journal and its recovery table, the Azahar process check and `azahar_running` | Azahar-Universal syncs inside the emulator at title start and stop (ADR 0006); the bridge talks only to the service |
| An owner-authored title mapping | the game id is derived, `3ds-<title id>`, and the manifest is `threeds::layout::manifest` (contract rules 1 and 6); extdata ids come from the title's exheader (rule 4) |
| Snapshot manifest "format 1" and its own JSON | the save set of `docs/3ds-layouts.md` (rule 7: `{"files":[{"path","size","mtime","sha256"}]}`, set paths `savedata/...` and `extdata/<id>/...`) |
| Save data only; extdata out of scope | the save set carries both (contract rule 2) |
| A clock-tolerance window where a near tie asked the owner | `threeds::tie`: newest wins, a tie goes to the service's copy, a first sync prefers the service's copy (contract rule 5, PM ruling on #428); "ask" remains only when no trustworthy time exists (section 5) |
| `changed_on_server` | the existing code is `remote_changed` (`src/error.rs`) |
| A toolchain table left "to pin" | pinned on `main` (section 8) |

### 1. Transport

**Built: the console's HTTPS client.** `CurlTransport` (`3ds/src/http.rs`) implements save-relay's `http::Transport` over libcurl and mbedTLS. It sets `CURLOPT_SSL_VERIFYPEER` 1 and `CURLOPT_SSL_VERIFYHOST` 2 with nothing to turn them off, follows no redirects, ends a transfer that stalls for 60 s as unreachable (the same 60 s as `IDLE_TIMEOUT` in `src/http.rs`), and enforces `max_response_bytes`. `CurlTransport::with_ca_file` takes the CA file to trust; `new` uses the app's Mozilla bundle (`CA_BUNDLE_PATHS`). It has been host-tested against a local server only, never run on a console.

**Future: the bridge route over it.** The console calls the bridge with `CurlTransport::with_ca_file(ua, Some("sdmc:/3ds/save-relay/bridge-ca.pem"))`, so the paired private CA is the **only** trusted root for these requests (`CURLOPT_CAINFO` replaces the bundle; no Mozilla or Nintendo root is loaded). Host-name checks stay on, so the bridge's leaf certificate lists, as subject alternative names, the host name and LAN address the console dials; when the address changes, the bridge reissues the leaf under the same CA and the console needs nothing new. No plain HTTP, no check turned off, no silent fallback.

**Console identity (owner ruling 1).** The console proves itself with an application-layer HMAC on every request (section 2), keyed by pairing; a TLS client certificate is optional hardening only, added if the prototype shows it works, and the HMAC stays either way.

**Bridge TLS profile (owner ruling 4; future).** The bridge serves TLS with rustls, matching save-relay's client stack (`ureq` on rustls; no OpenSSL). It offers TLS 1.2 with ECDHE and AES-128-GCM, AES-256-GCM or ChaCha20-Poly1305 only, and TLS 1.3's standard suites; the leaf is RSA-2048 with SHA-256 or ECDSA P-256. There is no static-RSA, CBC, OpenSSL or other exception. mbedTLS 2.28 negotiates TLS 1.2 by default, so the 1.2 suites are the ones that matter. **Unverified:** that the console's mbedTLS completes a handshake with the bridge's rustls on one of these suites; if it cannot, the question returns to the owner.

**Unverified on a console, all required before the bridge is accepted:** (1) the bridge leaf validates; (2) a leaf from an unrelated private CA is refused; (3) a real public-CA certificate for an arbitrary name, served at the bridge's address, is refused (the paired CA is the only root); (4) a leaf from the paired CA with a wrong name is refused; (5) certificate dates are checked against a console clock set a year off, with the CA valid 10 years and the leaf 2 years, both back-dated a day; (6) 64 KiB request and response bodies move reliably.

**Stop and revise (unchanged in spirit).** Stop and bring the route back to the owner, weakening nothing, if the console cannot validate the bridge against the paired CA as the only root and refuse every other certificate, cannot negotiate an ECDHE suite with the bridge, cannot produce 128-bit random values of acceptable quality (`getrandom` building for the 3DS target is still unchecked, #341 peer search), works only with checks off or over plaintext, or cannot move 16 KiB bodies.

**Why a bridge can pass where the direct proof failed.** The bridge controls both ends: its CA, its leaf's key type and its suites. If the direct proof fails on something Dropbox-specific (its certificate chain, its suites, the size of its handshake), the bridge avoids it. If the console's mbedTLS cannot complete any modern handshake at all, the bridge's TLS fails too; by owner ruling 2026-12-10 the home-network hub does not carry the bridge either (see "Still open" below).

### 2. Pairing, identity, sessions

#### Byte encodings (every MAC and hash below)

All MAC and hash inputs are the exact byte strings defined here. Hex in JSON and headers is lowercase; `sig` and MAC headers are standard base64 with padding. Concatenation (`||`) has no separators, in the order listed. MACs are compared in constant time.

| Notation | Bytes |
|---|---|
| `u8`, `u16`, `u32`, `u64` | unsigned integer, fixed width 1, 2, 4, 8, big-endian |
| `raw(n)` | exactly `n` bytes; a hex field decoded to bytes (device_id, nonces, session_id: 16; title id: 8; SHA-256: 32). Any other length is refused before a MAC is computed |
| `lp(s)` | `u16` byte length, then the bytes of `s`, no terminator. Labels and set paths are ASCII (contract rule 2) |
| `H(x)` | SHA-256 of `x`, 32 raw bytes |
| `HMAC(k, x)` | HMAC-SHA-256, 32 raw bytes |
| method code | `u8`: GET = 1, POST = 2 |
| `path_and_query` | the exact ASCII request target as sent. Every value in it is lowercase hex or decimal, so nothing needs percent-encoding; parameters appear in the order the verb table gives. The bridge MACs the bytes it received and refuses a target not in that canonical form |

| Name | Input | Total bytes |
|---|---|---|
| pair proof | `HMAC(pair_secret, lp("sr-pair-1") \|\| raw(16) device_id \|\| raw(16) client_nonce)` | 11 + 16 + 16 = 43 |
| device key | `HKDF-SHA-256(ikm = pair_secret, salt = raw(16) client_nonce \|\| raw(16) server_nonce, info = lp("sr-device-key-1") \|\| raw(16) device_id, L = 32)` | |
| SAS input | `HMAC(device_key, lp("sr-sas-1") \|\| raw(16) device_id \|\| raw(16) client_nonce \|\| raw(16) server_nonce)`; `sas = u32(first 4 bytes) mod 1000000`, shown zero-padded to 6 digits | 10 + 48 = 58 |
| session request sig | `HMAC(device_key, lp("sr-session-0") \|\| raw(16) device_id \|\| raw(16) client_nonce \|\| u32 proto_mask \|\| u64 rtc_ms)` | 14 + 16 + 16 + 4 + 8 = 58 |
| session key | `HMAC(device_key, lp("sr-session-1") \|\| raw(16) client_nonce \|\| raw(16) server_nonce)` | |
| session reply MAC | `HMAC(device_key, lp("sr-session-reply-0") \|\| raw(16) device_id \|\| raw(16) client_nonce \|\| raw(16) server_nonce \|\| raw(16) session_id \|\| u8 proto \|\| u64 server_time_ms \|\| u32 expires_in_s \|\| limits block)` | 20 + 64 + 1 + 8 + 4 + 24 = 121 |
| limits block | six `u32`, in this order: files per set, per-file bytes, total set bytes, set JSON bytes, chunk bytes, header bytes (the values in force, section 3) | 24 |
| request MAC | `HMAC(session_key, lp("sr-req-1") \|\| u8 method \|\| lp(path_and_query) \|\| u64 seq \|\| H(body) \|\| idem)`, where `idem` is `u8 0` with no `Idempotency-Key`, else `u8 1 \|\| raw(16) key` | 10 + 1 + (2 + len) + 8 + 32 + 1 or 17 |
| response MAC | `HMAC(session_key, lp("sr-resp-1") \|\| u64 seq \|\| u16 http_status \|\| H(body))` | 10 + 8 + 2 + 32 = 52 |
| content hash | `H(lp("sr-3ds-content-2") \|\| raw(8) title_id \|\| u32 file_count \|\| for each file in bytewise set-path order: lp(path) \|\| u64 size \|\| raw(32) file_sha256)` | 18 + 8 + 4 + per file (2 + len + 8 + 32) |
| rotate key | `HKDF-SHA-256(ikm = device_key, salt = raw(16) client_nonce \|\| raw(16) server_nonce, info = lp("sr-rotate-1") \|\| raw(16) device_id, L = 32)` | |

`proto_mask` is a `u32` with bit `n` set when the client speaks protocol version `n` (version 1 is `0x00000002`). `rtc_ms` is the console clock in unsigned milliseconds, sent in JSON as a decimal integer with no leading zeros (any other form is refused); `server_time_ms` likewise on the bridge.

**Worked layout: request MAC** for `POST /v1/titles/00040000e00abc00/plan`, `seq = 3`, no `Idempotency-Key`: `00 08 "sr-req-1"` (10) `02` (1) `00 20` and the 32-byte target (34) `00 00 00 00 00 00 00 03` (8) `H(body)` (32) `00` (1): 86 bytes.

**Test vectors (future).** The implementation generates `tests/fixtures/3ds-wire-1.json`, one entry per row above, each `{name, key_hex, message_hex, expected_hex}` (for the HKDF rows `ikm`, `salt`, `info`, `L`), with negative vectors (a field a byte longer or shorter, swapped nonces, a missing label, a leading-zero `rtc_ms`). Both ends are the same Rust code (save-relay's `hmac`, `hkdf` and `sha2` crates, already in the lock under the `hub` feature), so the vectors are cross-checked against an independent implementation, such as Python's standard `hmac` and `hashlib`, before they are trusted. No `expected_hex` appears in this document.

#### Identities and storage (future)

| Item | Bridge | Console |
|---|---|---|
| Bridge CA | private key in the bridge's data folder, user-only permissions, never leaves the host | the CA certificate at `sdmc:/3ds/save-relay/bridge-ca.pem` |
| Bridge leaf | issued by that CA; names as in section 1 | not stored |
| Device record | `device_id` (random 128-bit), label, scopes, created, last seen, state `pending`, `active` or `revoked`, `key` and an optional `pending_key` | `device_id`, `device_key` (32 bytes), bridge address |
| Device key | in the host credential store, as save-relay keeps every secret | `sdmc:/3ds/save-relay/device.bin`, written atomically like the sign-in token (built: `signin::TokenStore`'s temp file, sync and rename); `device.bin.new` during a rotation. The SD card is not a secret store: the key is scoped and revocable, nothing more |
| Service sign-in | host credential store, as on any save-relay install | never present |

#### Pairing (owner ruling 8; future)

1. The owner runs the bridge's pair command with the titles to allow and a label. The bridge opens a 5-minute window that accepts only `POST /v1/pair`.
2. The bridge shows a **pairing bundle** as a QR code: the CA certificate, its address and port, and a one-time 128-bit `pair_secret`. The owner scans it with the 3DS camera inside the window. **Unverified:** camera capture and QR decoding on the console, and whether the bundle fits one QR code (DaeMoon's `qr_scan.c`, MIT, C, is the reference named in `3ds/README.md`; a Rust decoder is a new dependency). If that gate fails, pairing returns to the owner, not to typing. The bundle is the trust anchor and never crosses the network. The bridge writes no bundle file; one made for testing is deleted on success, expiry or window close.
3. The console makes `device_id` and a 16-byte `client_nonce` and calls `POST /v1/pair` with `{device_id, client_nonce, proof}`, over TLS validated against the bundle's CA.
4. The bridge checks the proof, the window and the attempt count (5 wrong proofs close the window). **The first valid proof spends `pair_secret`:** a `pending` device record is made and the reply is `{server_nonce}`. A second valid proof in the same window, from anywhere, finds the secret spent and gets `auth_failed`; it never replaces the pending record. Both sides derive `device_key`; it never crosses the wire.
5. Both screens show the 6-digit `sas`. The owner compares them and confirms on the bridge; only then is the device `active`. A mismatch or no confirmation discards the record, and the secret stays spent. The console keeps no copy of the secret after pairing.

#### Scopes, revocation, rotation (owner ruling 10; future)

- **Scope:** per device, a list of title ids, each with `read` and/or `write`. Changing it is a bridge command, effective on the next request.
- **Check order on a titled request:** (1) session and MAC, (2) device not revoked, (3) scope, (4) the title id is an application title (`threeds::layout::TitleId`, contract rule 1). An out-of-scope title is `scope_denied` whatever it is, so the code never says whether it exists.
- **Revocation:** marks the record revoked and drops its sessions; every later request is `device_revoked`. A lost console is revoked at the bridge; it never held a service credential.
- **Key rotation, key only:** `POST /v1/rotate` in a session exchanges nonces; both derive the rotate key. The bridge keeps it as `pending_key` and keeps the old key. The console writes `device.bin.new` (synced) before using it. The bridge accepts a session under either key; the first success under `pending_key` makes it the key, and the console then renames `device.bin.new` over `device.bin`. With no use of the new key for 10 minutes, the bridge drops `pending_key` and keeps the old one. A console that finds both files tries `device.bin.new` first and keeps whichever works. On suspected theft, do not rotate (a thief could rotate first): revoke and re-pair.
- **Leaf reissue:** same CA, no console change. **A CA change or suspected CA compromise:** revoke every device and re-pair through the QR step.

#### Sessions

`POST /v1/session` with `{device_id, client_nonce, proto_mask, rtc_ms, sig}` returns `{session_id, server_nonce, server_time_ms, expires_in_s, proto, limits, mac}` (default `expires_in_s` 600). The reply MAC covers every field, including `proto` and `limits`, so no peer without the device key can forge a session, lower the version or raise a limit. The console checks `mac` before using anything in the reply and takes limits only from it, never from `hello`.

Each later request carries `Authorization: SR1 session=<hex id>, seq=<n>, sig=<b64>`. `seq` rises strictly within a session; gaps are allowed (a lost reply is retried with a new `seq` and the same `Idempotency-Key`); a repeated or lower `seq`, an expired session or a bad MAC is `auth_failed`. Requests in one session are serialized: one that arrives while another is in flight is `usage` and does not advance `seq`. Every reply in a session, errors included, carries `X-SR-Resp-MAC`; the console checks it before trusting the status or body. An error reply without a valid MAC is untrusted: the console reports a generic failure and changes nothing because of it. The only unauthenticated routes are `GET /v1/hello` (advisory) and `POST /v1/pair`. Failed authentication is limited to 10 a minute per source address and per device id. The console clock authenticates nothing; it only feeds the times in section 5.

### 3. Bridge API (future)

Base path `/v1`. JSON is `application/json; charset=utf-8`; chunks are `application/octet-stream`. Every mutating verb is `POST`. `X-SR-Body-SHA256` is the hex SHA-256 of the body (of the empty string when none), covered by the request MAC through `H(body)`. `Idempotency-Key` (128-bit hex, random) is required on `stage`, `commit` and `ack`, and is in the MAC.

**Idempotency scope.** A recorded result is keyed by (`device_id`, title id, verb, `Idempotency-Key`): the same key under another title or verb is a different record; the same key with a different body on the same triple is `usage`.

#### Limits (owner ruling 9)

| Limit | Default | Hard maximum |
|---|---|---|
| Files per set | 64 | 256 |
| Per-file size | 4 MiB | 4 MiB |
| Total set size (save data and extdata together) | 16 MiB | 16 MiB |
| Set JSON | 32 KiB | 64 KiB |
| Chunk body | 64 KiB | 256 KiB |
| Request headers | 4 KiB | 8 KiB |
| Open stages | 1 per title per device | 2 per device |
| Stage time to live | 15 min idle | 1 h |
| Idempotency record kept | 24 h | 7 d |

The caps are the owner's. **Unverified:** the sizes of real saves and extdata; the prototype measures real titles, and one over a cap returns to the owner. **Byte ranges:** a download's `len` must satisfy `1 <= len <= chunk_bytes` and `offset + len <= ` the file's size, else `usage`; an upload chunk is at most `chunk_bytes` and must not run past the declared size, else `payload_too_large`.

**Paths.** Every path is a set path and must pass `threeds::layout::from_set_path` (built: `savedata/<path>` or `extdata/<8 hex>/<path>`, printable ASCII, nothing else), and the whole set `threeds::layout::check_set` (built). Because the bridge's working folder may be on Windows, each segment must also pass a Windows reserved-name and trailing dot or space check, shared with the existing private helpers (`is_windows_reserved` in `src/manifest.rs`, `windows_reserved_name` in `src/ludusavi.rs`) rather than a third copy. A violation is `manifest_invalid`; paths join under the device's working folder only after these checks and must still resolve inside it.

#### Verbs

| Verb | Auth | Purpose |
|---|---|---|
| `GET /v1/hello` | none | `{"proto_mask","bridge_id","server_time_ms"}`, advisory |
| `POST /v1/pair`, `/v1/session`, `/v1/rotate` | section 2 | identity |
| `GET /v1/titles` | session | titles in this device's scope, each with its relay game id and the service's head |
| `POST /v1/titles/{tid}/plan` | read | the bridge reports what the engine would do |
| `GET /v1/titles/{tid}/history` | read | the relay game's history, newest first (the engine's `history`) |
| `GET /v1/titles/{tid}/set?rev=` | read | a revision's save set JSON (head when `rev` is absent) |
| `GET /v1/titles/{tid}/set/files/{n}?rev=&offset=&len=` | read | bytes of file `n` of that set |
| `POST /v1/titles/{tid}/stage` | write | open an upload with the console's set JSON |
| `POST /v1/titles/{tid}/stage/{stage}/chunk?file=&offset=` | write | send bytes |
| `POST /v1/titles/{tid}/stage/{stage}/verify` | write | the bridge hashes everything staged and runs `check_set` |
| `POST /v1/titles/{tid}/stage/{stage}/commit` | write | push to the service (section 5) |
| `POST /v1/titles/{tid}/stage/{stage}/abort` | write | discard |
| `POST /v1/titles/{tid}/ack` | write | the console applied a revision |

`{tid}` is the title id in 16 lowercase hex digits; the relay game is `3ds-{tid}`.

**`plan`.** The request is `{"console":{"content_sha256","changed_seen_rtc_ms","last_synced":{"rev","content_sha256"}}}`; the console's `last_synced` is authoritative about what it last applied, and the bridge checks it against the relay game's history (an unknown `rev` or a hash that does not match makes the baseline unknown). The reply is `{"action":"noop|push|pull|conflict","winner":"console|service|null","reason","rev","info":{"console_time","service_time","offset_s","residual_s"}}`, the engine's own Noop, Adopt (shown as `noop`), Pull, Push and Conflict. `plan` changes nothing. A `Held` from the open-elsewhere mark is passed through as `held`, as the Azahar fork shows it.

**Both-changed flows.** `keep_console`: the console stages and verifies, then `commit` with `{"resolve":"keep_local"}`; the engine leaves the service's copy in history (`Resolve::KeepLocal`). `keep_service`: the console first stages its own set as the loser and `commit`s with `{"resolve":"keep_server"}`, so the engine uploads it as a history entry before the pull (`Resolve::KeepServer`); only after that succeeds does the console download the service's set, back up its archive on the SD card, apply, and `ack`.

#### Errors

Wire envelope: `{"ok":false,"error":{"code","message","retryable"}}`. It differs from the CLI's `--json` envelope (`src/api.rs`: a `command` field, no `retryable`). A message never holds a key, MAC, token, save content or a host path. Codes reuse save-relay's (`src/error.rs`, `docs/code-map.md`); the **new** ones are proposals that go into `Error::code`, `exit_code` in `src/api.rs` and the exit-code table in `docs/code-map.md` only when the bridge is built (this PR changes none of them). Proposed exit groups: `scope_denied` and `device_revoked` with 4, `unsupported_version` and `payload_too_large` with 2, `stage_mismatch` and `losers_full` with 5.

| Code | HTTP | Meaning on this route |
|---|---|---|
| `usage` | 400 | malformed request, concurrent request in a session, idempotency key reused with another body, bad `offset` or `len` |
| `manifest_invalid` | 422 | a path, count, size or hash check failed, or the title id is not an application title |
| `state_invalid` | 422 | unchanged meaning: a set failed `check_set`, or a state file is unreadable |
| `not_found`, `no_such_entry` | 404 | unknown stage or revision |
| `auth_failed` | 401 | bad MAC, expired session, replayed `seq`, spent pairing secret |
| `not_set_up`, `reauth_needed`, `credentials` | 409, 503 | the bridge's own service sign-in needs the owner at the computer |
| `server_unreachable` | 502 | the bridge cannot reach the service; never treated as a win for the console |
| `remote_changed` | 409 | the service's head moved since `plan`; run `plan` again |
| `server_error`, `io` | 500 | bridge, service or host file fault |
| `scope_denied` | 403 | **new**: title or access outside the device's scope |
| `device_revoked` | 401 | **new** |
| `unsupported_version` | 400 | **new**: no common protocol version |
| `payload_too_large` | 413 | **new**: a limit above |
| `stage_mismatch` | 409 | **new**: the stage or `offset` disagrees with the bridge; `data.received` has the truth (not `state_invalid`, whose meaning stays as it is) |
| `losers_full` | 409 | **new**: the per-title loser cap is reached (section 5) |

A conflict is not an error: it is a `plan` outcome. The console retries only on `retryable: true` or a timeout, with the same `Idempotency-Key` and a new `seq`, at most 3 times after 1, 3 and 9 s; never after a bad MAC.

### 4. The save set on the wire

**Built:** the contract of `docs/3ds-layouts.md`. The relay game is `3ds-<title id>`; the manifest is `threeds::layout::manifest` (format `"2"`, `include: ["savedata/**", "extdata/**"]`, `strict_scope: true`); the set JSON is `{"files":[{"path","size","mtime","sha256"}]}`, sorted by path bytes, hashed as `scan` does; `Manifest::validate` and the engine's `check_set` refuse anything else. The console builds a title's set with `sync::collect_title_set` over `CtrConsole` (save data and each extdata id from the exheader), and refuses skip-listed titles first.

**Content identity.** Two sets are the same when `same_content` says so (path, size and SHA-256; `mtime` is ignored). On the wire the console and the bridge also exchange the content hash defined in section 2, which has exactly those inputs plus the title id. Device, time and origin are not inputs, so the same files hash the same on the console, on the bridge and on the service, and "equal content is `noop`" holds.

**Scope (owner ruling 2).** Digital titles installed on the SD card only. Cartridge saves (`ARCHIVE_CARD_SPIDATA`) are out of v1. Shared and system extdata are never synced (contract rule 4).

**The secure value.** Ruling 2 also made the secure value an unverified gate for a later milestone, and `docs/3ds-layouts.md` lists it as out of v1. The console layer on `main` behaves differently: `CtrArchive::commit` (`3ds/src/ctr_fs.rs`, from Cloudpoint) clears the title's secure value at every commit so the game accepts the written save. This applies to both routes, has never run on a console, and is **unverified**; it is listed under "Still open" below rather than changed here.

### 5. Conflicts, ordering and crash safety

**Detect change first.** The engine decides from content (`plan::decide_with_mark`): one side changed, that side wins with no clock involved; equal content is `noop` (Adopt); both changed is `Conflict`. An unknown baseline (no `last_synced`, or one the history does not confirm) on a title with files on both sides is a first sync.

**The rule is `threeds::tie` (built).** On a `Conflict` the bridge calls `threeds::tie::resolve_conflict` on the engine's report, exactly as the direct route and the Azahar fork do (contract rule 5): a first sync prefers the service's copy and keeps the console's as a backup; otherwise the newer copy wins; a tie goes to the service's copy. The bridge never applies a rule of its own.

**The console's time (owner ruling 3).** The engine's local time is the newest file `mtime` in the working folder, so the bridge sets those times from the console's **first-seen-changed time**: `changed_seen_rtc_ms` is the console clock when the app first saw the title's content hash differ from `last_synced`, kept in `sdmc:/3ds/save-relay/state.json` and not moved until the content changes again. The bridge maps it to its own clock with the session offset: `d = server_time - rtc`, `offset_s` = `d` rounded to the nearest 900 s (the 3DS clock is local time with no zone), residual `r = d - offset_s`, measured every session and never stored. **When no trustworthy time exists the bridge does not call the rule and asks the owner:** `|r| > 60 s` or `|offset_s| > 26 h` is reason `clock_unreliable`, shown on the console with both labelled times (ADR 0005: an untrustworthy timestamp asks). **Unverified:** what `osGetTime` means and how precise it is, and whether an archive exposes any per-file time. Whether the direct route's console app uses the same first-seen time is #620's choice, not this design's.

**The loser is never lost (owner ruling 5).** `Resolve::KeepServer` uploads the console's set as a history entry before the pull, and `Resolve::KeepLocal` leaves the service's copy in history; the engine marks such entries with `.save-relay-conflict-loser`, which `retention` (`KEEP = 10`) never prunes. The console also copies the archive it is about to overwrite to `sdmc:/3ds/save-relay/backup/<tid>/<stamp>/`, re-hashes the copy, and overwrites nothing if the upload or the copy failed. The bridge never deletes a console backup.

**Loser cap (owner ruling 6; future).** Each title has a byte cap on kept losers, set by the owner after the prototype measures real titles (no number is invented here). At the cap the bridge refuses a new conflict with `losers_full` and the console asks the owner; nothing is pruned without the owner. The engine's history today has no such cap, so it is bridge work.

**Console to service (future).** The bridge keeps one working folder per device and title. A commit runs under the engine's per-game lock, and a per-title journal is written atomically (temp file, sync, rename, sync the folder) **before** each step it names: `staged` (all chunks in) -> `verified` (sizes and hashes match, `check_set` passes) -> `applying` (the verified tree is being swapped into the working folder) -> `applied` -> `pushed` (the engine's push returned; its `state.json` precondition makes the service side all or nothing) -> `complete`. The swap renames the working folder aside and the staged folder in, never onto an existing folder (Windows cannot rename over one; an open handle refuses the rename, retried 3 times a second apart, then `io`). At start the bridge finishes or undoes a cut-short swap from the journal and which folders exist; anything it cannot classify marks the title `needs_attention`, deletes nothing, and waits for the owner. A replayed `commit` with the same `Idempotency-Key` returns the recorded result.

**Service to console.** The console downloads into `sdmc:/3ds/save-relay/stage/<tid>/`, checks every hash and path, backs up its archive (above), writes each file through `CtrArchive`, deletes files the set lacks, commits the save archive, re-reads and hashes, writes `last_synced`, then calls `ack`. Extdata has no commit and its writes are not transactional (built behaviour, `docs/3ds-layouts.md`), so its backup is taken first. The console keeps its own journal (`staged`, `verified`, `backed_up`, `written`, `committed`, `acked`), written before each step. The pull and extdata rules of `docs/3ds-layouts.md` apply unchanged ("start the game once", the waiting extdata, a wrong extdata id refused naming both). The bridge counts a pull as done only on `ack`; an un-acked revision stays pinned and is offered again next session. **Future:** holding the engine's per-device last-synced record back until `ack` (the engine records it at pull today). **Unverified:** whether the save-archive commit is atomic and whether power loss before it leaves the old archive intact; the prototype cuts power at each step.

### 6. Threat model

| Threat | Mitigation | What remains |
|---|---|---|
| Passive listener on the home network | TLS to the paired CA; no plaintext route | packet sizes and timing |
| Fake bridge (DNS or address spoofing) | the paired CA is the only root and names are checked (section 1); session replies and every in-session reply carry a MAC it cannot make; unauthenticated errors change nothing | rests on the console's mbedTLS validation, **unverified** |
| Fake console | nothing without a pairing or session MAC; pairing only in a 5-minute window the owner opens, 128-bit single-use secret, 5 attempts; rate limits | a photo of the QR inside the window still has to pass the owner's code comparison |
| Stolen console or SD card | the device key is scoped to named titles and revoked at the bridge; no service credential on the console; revoke and re-pair on suspicion | the thief can read and write those titles until revoked; every overwrite keeps a loser in history |
| Rogue process on the bridge computer | CA key and device keys are user-only or in the credential store | a process running as that user can read everything: out of scope |
| Replay | TLS; rising `seq`; session expiry; MAC over method, target, `seq`, body hash and idempotency key | a TLS break plus session key theft |
| Hostile set (path escape, names, counts) | `from_set_path`, `check_set`, reserved-name checks, limits; no links | implementation bugs, covered by synthetic tests |
| Wrong title or mixed saves | the game id is derived from the title id; scope check; `check_set`; the extdata id must be the one the device expects | a wrong exheader read on the console |
| Bad or manipulated clocks | change detection first; `threeds::tie` only between two changed copies; `clock_unreliable` asks | other machines' clocks set the service's times, and whoever holds the console can set its clock; the wrong side can win, and the loser is kept |
| Secrets in logs | `Authorization` and MAC headers redacted as `http::Request`'s `Debug` already does; no key, path or save bytes in messages | |

### 7. Acceptance split

**Host tests, synthetic only (future, with T8):** the wire vectors (positive and negative); pairing (window, attempt limit, single use, two valid proofs in one window), scope and check order, revoke, rotation with a crash at each step; sessions (replay, gaps, expiry, serialized requests, reply and response MACs, an unauthenticated error ignored); idempotency scope; limits and `len`/`offset` bounds; path and reserved-name refusals; the content hash equal across device and time; `plan` over the engine with `FakeDropbox` (one side changed both ways, equal content, first sync, unknown baseline, a conflict decided by `threeds::tie`, `clock_unreliable`, `remote_changed`); `keep_console` and `keep_service` with the loser in history, a failed loser upload overwriting nothing, `losers_full`; the commit journal with a crash before and after every step and a Windows refusal to rename a held folder; `ack` and the pinned revision; the bridge's TLS server refusing a client that does not trust its CA and offering exactly the listed suites. Invented title ids (unique ids `0xE00000` to `0xEFFFFF`) and the #394 fixture generator; the no-game-data check covers every file.

**Only a real New 3DS XL proves (with #399):** the section 1 TLS gates; 64 KiB bodies; QR capture and decode by the camera; the clock's meaning; archive commit and power loss; the secure value's effect; real set sizes; and the owner's round trip console -> bridge -> service -> Azahar-Universal on the Galaxy Tab S12+ and back, with a both-changed save whose loser is restored once. Record versions and outcomes without publishing save contents or credentials. Neither these tests nor a source review close the device gate.

### 8. Toolchain (pinned on `main`)

| Component | Pin | Where |
|---|---|---|
| devkitARM container | `devkitpro/devkitarm:20260610` | `check.yml` (`container.image`, `DEVKITARM_IMAGE`) |
| Portlibs | `3ds-curl`, `3ds-mbedtls`, `3ds-zlib`, cached by image and package list | `check.yml` (`PORTLIBS`, `PORTLIBS_KEY`) |
| Rust for the console | `nightly-2026-10-19` with `rust-src`; `cargo-3ds` 0.1.5 | `check.yml` (`NIGHTLY`, `CARGO_3DS_VERSION`), `3ds/README.md` |
| ctru-rs and ctru-sys | rust3ds/ctru-rs at the commit pinned in `3ds/Cargo.toml`, `ctru-sys` in `patches/ctru-sys/` | `3ds/Cargo.toml` |
| CA bundle (direct route) | curl's Mozilla `cacert.pem` of 2026-12-03, checked for age in CI | `3ds/romfs/cacert.pem`, `3ds/check_cacert.py` |
| Bridge Rust and TLS server crate | to pin with T8 | |
| Console model, firmware, custom firmware, launcher | New 3DS XL; to record at the device gate | #399 |
| Azahar | the Azahar-Universal fork's release at the device gate | ADR 0006, #399 |

### 9. Owner rulings of 2026-11-25, and where each stands

| # | Ruling | Now |
|---|---|---|
| 1 | Console identity by an application-layer HMAC over the pinned private CA; mTLS optional hardening only | kept (section 1) |
| 2 | Digital SD titles only for v1; cartridge saves and the secure value are unverified gates for a later milestone | kept for cartridge saves (section 4); the secure value: `main`'s console layer clears it at commit, see "Still open" |
| 3 | The console's "newest" is its first-seen-changed time, kept in `state.json` with a clock offset | kept, as the console time fed to `threeds::tie` (section 5) |
| 4 | No static-RSA or OpenSSL exception; the console negotiating an ECDHE + AES-GCM or ChaCha20 suite with rustls is a prototype gate; a failure comes back to the owner | kept; the console side is now mbedTLS through curl, not `sslc` (section 1) |
| 5 | The console loser goes up to relay history before overwriting, and the SD copy is kept | kept; met by `Resolve::KeepServer` plus the SD backup (section 5) |
| 6 | Per-title byte cap on kept losers; refuse at the cap and ask; never prune silently | kept (section 5) |
| 7 | Refuse with `azahar_running` while Azahar is running | no longer applies: the bridge never writes an Azahar folder; Azahar-Universal syncs at title start and stop (ADR 0006) |
| 8 | Pairing by a QR code scanned with the 3DS camera, then the comparison code | kept (section 2) |
| 9 | 4 MiB per file, 16 MiB per title; the prototype measures real titles | kept, now counting extdata in the title's total (section 3) |
| 10 | A CA change or suspected compromise means revoke and re-pair; key-only rotation uses `device.bin.new` and tries both keys | kept (section 2) |

### Still open

- **The hardware gates**, everything marked **unverified** above, and the owner's round trip (#399). None can be closed by host tests.
- **The secure value.** `CtrArchive::commit` clears it on both routes, while ruling 2 and `docs/3ds-layouts.md` call it a later-milestone gate. The device gate will show whether clearing it is safe; if not, the console needs a refusal like the one the earlier draft proposed.
- **The home-network hub is not reused** (owner ruling 2026-12-10): the small bridge above stays as designed, and the hub (`src/hub/`, #433) does not carry it.
