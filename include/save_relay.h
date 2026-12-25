/*
 * save-relay C interface for Android and iOS apps (cargo feature `ffi`, src/ffi.rs).
 * Written by hand; tests/ffi_header.rs checks every exported function appears here.
 *
 * Every function that returns `char *` returns one line of JSON, the same envelope as
 * `save-relay <command> --json` (docs/code-map.md, "API shape"), and the caller frees it with
 * save_relay_free. A NULL or non-UTF-8 argument gives an error envelope.
 *
 * Call save_relay_init once first. The app supplies its folders, its credential store (the only
 * place a password or token is written) and its network.
 */
#ifndef SAVE_RELAY_H
#define SAVE_RELAY_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* The version of this whole interface, save sync and game files: 1. Not an envelope; no
 * allocation; callable before save_relay_init. It changes only when a host built against an
 * earlier header would break: a function, struct field, envelope command or error code removed
 * or changed. New functions do not change it. A host compares it at start-up and refuses a
 * library that answers something else. The game-files part also has its own number
 * (save_relay_game_files_version). The rule: docs/adr/0007-compatibility-rule.md. */
int save_relay_interface_version(void);

/* Where the app's `http` callback puts its answer. Opaque. */
typedef struct SaveRelayHttpSink SaveRelayHttpSink;

/* One HTTP request for the `http` callback; pointers are valid only during the call. */
typedef struct SaveRelayHttpRequest {
  const char *method;
  const char *url;
  /* "Name: value" lines, each ended by '\n'. */
  const char *headers;
  const uint8_t *body;
  size_t body_len;
  /* Read at most this many bytes plus one, then stop; 0 means no bound. Hand a longer answer
   * to save_relay_http_respond anyway (its body_len past this bound): it is refused and counted
   * as too large (a range the server ignored, or a manifest over its limit), not as a failed
   * connection to retry. */
  size_t max_response_bytes;
} SaveRelayHttpRequest;

/* The app's folders, credential store and network.
 *
 * CALLBACKS RETURN NORMALLY. Each callback below is called from the library's Rust code, which
 * cannot be unwound through: a C++ exception, an Objective-C exception or a longjmp that leaves
 * a callback is undefined behaviour, and in practice ends the process (on Windows with MSVC a
 * longjmp unwinds too). Catch everything inside the callback and return its failure code instead
 * (nonzero; for `http`, a connection failure). The library itself never lets a Rust panic out
 * of a function in this header. The Kotlin and Swift wrappers already keep this rule: the JNI
 * shim clears a pending Java exception, and Swift cannot throw through a C function pointer. */
typedef struct SaveRelayHost {
  /* Passed back to every callback. */
  void *user_data;
  /* The app's folders (copied during save_relay_init). `documents` may be NULL. */
  const char *home;
  const char *data;
  const char *config;
  const char *documents;
  /* Write the secret for `account` into `buf` (at most `cap` bytes) and its length into `*len`.
   * Return 0 when found, 1 when there is none, anything else for a failure. */
  int (*cred_get)(void *user_data, const char *account, uint8_t *buf, size_t cap, size_t *len);
  /* Store (or replace) `secret` under `account`. Return 0 on success. Copy the secret: its bytes
   * are wiped as soon as this returns.
   *
   * ROTATED TOKENS. Not only setup calls this: Google Drive and Dropbox may answer a token
   * refresh, in the middle of pull, push, status or a game-file call, with a new refresh token
   * that replaces the old one. The library hands it to cred_set at once, before using the access
   * token that came with it. A nonzero return stops that call with error code
   * "token_not_stored" (class "fatal"; the CLI's exit group 4) and a message that never holds
   * the token: make the store writable and call again; if the service has withdrawn the old
   * token, the next call answers "reauth_needed" and the person signs in again. */
  int (*cred_set)(void *user_data, const char *account, const char *secret);
  /* Remove `account`; a missing one is success. Return 0 on success. */
  int (*cred_delete)(void *user_data, const char *account);
  /* Send `request`, call save_relay_http_respond(sink, ...) with the answer (any status) and
   * return 0. Return nonzero for a connection, DNS, TLS or timeout failure. Do not follow
   * redirects: hand over a 3xx answer as it is, Location header included. */
  int (*http)(void *user_data, const SaveRelayHttpRequest *request, SaveRelayHttpSink *sink);
} SaveRelayHost;

/* For the `http` callback: hand over the answer. `headers` is "Name: value" lines or NULL;
 * `body` may be NULL with body_len 0. Returns 0, or 1 on invalid input or panic.
 * Non-UTF-8 headers and NULL bodies with nonzero lengths are refused. A body_len past the
 * request's max_response_bytes is refused (1) and recorded as an answer that is too large,
 * whatever the callback returns afterwards. */
int save_relay_http_respond(SaveRelayHttpSink *sink, uint16_t status, const char *headers,
                            const uint8_t *body, size_t body_len);

/* Tell the library what the app supplies. A second call replaces the first, on every
 * thread, except while a game-file download runs: then it answers error code "busy" and keeps the
 * first. A game that is running keeps its play session (save_relay_session_*) when `data` and
 * `config` are the same folders; with other folders the play sessions are forgotten. */
char *save_relay_init(const SaveRelayHost *host);

/* GAME IDS AND SLOTS. A manifest's `id` is 1-64 characters of a-z, 0-9 or '-', starting with
 * a letter or digit, and not a Windows reserved device name (con, prn, aux, nul, com0-9,
 * lpt0-9). There is no separate slot argument in this interface: for a game with save slots,
 * put "<game id>-slot-<n>" (n from 1 to 10; the desktop CLI's `--slot <n>` makes the same
 * form) directly in `manifest_json`'s `id`, pass that slot's folder as `saves_dir`, and pass
 * the same "<game id>-slot-<n>" to save_relay_history and save_relay_remark. The full suffixed id must still fit the
 * 64-character limit (so a base id used with slots 1-10 is at most 56 characters, or 57 for
 * 1-9). Each slot then has its own server folder, revision, history, open-elsewhere mark and
 * local record. Check that `data.game` in sync/history reports (including conflict and held)
 * equals that suffixed id. Error envelopes have no `data.game`.
 *
 * Save sync holds one OS file lock per game (<data>/locks/<game>.lock) for the length of
 * save_relay_pull, save_relay_pull_anyway, save_relay_push, save_relay_push_bounded,
 * save_relay_checkpoint, save_relay_remark and save_relay_restore. A second sync of the same game
 * waits up to 10 seconds and then answers error code "busy" (class "retryable"; CLI exit code 1).
 * Calls for different games never wait on each other. See THREADING below.
 *
 * `resolve` is NULL, "keep-server" or "keep-local" (the answer to a `conflict`). Before a pull
 * replaces or deletes a save it copies each such file into `<data>/save-relay/safety/<game>/<UTC
 * stamp>/`, where <data> is the data folder the host gives (the app's own data folder on a
 * phone, never the saves folder); `data.safety_copy` names that folder, or is null when nothing
 * was replaced, and the newest three per game are kept (K6). A failed copy, or a save the game
 * wrote during the pull, answers error code "io" with nothing replaced. A push to an
 * account that is full, where the service says so (Dropbox insufficient_space, a WebDAV 507,
 * Drive storageQuotaExceeded), answers error code "account_full": nothing was written, and the
 * push works again once space is freed in that account. */
char *save_relay_pull(const char *manifest_json, const char *saves_dir, const char *resolve);
char *save_relay_push(const char *manifest_json, const char *saves_dir, const char *resolve);
char *save_relay_status(const char *manifest_json, const char *saves_dir);

/* A checkpoint push, for an app going to the background while its game goes on: the saves go up
 * as save_relay_push sends them, but this device keeps its open-elsewhere mark and its play
 * session (owner ruling 2026-12-05, "Keep the lock until quit"). Only save_relay_push, the real
 * quit, clears the mark. Arguments and envelope as save_relay_push (command "push"). */
char *save_relay_checkpoint(const char *manifest_json, const char *saves_dir, const char *resolve);

/* A delayed write of this device's open-elsewhere mark (#504): a phone app's retry. A checkpoint
 * that could not write the mark back (the write failed, or the server was unreachable) leaves
 * save_relay_status's data.mark_waiting true. Call save_relay_remark on resume (the app is back in
 * front), before save_relay_pull, with the game id. When the flag is not set it does nothing and
 * touches no server. Returns the `remark` envelope; data.outcome is:
 *   - "nothing_to_do": the mark-waiting flag was not set.
 *   - "kept": this device's mark is on the server (written now, or already there).
 *   - "elsewhere": another device's mark is there; it was left alone.
 *   - "moved_on": another device pushed a newer revision; nothing was written.
 * A failed write or an unreachable server keeps the flag for the next try. Adding a function does
 * not change the interface version (docs/adr/0007-compatibility-rule.md). */
char *save_relay_remark(const char *game);

/* The final push of an app that is ending (an Android activity being destroyed, an iOS app in
 * applicationWillTerminate): save_relay_push on a worker thread, waited for at most `timeout_ms`
 * (more than 0; about 3000 on Android), so the calling thread never hangs. Returns a `push`
 * envelope (`ok: true`) with `data.state`:
 *   - "done": the push finished within the bound; `data` also carries the normal `push` report.
 *   - "late": still running past the bound; it keeps going while the process lives, and the
 *     push-waiting flag stays raised until it finishes.
 *   - "taken": another final push is already running (a new one is allowed once it finishes).
 * Inner push failures within the bound and invalid arguments return the normal `push` error
 * envelope (`ok: false`, no `error.class`). Every push and checkpoint raises a push-waiting flag
 * before it sends anything and lowers it once the saves are in step, so a push cut short shows as
 * `push_waiting` in save_relay_status and the next save_relay_pull sends the saves first. */
char *save_relay_push_bounded(const char *manifest_json, const char *saves_dir,
                              const char *resolve, uint32_t timeout_ms);

/* The rest of what the desktop launcher answers (#373). Each runs the CLI command named and
 * returns its `--json` envelope, byte for byte.
 *
 * Play anyway: `pull --anyway` (command "pull"), after save_relay_pull answered action "held"
 * (another device has the game open: data.held names it and since when). The saves come down past
 * the other device's open-elsewhere mark and this device writes its own. Arguments as
 * save_relay_pull. */
char *save_relay_pull_anyway(const char *manifest_json, const char *saves_dir,
                             const char *resolve);

/* `history <game>` (command "history"): the server's entries for `game` (a manifest id, or
 * "<game id>-slot-<n>" with n from 1 to 10 for a slot; 64 characters max), newest first. An
 * entry name is what save_relay_restore takes. */
char *save_relay_history(const char *game);

/* `restore <game> <entry>` (command "restore"): the saves of history entry `entry` become the
 * server's newest revision and are written into `saves_dir`; unsynced local changes are kept
 * first as an entry (data.backup). Before it replaces a save it copies it into
 * `<data>/save-relay/safety/<game>/<UTC stamp>/` and `data.safety_copy` names that folder, as a
 * pull's does; a failed copy, or a save the game wrote since the scan, answers error code "io"
 * with nothing replaced and the server unchanged (K6, #459). */
char *save_relay_restore(const char *manifest_json, const char *saves_dir, const char *entry);

/* Which copy a conflict resolves to (command "resolve-conflict"), by the rule the console app
 * uses: the newer copy wins, and the service's copy on a first sync (the local side has no
 * revision) and on a tie. `report_json` is the `data` of a pull, push or checkpoint report.
 * data is "keep-server" or "keep-local" (pass it back as `resolve`), or null when the report is
 * not a conflict with both sides or a time does not parse: ask the player. No network, no files;
 * may be called before save_relay_init. A null or unreadable report is error code "usage". */
char *save_relay_resolve_conflict(const char *report_json);

/* `where` (command "where"): every game this device remembers, with the device that has it open
 * (data.games[].held, this device included) and the server's current side. */
char *save_relay_where_open(void);

/* `sign-out` (command "sign-out", empty data): every credential of the setup is removed through
 * `cred_delete`, then the setup is forgotten; a browser sign-in waiting for
 * save_relay_sign_in_finish is dropped. Saves and remembered games stay. */
char *save_relay_sign_out(void);

/* `sync-off` (command "sync-off", empty data): save sync is turned off and the sync setup is
 * forgotten, but a game-files setup record and a game-files credential account keep the secret,
 * so game-file installs keep working through `cred_get`; save-sync commands answer `not_set_up`.
 * A browser sign-in waiting for save_relay_sign_in_finish is dropped first. Saves and remembered
 * games stay. */
char *save_relay_sync_off(void);

/* `status` with no game (command "status"): data.configured, data.service and data.account
 * from the saved setup, without asking the credential store or the network. */
char *save_relay_account_status(void);

/* The two-cloud status (command "mirror", X8, X10): for each game this machine knows, what the
 * two clouds hold and the verdict (data.games[].verdict: "empty", "in_sync", "seed",
 * "fast_forward" or "diverged"), plus data.primary, data.secondary and the games whose second
 * cloud is behind (data.pending). Read-only. Answers error code "usage" when no second cloud is
 * set up. */
char *save_relay_mirror_status(void);

/* Catch up a second cloud that is behind (command "mirror"): data.synced names the games left
 * level, data.pending the ones still behind. Call it after the app returns to the foreground.
 * Answers error code "usage" when no second cloud is set up. */
char *save_relay_mirror_sync(void);

/* Turn the second cloud off (`sign-out --mirror`, command "sign-out"): its refresh token goes
 * through `cred_delete`, then `mirror.json` is forgotten; the primary's setup, token and pending
 * sign-in stay, and saves and remembered games stay. A stray `mirror.json` with nothing to turn
 * off is still removed, not an error. */
char *save_relay_mirror_off(void);

/* Nextcloud setup, once per machine. The password goes to `cred_set` only. `device` and `root`
 * may be NULL. */
char *save_relay_setup(const char *server, const char *user, const char *password,
                       const char *device, const char *root);

/* Google Drive or Dropbox sign-in through the app's own browser session (the same PKCE parts as
 * the desktop sign-in). `service` is "gdrive" or "dropbox"; `redirect_uri` is the app's redirect.
 * The answer's data.url is the page the app opens (its code is NULL); when the browser session
 * returns, pass that redirect URL to save_relay_sign_in_finish. On Android 15+, return the app
 * to the foreground before calling save_relay_sign_in_finish (backgrounded apps without a
 * foreground service have outbound DNS/HTTP blocked); on `server_unreachable` or `server_error`,
 * the pending sign-in is kept so the app can retry with the same redirect URL. The refresh token
 * goes to `cred_set` only. `device` and `root` may be NULL. */
char *save_relay_sign_in_start(const char *service, const char *redirect_uri, const char *device,
                               const char *root);
char *save_relay_sign_in_finish(const char *redirect_url);

/* Start and finish the second cloud's sign-in (X10, #719): as save_relay_sign_in_start and
 * save_relay_sign_in_finish, but the primary must already be set up and be a different service
 * (otherwise error code "usage"), the primary's root and device are used, and finishing writes
 * `mirror.json`, not `config.json` (the primary's setup is not touched). Sign in to the primary
 * first, then start the second cloud. On Android 15+, the same foreground rule applies (return
 * to the app before finishing). The refresh token goes to `cred_set` only. */
char *save_relay_mirror_sign_in_start(const char *service, const char *redirect_uri,
                                      const char *device, const char *root);
char *save_relay_mirror_sign_in_finish(const char *redirect_url);

/* ---------------------------------------------------------------------------------------------
 * Phone save-sync session controller (#514): drives the pre-launch sync loop, background
 * checkpoint, foreground mark retry, on-demand Sync now, and bounded final push over the host
 * installed by save_relay_init. Adding these functions does not change
 * save_relay_interface_version() (still 1; docs/adr/0007-compatibility-rule.md).
 *
 * PROMPT BRIDGE (`SaveRelayAskFn`). save_relay_session_before_game blocks on the caller's worker
 * thread and invokes `ask(user_data, request_json)` whenever a screen must be shown. `request_json`
 * is a NUL-terminated UTF-8 JSON object valid only during the callback (requests never hold a
 * secret, the account's user name, or a local path):
 *   - sign_in:  {"kind":"sign_in","again":<bool>,"allow_not_now":<bool>,"message":<string|null>}
 *               Reply: {"answer":"signed_in"|"not_now"|"cancel"}
 *               (run save_relay_setup or save_relay_sign_in_start/_finish before answering
 *               "signed_in"; "not_now" is accepted only when allow_not_now is true).
 *   - conflict: {"kind":"conflict","server":<string>,"local":<string>}
 *               (`"<device>, saved <YYYY-MM-DD HH:MM UTC>, <play time>"` summary strings)
 *               Reply: {"answer":"server"|"local"} (asked again until one is picked).
 *   - held:     {"kind":"held","device":<string>,"since":<string>}
 *               Reply: {"answer":"play_anyway"|"check_again"}
 *   - blocked:  {"kind":"blocked","why":"offline"|"error"|"sign_in_cancelled",
 *                "message":<string|null>,"can_turn_off":<bool>}
 *               Reply: {"answer":"retry"|"sign_in_again"|"turn_off"}
 *               (can_turn_off is false when offline and true on error or sign_in_cancelled).
 *
 * CLOSING THE SCREENS. {"answer":"quit"} is accepted for every kind and means there is nobody
 * left to ask (the app is closing): save_relay_session_before_game syncs nothing more, records
 * no play session, marks nothing, and answers error code "cancelled". The game must not start on
 * it. A host that is shutting down replies "quit" to the waiting prompt and to any later one.
 * A sync that is already running has no prompt to answer and still finishes, so the call can
 * answer ok after the app has closed: the host then does not start the game and calls
 * save_relay_session_after_game once save_relay_session_before_game has returned, which clears
 * the open-elsewhere mark and the play session (called before that, it answers "not_booted").
 * Play sessions are kept per game, so the host must not call save_relay_session_before_game for
 * that game again until this save_relay_session_after_game has returned: it would end the newer
 * launch's play session.
 * NULL means "the screen cannot be shown right now", never a choice: the library asks again,
 * waiting longer each time (held and blocked first check the server again), and ten NULL replies
 * in a row (a little over four seconds of waiting) end the call as "quit" does. Any reply that is
 * not NULL starts the count again.
 *
 * MEMORY AND EXCEPTIONS. The host allocates the NUL-terminated UTF-8 string returned from `ask`
 * with `malloc` or `strdup` (or returns NULL, see CLOSING THE SCREENS); save-relay wipes its
 * bytes and frees it with `free`. An empty or unparseable reply takes the harmless default
 * ("cancel", "check_again", "retry") after a brief pause, or re-asks on a conflict; on a first
 * start "cancel" starts the game with sync off. `ask` follows
 * CALLBACKS RETURN NORMALLY above: never let a C++ exception, Objective-C exception or longjmp
 * leave the callback.
 * ------------------------------------------------------------------------------------------- */
typedef char *(*SaveRelayAskFn)(void *user_data, const char *request_json);

/* Run the before-Play controller (command "session-before-game"): returns once the game may start,
 * with data.start set to "synced" (a pull, upload of waiting offline saves, or Play anyway
 * succeeded) or "sync_off" (save sync is off), or answers error code "cancelled" when the screens
 * are gone (CLOSING THE SCREENS above). */
char *save_relay_session_before_game(const char *manifest_json, const char *saves_dir,
                                     SaveRelayAskFn ask, void *user_data);

/* Final push on game quit or activity destroy (command "session-after-game"): reuses the
 * process-wide bounded final-push slot (`session::run_bounded`, no second bound). Does nothing
 * before save_relay_session_before_game (data.state "not_booted") or after a sync-off start
 * (data.state "sync_off"); otherwise raises push_waiting synchronously, clears the open-elsewhere
 * mark on a completed push, and waits up to `timeout_ms` (pass ~3000 on Android onDestroy, or 0 to
 * wait until finished on a quit worker), answering data.state "done", "late" or "taken". */
char *save_relay_session_after_game(const char *manifest_json, const char *saves_dir,
                                    uint32_t timeout_ms);

/* Background checkpoint on pause (command "session-background"): uploads changed saves while
 * keeping this device's open-elsewhere mark and play session (no second bound; call on a worker
 * thread). Never pulls under a running game. data.outcome names the SyncNow result and data.code
 * carries its integer code (1..8). */
char *save_relay_session_background(const char *manifest_json, const char *saves_dir);

/* Foreground resume check (command "session-resume"): retries writing this device's
 * open-elsewhere mark when a background checkpoint left mark_waiting set, and touches no network
 * otherwise. Call on a worker thread. */
char *save_relay_session_resume(const char *manifest_json, const char *saves_dir);

/* On-demand in-game checkpoint ("Sync now", command "session-sync-now"): starts a checkpoint on
 * the SyncNowSlot worker thread unless one is already running (never queued) and returns at once
 * with data.started (bool); poll save_relay_session_status for data.outcome / data.outcome_code. */
char *save_relay_session_sync_now(const char *manifest_json, const char *saves_dir);

/* Offline session status (command "session-status"): reads local config and credentials only
 * (no network), returning ready/ready_code (0..5), outcome/outcome_code (-1 running, 0 none,
 * 1..8 SyncNow), booted, pulled, restored_ready, push_waiting, mark_waiting, last_synced,
 * service and service_label. */
char *save_relay_session_status(const char *manifest_json, const char *saves_dir);

/* ---------------------------------------------------------------------------------------------
 * Game files (docs/assets.md, #305, #309, #310): resumable download of an app's files.
 *
 * VERSION. save_relay_game_files_version() returns the version of this part of the interface
 * (7). Within one version no signature, envelope command or error code listed here changes; a
 * host built against this header may compare the number at start-up and refuse a library that
 * answers something else. Version 1 (1.0.0-rc.3) had the first seven functions below, read only
 * `game-files/<app_id>/`, and had no "storage_full". Version 2 adds, and changes no signature:
 * the `<os>` folder (LAYOUT), save_relay_game_files_plan_legacy and
 * save_relay_game_files_download_legacy (LEGACY ROOT), the free-space check and "storage_full"
 * (FREE SPACE), and `remote_root` and `bytes_free` in the plan's data. Version 2 also adds
 * the build id and ABI expectations: the functions below, save_relay_game_files_plan_expecting,
 * save_relay_game_files_download_expecting, save_relay_game_files_plan_legacy_expecting and
 * save_relay_game_files_download_legacy_expecting, take `expect_build_ids` (a JSON array of
 * the build ids this host accepts, compared without regard to case, any one matching passes;
 * null for none) and `expect_abi` (the runtime ABI this host accepts, compared exactly;
 * null for none) after the arguments of the function they extend, and a manifest whose
 * `build_id` or `nx_game_abi` is not one the caller expects is refused (error code
 * "incompatible_game_files", class "fatal") before any range request. Version 3 adds, and
 * changes no signature: save_relay_game_files_installed, an offline check of whether a game is
 * installed (the same data as `save-relay game-files installed`); it may block while it finishes
 * an interrupted update, but without one it reads only file sizes. Version 4 (PM ruling
 * 2026-12-15) adds, and changes no signature: save_relay_game_files_installed_with_verify, the
 * same offline check with an explicit `verify` flag that also hashes every recorded file
 * against installed.json. Version 5 (#733) adds, and changes no signature:
 * save_relay_game_files_list, the apps published for this system. Version 6 (#370) adds, and
 * changes no signature: save_relay_game_files_publish_external, which verifies and publishes
 * one file the app downloaded itself. Version 7 (#882) adds, and changes no signature:
 * save_relay_game_files_download_read_only, the download that installs the game files read-only.
 *
 * SERVICE. The files come from whichever service this device is signed in to or set up for, in
 * its folder: Dropbox's App folder, the Nextcloud account's WebDAV files root, or My Drive under
 * the drive.file scope (only files the app created or was given; duplicate names in a path fail,
 * and a file Drive hides from the app is "not_yet_uploaded" with a message saying Drive may be
 * hiding it). The calls and answers are the same for every service. Needs the sign-in or setup
 * that service uses.
 *
 * LAYOUT. The standard layout is `game-files/<app_id>/<os>/manifest.json` with the payload under
 * `game-files/<app_id>/<os>/files/...`. `<os>` is the system this library was built for, exactly
 * "android", "ios", "linux", "macos", "windows" or "3ds": the host decides it, never a manifest, and no
 * argument or manifest field can name another. When `game-files/<app_id>/<os>/manifest.json` is
 * not there, the flat layout of version 1 is read in place instead (`game-files/<app_id>/
 * manifest.json`, payload under `game-files/<app_id>/files/...`): files staged for 1.0.0-rc.3
 * keep working, nothing on the service is moved or rewritten, and a download that build started
 * resumes. The plan's data.remote_root names the folder that was read. With neither manifest
 * the answer is "not_yet_uploaded", and its message names the `<os>` path to upload to.
 *
 * LEGACY ROOT. An app whose files already sit in a folder of its own outside `game-files/`
 * (ACNH: `acnh-universal-game/android`) passes that folder to save_relay_game_files_plan_legacy
 * and save_relay_game_files_download_legacy as `legacy_root`. It is read in place: the manifest
 * is `<legacy_root>/manifest.json` (version, files[path, size, sha256]; `app_id` may be absent)
 * and the payload sits directly beside it; nothing on the service is moved, renamed or rewritten
 * and there is no migration. `legacy_root` is a plain relative path (no `..`, no backslash, no
 * leading `/`) that the host's own code supplies, with its `<os>` part chosen by the host; it is
 * never read from a manifest. A legacy manifest may not name the player's `user/`, `config.ini`
 * or `logs`, nor `manifest.json`. A partial legacy folder (the manifest is up, some payload
 * files are not yet) installs the files that are there and ends in "not_yet_uploaded"; a later
 * call continues. Everything else in this comment applies unchanged.
 *
 * FOLDERS. `dest_dir` is where the files go and `state_dir` is where the library keeps its
 * checkpoints and `.part` files: both app-private, on the same volume, neither inside the
 * other. Plan, download and the compatibility download refuse (destination_conflict, before any
 * request) a `state_dir` that is, holds or sits inside a saves folder of a game the library
 * remembers (the records save_relay_push and save_relay_pull keep), and a `dest_dir` that is or
 * sits inside one. A `dest_dir` that holds a saves folder (a port keeps its saves in
 * `<game>/user`) is accepted, but the call is refused (destination_conflict, after the manifest
 * is read and before any write) when a manifest path lands in or above that saves folder. A
 * record that cannot be read refuses the call the same way. A saves folder the library was
 * never told about cannot be checked: never pass one.
 *
 * THREADING. Every function may block (disk, credentials, network through `http`, or waiting
 * on a game lock); call them from a worker thread (a foreground service on Android, a background
 * queue or task on iOS), never from the UI thread.
 * Save sync (save_relay_pull, save_relay_pull_anyway, save_relay_push, save_relay_push_bounded,
 * save_relay_checkpoint, save_relay_remark, save_relay_restore): two calls for one game serialize through the
 * per-game OS file lock (<data>/locks/<game>.lock); a second call waits up to 10 seconds and
 * then answers error code "busy" (class "retryable"; CLI exit code 1). Calls for different
 * games do not wait on each other and may run at once. Aside from save_relay_push_bounded
 * (which spawns one worker thread so it can return within `timeout_ms`), save-sync calls run
 * on the caller's thread.
 * Game files: save_relay_game_files_download blocks until the download
 * finishes, fails or is cancelled (minutes to hours), and plan, download and the compatibility
 * download make network requests through the `http` callback: call them from a background
 * thread (a foreground service on Android, a background queue or task on iOS), never from the
 * UI thread. save_relay_game_files_progress and save_relay_game_files_cancel return at once and
 * are meant to be called from another thread while a download runs. Every function may be called
 * from any thread. The library never creates threads (except save_relay_push_bounded) and never
 * schedules work: the app owns foreground and background execution, and decides when to call
 * download again after the OS stopped it.
 *
 * ONE DOWNLOAD AT A TIME PER PROCESS. A second download (any download function) while one
 * runs answers error code "busy" (class "retryable") and leaves the running one untouched.
 * While a download runs, save_relay_game_files_cleanup and save_relay_init also answer "busy".
 *
 * HOST LIFETIME. The `http` and credential callbacks, and the `user_data` they get, must stay
 * valid until every call that started before the host was replaced has returned: a download
 * (cancel it, wait for it to return), but also plan, push, pull, status and sign-in, which keep
 * using the host they started with. Only then replace or tear down the host. save_relay_init
 * refuses (error code "busy") to replace the host while a download runs, so a running download
 * always uses the host it started with; it does not wait for the other calls. The Kotlin and Swift wrappers follow this rule themselves (see their doc comments).
 *
 * PAUSE. Pause is cancel: there is no separate pause call and no "paused" state. A cancel stops
 * the download after the chunk in flight is durable and keeps the checkpoint, and the next
 * download call continues from it; only cleanup discards the checkpoint. One download runs at
 * a time per process; a second answers "busy".
 *
 * CANCEL. save_relay_game_files_cancel asks the running download to stop. The request is
 * remembered only for the run that is running when it arrives (data.running is true); the run
 * stops after the chunk in flight is durable (a wait to retry is cut short by the cancel, and
 * no source sleeps inside a request), and its download call returns state "cancelled". A later
 * download continues where it stopped. A
 * cancel while nothing runs answers data.running false and changes nothing: it is not kept for
 * the next run. A host that cancels a download it has just started on another thread, before
 * that thread has entered save_relay_game_files_download, must remember the user's cancel itself
 * (do not call download), or cancel again once save_relay_game_files_progress reports the run.
 *
 * PROGRESS. save_relay_game_files_progress answers data: the latest progress of the running or
 * last download (state, app_id, files_done, files_total, bytes_done, bytes_total, current), or
 * null before any download. A download sets its own progress to state "running" for its app as
 * soon as it has started, never the previous run's; it always ends in a terminal state:
 * "complete", "cancelled" or "error" (an error envelope came back from the download call).
 * Poll it about twice a second. Only a call refused because another download
 * holds the slot in this process ("busy"), or with a null or invalid-UTF-8 argument, leaves it
 * unchanged. A call that fails after it took the slot (an invalid app_id, bad folders, a state
 * folder another process holds, not set up, a panic) shows its own app_id with state "error".
 *
 * ERRORS. An error envelope of a game-files command has error.class: "retryable" (network
 * trouble, 429/5xx, "busy"; try again, later), "not_yet_uploaded" (the manifest or a file is not
 * in the service folder yet), "reauth_needed" (sign in again) or "fatal" (do not retry
 * unchanged). error.code is stable within a version: "busy", "not_set_up", "usage",
 * "not_yet_uploaded", "range_unsupported", "remote_changed", "integrity_failed",
 * "destination_conflict", "download_host_blocked", "manifest_invalid", "storage_full",
 * "incompatible_game_files", "io" and the usual network and sign-in codes, among them
 * "token_not_stored" (cred_set refused a rotated refresh token, class "fatal").
 * The expecting game-files functions (save_relay_game_files_plan_expecting,
 * save_relay_game_files_download_expecting, save_relay_game_files_plan_legacy_expecting and
 * save_relay_game_files_download_legacy_expecting) check the manifest's `build_id` and
 * `nx_game_abi` against `expect_build_ids` and `expect_abi` and refuse with
 * "incompatible_game_files" (class "fatal") when they do not match, before any range request;
 * the manifest must name a `build_id` and `nx_game_abi` when the caller expects one.
 * "remote_changed" is one code with two classes, so decide by class: a file that changed on the
 * service mid-download is "retryable" (the next call restarts that file); a total size that
 * differs from the manifest is "fatal".
 * "download_host_blocked" (class "fatal") means the service answers but this network blocks the
 * host that serves the file bytes (Dropbox: content.dropboxapi.com): the content host failed
 * three requests in a row while the service's API host answered. error.message ends with that
 * host name and holds no URL or token. Show "this network blocks the download server; try
 * mobile data or another Wi-Fi"; calling again on a working network continues from the
 * checkpoint. A device that is simply offline stays "server_unreachable" (class "retryable").
 *
 * FREE SPACE. Before the first byte of a download, and again before each file is fetched, the
 * library compares the bytes still to fetch with the free space of the volume that holds
 * `dest_dir` and `state_dir`. Too little answers error code "storage_full" (class "fatal": the
 * same call fails the same way until space is freed) before that file is requested; the message
 * gives the bytes needed and the bytes free. A write the system refuses because the volume is
 * full is "storage_full" too. The checkpoint and every finished file are kept: free space, call
 * download again, and it continues. The plan's data.bytes_free (null when the system does not
 * say) beside data.bytes_to_fetch lets a host ask the player before it starts. This is about
 * the device. A full cloud account concerns uploads only, so no game-files call reports it;
 * save_relay_push answers "account_full" there.
 *
 * DURABILITY. A killed process, a dead battery or a dropped network is designed to lose at most
 * one chunk: every chunk is fsynced before its checkpoint. That is tested with a local server and
 * an abort of the process, and is not yet verified on a device, under an OS kill or a power
 * loss. Call download again at the next launch; it continues. Cleanup is the only call that
 * discards partial files.
 *
 * HTTP CALLBACK. Every request asks for a bounded range: the `http` callback must send the Range
 * and If-Match headers, return the 206 answer with its Content-Range, ETag and
 * Dropbox-API-Result headers untouched, send no Accept-Encoding but identity, and read at most
 * max_response_bytes + 1 bytes, handing them over (a longer answer is refused as too large:
 * "range_unsupported" for a range, "manifest_invalid" for the manifest, never retried). It holds
 * one chunk in memory (4 MiB by default), never a file.
 * ------------------------------------------------------------------------------------------- */

/* The version of the game-files interface above: 7. Not an envelope; no allocation. */
int save_relay_game_files_version(void);

/* What is published for this system (command "game-files-list"): data.games, each
 * {"app_id", "clouds": ["dropbox" | "gdrive" | "nextcloud", ...]}, sorted by app_id, and
 * data.unreachable, the clouds that did not answer (offline, rate limited, a 5xx), and
 * data.reauth_needed, the clouds that want a new sign-in. An app is listed when
 * `game-files/<app_id>/<os>/manifest.json` exists, `<os>` as in LAYOUT, on the configured
 * service or the second cloud; the flat layout of version 1 names no system and is not listed.
 * Google Drive, with the drive.file scope, shows only what this OAuth client published. It works
 * after "turn off save sync". Nothing is cached. One cloud that answers is enough when the other
 * did not answer or wants a new sign-in. When none answers, the usual error: class
 * "reauth_needed" when a cloud rejected the sign-in, else class "retryable"
 * ("server_unreachable" when offline). It is also an error, class "fatal", when a cloud gives an
 * answer the library cannot use, even if the other cloud answered. Blocks for several requests,
 * so not the UI thread. Since version 5. */
char *save_relay_game_files_list(void);

/* What a download would do, from file sizes only; changes nothing. data: remote_root (the
 * folder on the service that was read), files and bytes present, partial and missing, the files
 * in the way, and bytes_free (the device's free space, or null). Blocks for one request (two
 * when the flat layout is read). */
char *save_relay_game_files_plan(const char *app_id, const char *dest_dir, const char *state_dir);

/* Download or resume everything missing. Blocks until it finishes, fails or is cancelled, so
 * call it from a background thread. data: the final progress, state "complete" or "cancelled".
 * One download runs at a time per process (error code "busy"). */
char *save_relay_game_files_download(const char *app_id, const char *dest_dir,
                                     const char *state_dir);

/* Whether `app_id` is installed in `dest_dir` with its state in `state_dir`. Offline: it reads
 * those two folders only and makes no network request. data: app_id, ready, busy, verified
 * (false: this call checks sizes only, so the hash pass never ran), missing (the first recorded
 * file missing or the wrong size, when one is), changed (absent: the hash pass never ran, so no
 * file is named as changed) and hint (when there is one; a missing record points at one complete
 * run to adopt the files). It takes the state lock, so it may block while it finishes an
 * interrupted update, and a download in this process holding the lock answers busy without
 * waiting. Without an interrupted update it checks file sizes only (never a file's contents), so
 * it is safe on a UI thread; verified is false and changed is absent. This differs from the
 * compatibility call save_relay_game_files_status below, which hashes every file against an
 * inline manifest. Since version 3 (#502). */
char *save_relay_game_files_installed(const char *app_id, const char *dest_dir,
                                      const char *state_dir);

/* save_relay_game_files_installed with an explicit `verify` flag: 0 asks for the same size-only
 * check, any nonzero value also hashes every recorded file that passed the size check (SHA-256,
 * streamed, through the no-follow probe, never through a link) and compares it with the
 * installed.json record. Same envelope (game-files-installed), offline rules, state lock and
 * data as the call above; verified is true only when every file matched, and changed names the
 * first file whose SHA-256 differs (which also makes ready false). Since version 4 (PM ruling
 * 2026-12-15; the new function adds and changes no signature). */
char *save_relay_game_files_installed_with_verify(const char *app_id, const char *dest_dir,
                                                  const char *state_dir, int verify);

/* Verify one file the app downloaded itself (an iOS background URLSession, say) and take it
 * into the install (command "game-files-publish-external"; since version 6). `manifest_json` is
 * the app's manifest, the same text for every file of one install; `path` names one of its
 * entries; `downloaded_file` is the absolute path of the whole file, outside dest_dir,
 * state_dir and every saves folder. data: {path, state, files_done, files_total, ready,
 * missing}, with state "published" (in dest_dir) or "staged" (verified and kept in state_dir).
 * `missing` is there while ready is false: the first manifest path still to hand over.
 *
 * A first install publishes each file as it comes. Over an earlier install a file is only
 * staged, because an update commits as one change: the call that brings the last file commits
 * it and writes the install record. `ready` is true then. If that call finds another staged
 * file damaged, it commits nothing, drops that file, keeps the one you passed ("staged") and
 * answers ok with ready false and the damaged file's path in `missing`: hand that one over
 * again. A file already in place or staged answers ok and the install is not touched; ready is
 * false when an installed file has gone missing or has another size.
 *
 * A file in dest_dir that matches neither the manifest nor the install record (a player's own
 * file, or an installed one changed since, another size included) is never overwritten. Handing
 * over its path, also when `missing` named it, is "destination_conflict", and downloading it
 * again does not help: that file has to be moved away or removed first
 * (save_relay_game_files_cleanup never touches dest_dir). save_relay_game_files_download for the
 * same folders drops what these calls staged.
 *
 * OWNERSHIP. Before the call the file is the app's. On ok the library owns it and it is gone
 * from its old path (moved, or copied and removed across volumes). On an error it is still at
 * that path and the app owns it, unless it had already reached dest_dir or an update that had
 * begun its commit; then nothing is there, and the same call again works without it. A passed
 * file with the wrong size or SHA-256 is "integrity_failed" and is never moved. A link, or a file
 * with a second name, is refused.
 *
 * THREADING. Blocks while it hashes and, on the last file, publishes: never call it on a UI
 * thread. It takes the one-download slot ("busy" while a download runs, and a download is
 * "busy" meanwhile); save_relay_game_files_cancel does not stop it and no progress is
 * reported. It makes no network request. */
char *save_relay_game_files_publish_external(const char *app_id, const char *dest_dir,
                                             const char *state_dir, const char *manifest_json,
                                             const char *path, const char *downloaded_file);

/* data: the latest progress of the running or last download (state, app_id, files_done,
 * files_total, bytes_done, bytes_total, current), or null before any. Cheap; poll it twice a
 * second. */
char *save_relay_game_files_progress(void);

/* Stop the running download after its current chunk is durable; the download call returns
 * "cancelled" and a later download continues. data.running says whether a download was running
 * and received the request; it is false (and nothing is remembered) when none was. */
char *save_relay_game_files_cancel(void);

/* Remove the checkpoints and `.part` files in `state_dir` (never the game folder), so the next
 * download starts unfinished files again. Refused (error code "busy") while a download runs.
 * data.cleaned is false, and nothing was removed, while an unfinished update is waiting for a game
 * folder that is not there. */
char *save_relay_game_files_cleanup(const char *state_dir);

/* Plan and download for an app in a legacy folder (LEGACY ROOT above): the same answers,
 * envelope commands ("game-files-plan", "game-files-download") and rules as the two functions
 * they are named after, reading `<legacy_root>/manifest.json` and the payload beside it, in
 * place. `legacy_root` is required (NULL is refused; use the plain functions for the standard
 * layout) and comes from the host's code, never from a manifest. Since version 2. */
char *save_relay_game_files_plan_legacy(const char *app_id, const char *dest_dir,
                                        const char *state_dir, const char *legacy_root);
char *save_relay_game_files_download_legacy(const char *app_id, const char *dest_dir,
                                            const char *state_dir, const char *legacy_root);

/* Plan or download for an app, with build id and ABI expectations: `expect_build_ids` is a
 * JSON array of the build ids this host accepts (compared without regard to case, any one
 * matching passes), or null for none; `expect_abi` is the runtime ABI this host accepts
 * (compared exactly), or null for none. A manifest whose `build_id` or `nx_game_abi` is not
 * one the host accepts is refused (error code "incompatible_game_files", class "fatal")
 * before any range request. Same as the function without the expectations. */
char *save_relay_game_files_plan_expecting(const char *app_id, const char *dest_dir, const char *state_dir, const char *expect_build_ids, const char *expect_abi);
char *save_relay_game_files_download_expecting(const char *app_id, const char *dest_dir, const char *state_dir, const char *expect_build_ids, const char *expect_abi);
char *save_relay_game_files_plan_legacy_expecting(const char *app_id, const char *dest_dir, const char *state_dir, const char *legacy_root, const char *expect_build_ids, const char *expect_abi);
char *save_relay_game_files_download_legacy_expecting(const char *app_id, const char *dest_dir, const char *state_dir, const char *legacy_root, const char *expect_build_ids, const char *expect_abi);

/* The download that installs the game files read-only, as `game-files download --read-only`
 * does: once it is complete every file the manifest names, and every folder under `dest_dir`
 * that holds nothing else, has no write permission (the read-only attribute on Windows).
 * `dest_dir` itself is never locked, nor is anything in or above `user/`, `root/user/`,
 * `root/config.ini`, `logs/` or a saves folder inside it. One function for the four downloads
 * above: a NULL `legacy_root` is the standard layout (otherwise LEGACY ROOT applies, and an
 * empty one is "usage"), and `expect_build_ids` and `expect_abi` are those of the expecting
 * functions, NULL for none. The other three arguments are required. Same envelope command
 * ("game-files-download"), data, progress, cancel, download slot and errors.
 *
 * Use this call for every download of an install that should stay read-only. The lock is
 * recorded as the install completes, and from then on every later download with the same folder
 * paths, updates included, keeps it locked; there is no unlock (the compatibility call
 * save_relay_download_game_files does not know the lock). A download cancelled or stopped before
 * that records nothing, and an install whose folders have moved (an iOS app container can get a
 * new path) is not recognised: a download that does not ask then leaves the files writable.
 * save_relay_game_files_publish_external and save_relay_hub_pull take no such argument: they
 * keep an install locked, but a first install through them is not. A file or folder that cannot
 * be locked is "io" (class "fatal"), only for a call that asked; the files are installed by
 * then. A volume that ignores permissions (Android shared storage may) can leave them writable
 * without any error. To remove a locked install, give yourself write permission on its folders
 * first (on Windows clear the read-only attribute of its files); the library has no call for
 * that. Blocks: never call it on a UI thread. Since version 7. */
char *save_relay_game_files_download_read_only(const char *app_id, const char *dest_dir,
                                               const char *state_dir, const char *legacy_root,
                                               const char *expect_build_ids,
                                               const char *expect_abi);

/* Compatibility wrappers (#324), kept with the same signatures and envelope commands
 * ("game-files", "game-files-status"); they run the same engine as the functions above.
 * `manifest_json` is `{"version":1,"game_id":...,"remote_root":...,"files":[{path,size,sha256}]}`:
 * the files live at `game-files/<game_id>/<path>` (or under `remote_root`, a plain relative
 * path). `dest_dir` is the game folder; the library keeps its checkpoints in
 * `<dest_dir>/.save-relay-game-files/`. A file already in `dest_dir` that does not match the
 * manifest is a conflict and is never overwritten. New code should use the functions above.
 * Behaviour that differs from before #309: an invalid manifest answers "manifest_invalid"
 * (class "fatal") where it answered "usage"; `game_id` must be a lowercase app id
 * ([a-z0-9][a-z0-9._-]*, at most 128 bytes); a file already present that differs is never
 * overwritten; `.part` files are ignored by status; and `remote_root` is a plain relative path.
 *
 * save_relay_download_game_files follows the same rules as save_relay_game_files_download:
 * background thread, one download at a time per process ("busy"), the host must outlive it. It
 * is stopped by save_relay_game_files_cancel like the others (the call then returns with
 * complete false; a later call continues) and reports no progress;
 * save_relay_game_files_status reads the folder only, offline, and may be called from any
 * thread. */
char *save_relay_download_game_files(const char *manifest_json, const char *dest_dir);
char *save_relay_game_files_status(const char *manifest_json, const char *dest_dir);

/* ---------------------------------------------------------------------------------------------
 * Phone home-network hub (#532, #534; cargo feature `hub`): discover a paired-capable build
 * computer on the home network, pair once by six-digit numeric comparison, and pull the published
 * game-files build for this platform without setting up a cloud account. Adapted from
 * iannitram/ACNH-Universal at d088071a0c69674ad3d38ca55c1cb2a9a44c6b2e (MIT; see NOTICE).
 * Adding these functions does not change save_relay_interface_version() (still 1;
 * docs/adr/0007-compatibility-rule.md).
 *
 * VERSION AND FEATURE GATE. SAVE_RELAY_HUB_VERSION is the version of this section (1).
 * save_relay_hub_version() returns 1 when the library was compiled with the `hub` Cargo feature,
 * or 0 when compiled without it (callable before save_relay_init; no allocation). In a library
 * built without `hub`, every other `save_relay_hub_*` function below still links and answers an
 * error envelope with error.code "hub" and error.message "built without the hub feature".
 *
 * STATE AND CREDENTIALS. Per-app hub records live under `<data>/save-relay/hub/<app_id>/`
 * (`peers.json` holds paired names only, `hub.json` remembers `{name, address}`), this device's
 * stable hub label is persisted in `<config>/save-relay/hub/device-id.txt`, and each 32-byte
 * pairing key is stored exclusively through SaveRelayHost's `cred_set` / `cred_get` callbacks
 * under `hub/<app_id>/<hub_name>`.
 *
 * SHARED DOWNLOAD SLOT. save_relay_hub_pull shares the one-download-at-a-time game-files slot
 * (ONE DOWNLOAD AT A TIME PER PROCESS above) with save_relay_game_files_download: a cloud
 * game-file download and a hub pull cannot run at once (the second call answers error.code
 * "busy"), save_relay_init and save_relay_game_files_cleanup answer "busy" while a hub pull runs,
 * save_relay_game_files_progress polls the running or finished hub pull's Progress (`state`
 * "running", "complete", "cancelled" or "error", `bytes_done` rising to `bytes_total`), and
 * save_relay_game_files_cancel stops an in-flight hub pull cleanly while keeping staged files in
 * `state_dir` for resume. Remembered save folders and save-relay's own folders are protected from
 * overlap (`destination_conflict`), and the required file list comes strictly from the remote
 * hub's signed/authenticated manifest.
 * ------------------------------------------------------------------------------------------- */

#define SAVE_RELAY_HUB_VERSION 1

/* The version of the home-network hub interface above: SAVE_RELAY_HUB_VERSION (1) when built with
 * the `hub` feature, or 0 when built without it. Not an envelope; no allocation; callable before
 * save_relay_init. */
int save_relay_hub_version(void);

/* Discover home-network hubs over mDNS serving `app_id` for this platform's OS, waiting up to
 * `timeout_ms` milliseconds (command "hub-find", data: `{"hubs":[{"hub","addr","port",
 * "targets"}]}`). When `timeout_ms` is 0, validates `save_relay_init` and `app_id` and returns an
 * empty `hubs` array immediately without starting mDNS. On Android, hold a
 * `WifiManager.MulticastLock` (`CHANGE_WIFI_MULTICAST_STATE`) while browsing. */
char *save_relay_hub_discover(const char *app_id, uint32_t timeout_ms);

/* Read the remembered paired hub (`hub.json`) and paired peer names (`peers.json`) for `app_id`
 * from local disk without running mDNS or touching the network (command "hub-paired", data:
 * `{"app_id","hub_name","hub_address","peers"}`; `hub_name` and `hub_address` are `""` when no
 * valid paired hub is remembered). */
char *save_relay_hub_paired(const char *app_id);

/* Begin two-step six-digit numeric-comparison pairing with `hub_name` at home-network `<ip:port>`
 * `address` for `app_id` (command "hub-pair", data: `{"app_id","hub","address","digits"}`).
 * Holds the pending pairing exchange in memory until save_relay_hub_pair_finish answers it; a
 * second save_relay_hub_pair_start ends any unanswered earlier attempt as Back (`finish(false)`)
 * before opening the new connection. */
char *save_relay_hub_pair_start(const char *app_id, const char *address, const char *hub_name);

/* Finish the pending pairing exchange started by save_relay_hub_pair_start (command "hub-pair"):
 *   - `accept != 0` (Codes match): confirms with the hub, writes the pairing key to `cred_set`
 *     (`hub/<app_id>/<hub_name>`) plus `peers.json` and `hub.json`, and returns data
 *     `{"app_id","hub","address"}`.
 *   - `accept == 0` (Back): sends refusal on the stream, writes no credential or file, and
 *     returns an error envelope (`error.code` "hub"). */
char *save_relay_hub_pair_finish(int accept);

/* Pull the published game-files build for `app_id` and this platform's OS from a paired
 * home-network hub into `dest_dir`, staging resumably in `state_dir` (command "hub-pull", data:
 * `{"app_id","hub","address","state","build_id","files_done","files_total","bytes_done",
 * "bytes_total","downloaded_files","skipped_files","bytes_fetched"}`, where `state` is
 * `"complete"` or `"cancelled"`). `address` may be NULL or `""` to resolve the paired hub via
 * live discovery + `hub.json`, or an explicit home-network `"<ip>:<port>"`. Shares the game-files
 * download slot: poll save_relay_game_files_progress and stop with save_relay_game_files_cancel
 * from another thread. */
char *save_relay_hub_pull(const char *app_id, const char *address, const char *dest_dir,
                          const char *state_dir);

/* Free a string returned above. NULL is ignored. */
void save_relay_free(char *pointer);

#ifdef __cplusplus
}
#endif

#endif /* SAVE_RELAY_H */
