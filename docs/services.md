# Choose and set up a save service

Choose one service when you first set up save-relay on a machine. Set it up once on each machine, and choose the same service on every machine that shares saves. Setup is not repeated for each game.

Use `--service` to name the service. Nextcloud is for a server you or your group already use. Google Drive and Dropbox sign in through a browser. Each has its own narrow access to save-relay's files.

After setup, the password or refresh token stays in the system credential store. The refresh token lets Drive and Dropbox sign in again quietly when needed; it is not a password you need to enter for each game.

## Choosing a service

Pick the service where you want to keep your saves. Use that same choice on every machine. You can also run setup without a service name and answer the question it asks.

```text
# For Nextcloud, follow the piped-input example below.
save-relay setup --service gdrive
save-relay setup --service dropbox
```

Nextcloud takes an address and user name as flags and reads an app password from standard input. Google Drive and Dropbox open a browser so you can sign in and approve access. Their sign-in uses PKCE and returns to save-relay through a small local web page. The browser page is on this machine; it passes the sign-in result back to the app.

## A second cloud

You can keep a second copy of prepared game files on another service and let the installer read from either. Set up the primary service as above, then add the second with `setup --service <gdrive|dropbox> --mirror` and finish the sign-in the same way; it must be a different service from the primary. `sign-out --mirror` removes only the second cloud, while plain `sign-out` removes both, and `status` names the second cloud. The second cloud's service and account are kept in `<config>/mirror.json`, beside the primary's config, with no password or token in it.

`save-relay game-files plan` and `download` then read the primary and fall back to the second whenever the primary cannot answer: a dropped connection, a missing file, a service error, a busy service, or an expired sign-in. A download that started on one cloud finishes on the other, and the engine's own final size and SHA-256 check still decides what is installed. When only one of the two is signed in, that one is used alone. The C interface (`save_relay_game_files_plan` and `_download`) and the Kotlin and Swift wrappers do the same.

Save sync uses both clouds too. With a second cloud set up, `pull`, `push` and `checkpoint` run through the mirror: a push goes to both clouds, a pull comes from whichever is reachable, and a cloud that was down is recorded and caught up later. Their `--json` envelope's `data.mirror` names the cloud that served the command (`served_by`), the reconcile verdict (`verdict`) and whether the other cloud is behind (`pending`); the text form adds a `Mirror:` line. `save-relay mirror status` is the display: it reads both clouds for every game this machine knows and reports each one's verdict (`games[]`) and the games still behind (`pending[]`). `save-relay mirror sync [<game>]` retries those and reconciles the named game, or every known game, leaving `synced[]` and `pending[]`. Both mirror commands are a usage error (exit 2) naming `--mirror` when no second cloud is set up.

To check that both clouds hold identical bytes or to seed an existing library onto the second cloud without removing or overwriting anything, use `mirror verify` and `mirror copy`. By default both commands inspect the configured save root and `game-files`; `--root <folder>` restricts a run to one folder. `mirror verify` streams and hashes every file on both clouds (`data`: `ok`, `files`, `bytes`, `only_primary`, `only_secondary`, `differ`), exiting 0 when all three difference lists are empty and 1 otherwise. `mirror copy` copies only files absent on the destination cloud (`--from primary` by default, or `--from secondary`), keeps any differing files untouched (`kept_different`), reads every copied file back to verify its SHA-256 (`verified`), and writes nothing under `--dry-run`. It has no `--delete`, `--force` or `--overwrite` flag.

```text
save-relay mirror copy --dry-run
save-relay mirror copy
save-relay mirror verify
```

`save-relay game-files publish <app-id> <os> --folder <dir> --mirror` writes the same prepared folder to the primary and then the second cloud, each with its `manifest.json` written last, so either cloud alone holds a complete, installable game. The primary is published first: its failure stops before anything goes to the second, while a failed second cloud leaves the primary complete and a re-run skips what each cloud already has. `--mirror` without a second cloud is a usage error naming the flag; without it, `publish` writes only the primary as before. The `--json` envelope's `data` gains `secondary`, the second cloud's result. See [game-file downloads](assets.md#command-line-310-485).

## Nextcloud

Use your Nextcloud address and user name. Create an app password in Nextcloud and supply it on standard input. An app password is separate from your normal account password and can be revoked in Nextcloud.

```text
# Linux/macOS (bash): read without echo and pipe the password; it is not in argv.
read -rs -p "App password: " relay_password; printf '\n'
printf '%s\n' "$relay_password" |
save-relay setup --service nextcloud --server https://cloud.example.org --user me
unset relay_password
```

Direct terminal input is refused because it would echo the password. A launcher can instead supply the password on its standard input pipe. On Windows, use a launcher that sends the password via a pipe. The password is saved in the system credential store. Nextcloud stores save-relay's files in its `save-relay` folder.

### WebDAV transport security (K15)

The WebDAV URL accepts both `https://` and plain `http://` (`src/webdav.rs`). Plain HTTP sends the app password (HTTP Basic authentication), save contents and game-file downloads without transport encryption. It is allowed, not blocked or upgraded to HTTPS. Setup's human-readable result warns for HTTP outside `localhost`, loopback IPs, RFC 1918 IPv4 private addresses and IPv6 unique-local addresses. This is a spelling/address check, not a test that the network is safe; a private address still carries unencrypted traffic. The warning is not a separate JSON field or an approval gate (`src/cli.rs`, `tests/webdav_http_warning.rs`). Prefer HTTPS.

The desktop CLI uses ureq with rustls and its bundled public trust roots (`Cargo.toml`, `Cargo.lock`, `src/http.rs`). It exposes no custom/private CA bundle, certificate pin, client certificate or skip-verification option. A private CA installed only in the operating system's trust store is not a supported way to trust that server in this transport. Use a certificate trusted by the bundled roots, or supply a transport in a host app that deliberately implements the required trust policy. Android/iOS hosts supply their own HTTP/TLS implementation through `src/ffi.rs`; its trust behavior is the host's responsibility. The desktop transport follows no redirects (`redirects(0)`), including for authenticated downloads.

## Google Drive

Setup opens your browser. Sign in to the Google account you want to use and approve access. Drive access is limited to `drive.file`: save-relay can see files it created, not your other Drive files. Its files are in a normal `save-relay` folder in My Drive, so you can find and rescue them yourself.

```text
save-relay setup --service gdrive
```

The browser returns to a small page on this machine when sign-in is done. The refresh token is kept in the system credential store. For Android apps using the C/JNI bindings, see `docs/android.md` for Android 15+ foreground token-exchange and `HttpURLConnection` requirements.

## Dropbox

Setup opens your browser. Sign in to the Dropbox account you want to use and approve access. Dropbox access is limited to the app's App folder, `Apps/<app name>/`; save-relay cannot see your other Dropbox files.

The folder belongs to the app registration, not to one game. Bundled games using the same registration and account share it; save sync and prepared game files use separate paths within it. A separate game does not get an isolated Dropbox permission boundary.

Dropbox treats paths as case-insensitive (`/Saves/Game/Save.sav` and `/saves/game/save.sav` are one file), so a save set holding two names that differ only in case is refused before anything is uploaded.

```text
save-relay setup --service dropbox
```

The browser returns to a small page on this machine when sign-in is done. The refresh token is kept in the system credential store. For Android apps using the C/JNI bindings, see `docs/android.md` for Android 15+ foreground token-exchange and `HttpURLConnection` requirements.

## Steam's Game Mode

If possible, set up Drive or Dropbox once in Desktop Mode. A browser opened in Game Mode might not appear on screen. After setup, playing and syncing do not need a browser.

If you must set up in Game Mode, first run setup with `--no-browser`. It gives you a sign-in to finish on a phone or another computer. For Google Drive, enter the short code at google.com/device. For Dropbox, open the sign-in page, copy its code, and type it back on the machine running save-relay.

```text
save-relay setup --service gdrive --no-browser
save-relay setup --service gdrive --finish
save-relay setup --service dropbox --no-browser
save-relay setup --service dropbox --finish
```

The `--finish` step completes the sign-in on the machine where setup began. Keep the same service choice on this machine as on your other machines.

## How to run the live checks

The live tests run the real round trip on Dropbox and Google Drive with your own sign-in. They are ignored by default, so a normal test run never touches the services. Run them after `save-relay setup --service <s>` on the machine, pointing each variable at that service's config folder (the `save-relay` folder that holds `config.json`).

```bash
SAVE_RELAY_LIVE_GDRIVE_CONFIG=/path/to/config/save-relay cargo test --test live_services gdrive -- --ignored
SAVE_RELAY_LIVE_DROPBOX_CONFIG=/path/to/config/save-relay cargo test --test live_services dropbox -- --ignored
```

Each test works in its own `save-relay-live-test-<name>` folder on the service and clears it before and after the test, including after an assertion fails. Cleanup failures are reported; rerun once the service is reachable to remove leftovers. Your configured saves root is never used. A variable that is not set skips its tests with a message (add `--nocapture` to see it). Tokens are never printed. Tests serialize sign-ins within a run; do not run separate live-test processes against the same account at once. On Windows, set the variable with `$env:SAVE_RELAY_LIVE_GDRIVE_CONFIG = "..."` before the same `cargo test` line.

The Drive 409 check uses two token-source sessions on this machine. Using an id generated on another physical machine, the consent screens, and Game Mode sign-in remain owner device checks.

## Switching services

Switching services starts fresh. Saves in the old service are not copied to the new one. Set up the new service on every machine. Then push again from the machine that has the newest saves, before syncing from the other machines.

To check which service this machine uses, run `save-relay status` for a game. If Drive or Dropbox reports `reauth_needed`, sign in again with the same setup for that service. If setup reports `sign_in_failed`, start that service's setup again and finish the sign-in. If a command reports `token_not_stored`, the service issued a new sign-in token and the credential store refused it: make the store usable (unlock the keychain, free space) and run the command again; sign in again only if it then reports `reauth_needed`. These errors do not mean you should choose a different service.

### Launcher setup contract

A launcher can query `save-relay status --json` without a network request. Its `data` has `configured`, `service`, and `account`; an unconfigured machine returns `false` and null values. This reports the saved configuration, not whether its credentials or service are currently reachable. `status <game> --json` retains its game-specific meaning.

For Nextcloud, run `setup nextcloud --url <url> --user <name> --password-stdin --json` and write the app password followed by a newline to standard input. For Google Drive or Dropbox, run `setup gdrive --json` or `setup dropbox --json`; `data.verification_url` and `data.user_code` mirror the existing `url` and `code` fields. Nothing is configured until the launcher completes the challenge with `setup <service> --finish --json`. Dropbox's code from the web page goes on standard input; Google completes the device flow without a typed stdin code. A failed transient exchange can be retried with `--finish`. The existing `--service` forms remain available.

`sign-out --json` deletes the current service's stored credentials and pending Google and Dropbox sign-ins before removing configuration. It leaves game records and save history in place. If deletion fails, configuration remains so the operation can be retried.
## Game-file downloads

Prepared game-file downloads are implemented for Dropbox, Nextcloud over WebDAV and Google Drive in `src/gamefiles/`, exposed by `save-relay game-files plan`, `save-relay game-files download`, `save-relay game-files cleanup` and the C interface in `src/ffi.rs` with Kotlin and Swift wrappers. They use the same service and sign-in as save sync. When a [second cloud](#a-second-cloud) is set up and signed in, they read from either: the primary first, then the second whenever the primary cannot answer. The standard source is `game-files/<app-id>/<os>/manifest.json` with payloads under `files/`; the host chooses `<os>`. The flat rc.3 layout is read in place as a fallback, and explicitly configured legacy roots are supported. Assets remain separate from save data.

Downloads resume from durable checkpoints, check exact size and SHA-256 before publication, and refuse to overwrite a different existing file. Cancel keeps the checkpoint; calling download again resumes. The current installer contract is game-files interface version 3 (#502 adds the offline installed check); version 2 introduced the OS layout and legacy calls. Use a release containing the interface your host requires. Code and fake/local-server tests are not evidence of a real-account or phone run.

Google Drive's `drive.file` scope limits downloads to already accessible files: placing existing files in a folder alone does not make each descendant accessible. No picker or ingestion/upload flow is implemented here. The installer reads prepared files; it does not publish them. See [game-file downloads](assets.md) for layout, bounded transfers, C calls, tests and current limits.
