# Privacy policy

save-relay is an open-source program that copies game saves and installs your prepared game files across your devices through storage or home-network peers you choose. This page covers the command line (including two-cloud mirroring and the home-network hub), the Steam Game Mode panel (Decky plugin), the local `save-relay panel` page, the Nintendo 3DS homebrew app (`3ds/`), and the library bundled in games, including Android and iOS apps. A host game may have its own privacy policy for features outside save-relay.

## What reaches the project

save-relay has no server or account of its own, analytics or crash reporting. It does not send your saves or sign-in tokens to the project. Network services receive the requests described below, including the connection's IP address.

## Where your data goes

Save sync uploads the files selected by the game's manifest, their history, and records containing relative file paths, sizes, modification times and SHA-256 hashes. It also uploads the game id, revisions, timestamps and device name, an open-elsewhere mark, and save cards (device, time, playtime when known, and an optional place name and picture). A picture can come from the game's sidecar or, for a wrapped Steam game, a Steam screenshot. These are personal data too; check the manifest's selected saves and what the game supplies. The implementation is in `src/scan.rs`, `src/transfer.rs`, `src/card.rs` and `src/presence.rs`.

This data goes to the service you pick at setup (and, when two-cloud mirroring is configured in `<config>/mirror.json` or `sdmc:/3ds/save-relay/clouds.json`, to **both** your primary and secondary services, `src/mirror/`), under your own account(s):

- **Nextcloud over WebDAV:** the configured save root (default `save-relay`) under the account's files root. The app password's permissions are set by the server; save-relay's folder choice does not narrow those permissions.
- **Google Drive:** save-relay asks for `drive.file`, covering files it created or was explicitly given access to through a supported app flow, rather than general Drive access. See [the service limits](services.md).
- **Dropbox:** the registered app's App folder, `Apps/<app name>/`. Games using the same save-relay app registration and Dropbox account share this folder: signing in from another bundled game does not create an isolated Dropbox folder for that game. Save trees and prepared game files occupy separate paths inside it. App-folder access does not isolate those games from each other's files within the folder (`src/clients.rs`, `src/dropbox.rs`).

save-relay talks directly from your device (including the Nintendo 3DS console app over libcurl + mbedTLS TLS with certificate and hostname checks always on, `3ds/src/http.rs`) to that service or pair of services. It does not encrypt files before upload: the service and anyone with access there can read them. Google's and Dropbox's own privacy policies cover what they hold. For plain `http://` WebDAV and private-CA limits, see [WebDAV transport security](services.md#webdav-transport-security-k15).

## Prepared game-file downloads

The installer reads a manifest and prepared payload files from the same chosen service and account (or from either configured cloud via `MirrorSource` when two clouds are set up, and to both clouds when you run `save-relay game-files publish ... --mirror` or `save-relay mirror copy`), normally under `game-files/<app-id>/<os>/` at the service's files root, apart from save data. Downloads send authenticated metadata and byte-range requests, revealing the requested app id, platform and file paths to the service; Dropbox uses `content.dropboxapi.com` for content and `api.dropboxapi.com` for its API. These operations download game files; the installer does not upload your local game files. Checkpoints, partial copies and completed files stay in the folders the app selects on your device. The manifest cannot select an arbitrary download host. See [`assets.md`](assets.md) and `src/gamefiles/`.

## Home-network hub

When you run `save-relay hub` (`src/hub/`, [`hub.md`](hub.md)), all hub traffic stays strictly on your home network (RFC 1918 private ranges, link-local, loopback) and your tailnet (`100.64.0.0/10`, `fc00::/7`), enforced by IP address in `src/hub/net.rs` before any socket connects or answers. mDNS discovery (`_save-relay._tcp.local.`) broadcasts the app id, the hub display name, supported target OS tokens, and an optional tailnet `ip:port` on the local LAN. After a one-time 6-digit numeric-comparison pairing (`src/hub/pair.rs`), file transfers ride over a mutually authenticated **ChaCha20-Poly1305** encrypted channel (`src/hub/channel.rs`); no cloud service or internet server receives hub traffic, and game saves never travel over the hub.

- **Stored on the hub computer:** `<data>/save-relay/hub/<app-id>/peers.json` (mode `0600`, holding paired device names only), published prepared builds under `<data>/save-relay/hub/<app-id>/<os>/<build>/`, `<data>/save-relay/hub/<app-id>/fleet` (mode `0600`: for each paired device that ran `save-relay hub report`, its name, system, save-relay version, build label, last sync time and free space, sent only when that command or a port asks), `<data>/save-relay/hub.log` (rotated at 1 MiB keeping 5 files, recording peer IP, paired device name or `unpaired`, operation, bytes sent, duration, and outcome — never the six pairing digits, keys, or file paths), and each 32-byte pairing key in the host credential store under `hub/<app-id>/<peer>`.
- **Stored on the pulling device:** `<data>/save-relay/hub/<app-id>/hub.json` (the paired hub's display name and last `ip:port`), `peers.json` (the hub's name), and the 32-byte pairing key in the host credential store. `save-relay hub forget --app <id> <name>` deletes a peer's key, name and fleet line on the hub.

## Other requests save-relay makes

The desktop Steam integration can also make these public requests, without save-service credentials or save contents:

- **Steam's public store** (`store.steampowered.com`): to tell whether an installed Steam game uses Steam Cloud, save-relay asks the store about that game by its app id, one game per request. Each answer is kept on your device for a week, unless you ask save-relay to check again.
- **The ludusavi data** (`raw.githubusercontent.com`): save-relay downloads the public ludusavi manifest, which says where games keep their saves, at most about once a week. GitHub sees that request.

## Sign-in and credentials

Signing in to Google Drive or Dropbox happens on the service's own page, through a browser or the code flow used in Game Mode. The desktop CLI keeps refresh tokens, Nextcloud app passwords, and hub pairing keys in Secret Service on Linux, Credential Manager on Windows, or Keychain on macOS. When two-cloud mirroring is configured (`mirror.json`), two sets of cloud refresh tokens are kept independently in the credential store under `service::token_account`. Access tokens are used in memory. Credentials are sent to their service for authentication, not uploaded as save files.

In Android and iOS builds, the host app supplies networking, credential storage and private folders through callbacks (`src/ffi.rs`). The Swift wrapper offers `SaveRelayKeychain`; Android's reference `FileCredentialStore` keeps credentials (including both clouds' refresh tokens and any hub pairing keys) in an app-private file. An embedding desktop port can also choose a private file store. These are host choices, so the OS credential-store promise does not apply to every bundled game. Android hosts must exclude credentials and save-relay state from cloud backup and device transfer; see [`android.md`](android.md). Host apps control background execution and any diagnostics they add.

The Nintendo 3DS console app (`3ds/`) talks directly to Dropbox and (when configured) Google Drive over TLS with certificate and hostname checks on (`3ds/src/http.rs`), and has no system credential store: it stores refresh tokens as plain files on the console's FAT32 SD card (`sdmc:/3ds/save-relay/dropbox.token` and `sdmc:/3ds/save-relay/gdrive.token`, alongside non-secret `sdmc:/3ds/save-relay/clouds.json`, written atomically and never holding an access token or sign-in code), sent only to that service for authentication. Because a FAT32 SD card has no OS permission bits, those token files are readable by anyone who has physical access to the SD card or by other homebrew running on the console, bounded by the services' narrow scopes (Dropbox App folder, Google `drive.file`). Deleting the token file (or signing out in the console app's Settings) signs the console out locally, and revoking access on Dropbox's connected-apps page or Google's third-party access page invalidates the token (#667).

To revoke access, remove save-relay from your Google account's third-party access page or Dropbox's connected apps, or revoke the Nextcloud app password. Revoking the shared Dropbox registration affects games using it. `save-relay sign-out --mirror` removes only the second cloud's local credential and `mirror.json`, while `save-relay sign-out` removes all configured cloud sign-ins on this device; switching service/account with `save-relay setup` removes the replaced primary sign-in and starts fresh, without moving or deleting cloud saves. `save-relay uninstall --forget` can remove the CLI's stored sign-in and state too; ordinary uninstall keeps them.

## Local files

On your device, save-relay reads and writes the saves folders of games you add, keeps configuration and sync records (including `<config>/mirror.json` and `<data>/save-relay/mirror-pending.json` when mirroring, plus `<data>/save-relay/hub/` when using a home-network hub), and may change Steam launch options with backups. Game-file downloads use separate destination and state folders. Removing the program does not delete cloud saves or downloaded payloads.

The local panel listens on `127.0.0.1`. Its initial top-level page supplies a random token and later requests need that token; Host checks and frame restrictions protect it from other web pages (`src/panel.rs`). It is not a security boundary against other programs already running as you. See [`SECURITY.md`](../SECURITY.md) for the threat model and private reporting route.

## Changes and contact

Changes to this policy are made in this file in the public repository, so its history shows every version. Questions go to the repository's issues: <https://github.com/iannitram/save-relay/issues>.
