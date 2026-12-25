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

## Using two clouds

Status: **implemented on `main`** (roadmap X3–X16, X19–X23, X26; [ADR 0012](adr/0012-saves-and-installs-on-two-clouds.md)), **SPEC M22 confirmed (#710); awaiting live device verification (#735, #736)**.

You can mirror both game saves and prepared game-file libraries across Dropbox and Google Drive so save-relay pushes saves to both and pulls saves or installs prepared game files from either when one cloud cannot be reached. Set up your primary service first (`config.json`), then add the second cloud (`<config>/mirror.json`, holding only the service and account name — never a password or token) with `setup --service <gdrive|dropbox> --mirror` and finish sign-in the same way (`--no-browser` and `--finish` work with `--mirror` too). The second cloud must be a different service from the primary (Dropbox and Google Drive in 1.0; Nextcloud on the 3DS console is after 1.0, #398). Each cloud keeps its own refresh token in the credential store under `service::token_account`, and `save-relay status` names both clouds.

```text
save-relay setup --service gdrive --mirror
save-relay status
```

**What each cloud holds.** Both private folders — Dropbox's `Apps/<app name>/` App folder and Google Drive's app-created `save-relay` folder under `drive.file` — carry the same save layout (`<root>/<game>/state.json`, `playing.json`, and `history/<entry>/` with save files, `.save-relay-files.json`, `.save-relay-card.json`, and any card picture) and the same `game-files/<app-id>/<os>/` trees. Because Google Drive's `drive.file` scope hides files dragged into Drive's web page by hand, libraries enter Google Drive through `save-relay mirror copy` or `save-relay game-files publish ... --mirror`.

**What happens when one cloud is down.** With a second cloud configured, `pull`, `push`, `checkpoint`, and `restore` run through `mirror::run`: a push writes to the primary first (or the secondary if the primary cannot be reached) and reconciles both clouds; a pull reconciles when both answer and reads whichever cloud is reachable; and the open-elsewhere mark (`playing.json`) is written on both clouds after a pull and cleared from both when a quit push clears this machine's mark. A down cloud never fails a push or pull served by the other cloud: the game id is recorded locally in `<data>/save-relay/mirror-pending.json`, the `--json` envelope carries `data.mirror` (`served_by`, `verdict`, and `pending: true`), and text output prints a `Mirror:` notice. If both clouds changed independently while split (`diverged`), the newer `state.json` timestamp wins (ties go to the primary) and the older save set is copied into `history/` on **both** clouds so nothing is lost.

`save-relay game-files plan` and `download` (plus the C `save_relay_game_files_*` interface, Kotlin/Swift wrappers, and the 3DS console installer) wrap both signed-in services in `MirrorSource`: each request tries the primary first and falls back to the second on a dropped connection, missing file, service error, rate limit, or expired sign-in. A download started on one cloud finishes on the other, verified by final size and SHA-256 before publication. When only one cloud is signed in, that one is used alone.

**Bringing both clouds level (`mirror status`, `mirror sync`, `mirror verify`, `mirror copy`).**

- `save-relay mirror status` reads both clouds for every remembered game and reports each game's reconcile verdict (`empty`, `in_sync`, `seed`, `fast_forward`, or `diverged` in `games[]`) alongside the games queued in `mirror-pending.json` (`pending[]`).
- `save-relay mirror sync [<game>]` (or `Sync now` in the panel) catches up queued games and reconciles the named game or every known game, reporting `synced[]` and any remaining `pending[]`. A game that fails (for example, one whose `state.json` does not parse) does not stop the others: it stays in `pending[]`, is named in `failed[]` and in the error message, and the command exits with that error's code.
- `save-relay mirror verify [--root <folder>]` streams and SHA-256-hashes every file under the save root and `game-files` on both clouds (`data`: `ok`, `files`, `bytes`, `only_primary`, `only_secondary`, `differ`), exiting `0` when all three difference lists are empty and `1` otherwise.
- `save-relay mirror copy [--from primary|secondary] [--root <folder>] [--dry-run]` copies only files absent on the destination cloud, leaves any differing files untouched (`kept_different`), reads every copied file back to verify its SHA-256 (`verified`), never deletes anything (there is no `--delete`, `--force`, or `--overwrite` flag), and writes nothing under `--dry-run`.

```text
save-relay mirror status
save-relay mirror sync
save-relay mirror copy --dry-run
save-relay mirror copy
save-relay mirror verify
```

**Publishing game files to both clouds (`game-files publish --mirror`).** `save-relay game-files publish <app-id> <os> --folder <dir> --mirror` uploads the prepared folder to the primary cloud first (writing `manifest.json` last) and then to the second cloud (`manifest.json` last), so either cloud alone holds a complete, installable tree. If the primary fails, nothing is written to the second; if the second fails, the primary stays complete and re-running uploads only what the second cloud still lacks (`data.secondary` carries the second cloud's report). Without `--mirror`, `publish` writes only the primary. `--mirror` without a configured second cloud is a usage error (exit 2). See [game-file downloads](assets.md#command-line-310-485).

```text
save-relay game-files publish example-game android --folder ./prepared --mirror
```

**Turning the second cloud off (`sign-out --mirror`).** `save-relay sign-out --mirror` deletes only the second cloud's stored credential and removes `<config>/mirror.json`, leaving the primary cloud, local saves, and cloud folders intact. Plain `save-relay sign-out` signs out of both clouds.

```text
save-relay sign-out --mirror
```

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

The New 3DS XL app can also sync saves through Nextcloud alone (after 1.0, built but not run on a console; [3DS notes](3ds.md#nextcloud-an-app-password-398-after-10)). It takes `https://` only.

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

Prepared game-file downloads are implemented for Dropbox, Nextcloud over WebDAV and Google Drive in `src/gamefiles/`, exposed by `save-relay game-files plan`, `save-relay game-files download`, `save-relay game-files cleanup` and the C interface in `src/ffi.rs` with Kotlin and Swift wrappers. They use the same service and sign-in as save sync. When a [second cloud](#using-two-clouds) is set up and signed in, they read from either: the primary first, then the second whenever the primary cannot answer. The standard source is `game-files/<app-id>/<os>/manifest.json` with payloads under `files/`; the host chooses `<os>`. The flat rc.3 layout is read in place as a fallback, and explicitly configured legacy roots are supported. Assets remain separate from save data.

Downloads resume from durable checkpoints, check exact size and SHA-256 before publication, and refuse to overwrite a different existing file. Cancel keeps the checkpoint; calling download again resumes. The current installer contract is game-files interface version 7 (#882 added the read-only download; #370 added publishing a file the app downloaded itself; #733 added the list of published apps; version 4, PM ruling 2026-12-15 and #818, added the hash-pass companion of the offline installed check; #502 added that check); version 2 introduced the OS layout and legacy calls. Use a release containing the interface your host requires. Code and fake/local-server tests are not evidence of a real-account or phone run.

Google Drive's `drive.file` scope limits downloads to already accessible files: placing existing files in a folder alone does not make each descendant accessible. Use `save-relay game-files publish` (with `--mirror` when mirroring) or `save-relay mirror copy` so files on Google Drive are created under save-relay's `drive.file` grant; no interactive Drive file picker is implemented here. See [game-file downloads](assets.md) for layout, bounded transfers, C calls, tests and current limits.

### Public sources

A public source is a read-only, no-sign-in `GameSource` for prepared game files: `webdav::PublicShare` reads a Nextcloud public share (`<base>/public.php/dav/files/<token>/`, always built) and `dropbox::LinkSource` reads public Dropbox shared links (one link per file path, built with the `public-links` feature, which `http` implies; a host transport must not follow redirects). Neither is a save-sync service: they cannot upload, list, or sync saves, hold no account credential or refresh token, and send no `Authorization` header. A host can pair two sources behind `MirrorSources` (which delegates to `MirrorSource`) so a primary failure falls back to the second source.

- A share that answers 401 or 403 (`AuthFailed`), a removed Nextcloud public share (503 on Nextcloud 33, a `Server`) or a source that needs a new sign-in (`ReauthNeeded`) silently falls through and serves the second source.
- A mirror's identity is `mirror:<total>` and `If-Match` is not forwarded, so the final size and SHA-256 check is the guard.
- Neither source stores a secret, but every link and share token is still a secret — treat them like credentials (never log or commit them; error text omits the host, link, and token).

See [public sources](assets.md#public-sources) for the Dropbox redirect rules, Range evidence, and transport details.
