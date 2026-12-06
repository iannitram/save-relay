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

## Google Drive

Setup opens your browser. Sign in to the Google account you want to use and approve access. Drive access is limited to `drive.file`: save-relay can see files it created, not your other Drive files. Its files are in a normal `save-relay` folder in My Drive, so you can find and rescue them yourself.

```text
save-relay setup --service gdrive
```

The browser returns to a small page on this machine when sign-in is done. The refresh token is kept in the system credential store. For Android apps using the C/JNI bindings, see `docs/android.md` for Android 15+ foreground token-exchange and `HttpURLConnection` requirements.

## Dropbox

Setup opens your browser. Sign in to the Dropbox account you want to use and approve access. Dropbox access is limited to the app's App folder, `Apps/<app name>/`; save-relay cannot see your other Dropbox files.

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
## Planned game-file downloads

Save Relay is also planned to act as an installer hub for a game's prepared files using the same chosen service and sign-in. This is a design, not a released download feature. Assets remain separate from save data. Google Drive's `drive.file` scope only covers files created or opened with the app or explicitly shared with it; placing existing files in a folder alone does not make every file accessible. See [the installer design](assets.md) for the layout, resumable transfer, and current limits.
