# Privacy policy

save-relay is an open-source program that copies game saves between your devices through storage you choose. This page covers the command line, the Steam Game Mode panel (Decky plugin), the local `save-relay panel` page, and the library bundled in games, including Android and iOS apps. A host game may have its own privacy policy for features outside save-relay.

## What reaches the project

save-relay has no server or account of its own, analytics or crash reporting. It does not send your saves or sign-in tokens to the project. Network services receive the requests described below, including the connection's IP address.

## Where your data goes

Save sync uploads the files selected by the game's manifest, their history, and records containing relative file paths, sizes, modification times and SHA-256 hashes. It also uploads the game id, revisions, timestamps and device name, an open-elsewhere mark, and save cards (device, time, playtime when known, and an optional place name and picture). A picture can come from the game's sidecar or, for a wrapped Steam game, a Steam screenshot. These are personal data too; check the manifest's selected saves and what the game supplies. The implementation is in `src/scan.rs`, `src/transfer.rs`, `src/card.rs` and `src/presence.rs`.

This data goes to the service you pick at setup, under your own account:

- **Nextcloud over WebDAV:** the configured save root (default `save-relay`) under the account's files root. The app password's permissions are set by the server; save-relay's folder choice does not narrow those permissions.
- **Google Drive:** save-relay asks for `drive.file`, covering files it created or was explicitly given access to through a supported app flow, rather than general Drive access. See [the service limits](services.md).
- **Dropbox:** the registered app's App folder, `Apps/<app name>/`. Games using the same save-relay app registration and Dropbox account share this folder: signing in from another bundled game does not create an isolated Dropbox folder for that game. Save trees and prepared game files occupy separate paths inside it. App-folder access does not isolate those games from each other's files within the folder (`src/clients.rs`, `src/dropbox.rs`).

save-relay talks directly from your device to that service. It does not encrypt files before upload: the service and anyone with access there can read them. Google's and Dropbox's own privacy policies cover what they hold. For plain `http://` WebDAV and private-CA limits, see [WebDAV transport security](services.md#webdav-transport-security-k15).

## Prepared game-file downloads

The installer reads a manifest and prepared payload files from the same chosen service and account, normally under `game-files/<app-id>/<os>/` at the service's files root, apart from save data. Downloads send authenticated metadata and byte-range requests, revealing the requested app id, platform and file paths to the service; Dropbox uses `content.dropboxapi.com` for content and `api.dropboxapi.com` for its API. These operations download game files; the installer does not upload your local game files. Checkpoints, partial copies and completed files stay in the folders the app selects on your device. The manifest cannot select an arbitrary download host. See [`assets.md`](assets.md) and `src/gamefiles/`.

## Other requests save-relay makes

The desktop Steam integration can also make these public requests, without save-service credentials or save contents:

- **Steam's public store** (`store.steampowered.com`): to tell whether an installed Steam game uses Steam Cloud, save-relay asks the store about that game by its app id, one game per request. Each answer is kept on your device for a week, unless you ask save-relay to check again.
- **The ludusavi data** (`raw.githubusercontent.com`): save-relay downloads the public ludusavi manifest, which says where games keep their saves, at most about once a week. GitHub sees that request.

## Sign-in and credentials

Signing in to Google Drive or Dropbox happens on the service's own page, through a browser or the code flow used in Game Mode. The desktop CLI keeps refresh tokens and Nextcloud app passwords in Secret Service on Linux, Credential Manager on Windows, or Keychain on macOS. Access tokens are used in memory. Credentials are sent to their service for authentication, not uploaded as save files.

In Android and iOS builds, the host app supplies networking, credential storage and private folders through callbacks (`src/ffi.rs`). The Swift wrapper offers `SaveRelayKeychain`; Android's reference `FileCredentialStore` keeps credentials in an app-private file. An embedding desktop port can also choose a private file store. These are host choices, so the OS credential-store promise does not apply to every bundled game. Android hosts must exclude credentials and save-relay state from cloud backup and device transfer; see [`android.md`](android.md). Host apps control background execution and any diagnostics they add.

The Nintendo 3DS console app (`3ds/`) has no OS credential store: it keeps the Dropbox and Google Drive refresh tokens, one per service and in its own file on the SD card (`sdmc:/3ds/save-relay/dropbox.token` and `sdmc:/3ds/save-relay/gdrive.token`, written atomically, never with an access token or a sign-in code), sent only to that service for authentication. On the console's FAT32 SD card there are no permission bits, so the files are protected by the services' narrow scopes (Dropbox App folder, Google `drive.file`) and by revocation at the service or deleting the token file (#667).

To revoke access, remove save-relay from your Google account's third-party access page or Dropbox's connected apps, or revoke the Nextcloud app password. Revoking the shared Dropbox registration affects games using it. `save-relay sign-out` removes this device's configured sign-in; switching service/account with `save-relay setup` removes the replaced sign-in and starts fresh, without moving or deleting cloud saves. `save-relay uninstall --forget` can remove the CLI's stored sign-in and state too; ordinary uninstall keeps them.

## Local files

On your device, save-relay reads and writes the saves folders of games you add, keeps configuration and sync records, and may change Steam launch options with backups. Game-file downloads use separate destination and state folders. Removing the program does not delete cloud saves or downloaded payloads.

The local panel listens on `127.0.0.1`. Its initial top-level page supplies a random token and later requests need that token; Host checks and frame restrictions protect it from other web pages (`src/panel.rs`). It is not a security boundary against other programs already running as you. See [`SECURITY.md`](../SECURITY.md) for the threat model and private reporting route.

## Changes and contact

Changes to this policy are made in this file in the public repository, so its history shows every version. Questions go to the repository's issues: <https://github.com/iannitram/save-relay/issues>.
