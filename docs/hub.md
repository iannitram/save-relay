# Home-network hub: local game-file builds and pulls

Status: **implemented in `src/hub/` and `src/cli/hub.rs`** (Cargo feature `hub`, [ADR 0013](adr/0013-home-network-hub.md)) and **not yet device-verified**. Automated unit and socket tests run in CI, while agent-run hardware checks on two home-network desktops ([#533](https://github.com/iannitram/save-relay/issues/533)) and on an Android device over Wi-Fi ([#536](https://github.com/iannitram/save-relay/issues/536)) remain open.

*Credit: Adapted from `iannitram/ACNH-Universal` at commit `d088071a0c69674ad3d38ca55c1cb2a9a44c6b2e` (MIT), with discovery, peers-file, and framed-channel origins adapted from `iannitram/totk-universal` at commit `80148e16e60b5ca5d34ca87d3ef3360567490352`; see [`NOTICE`](../NOTICE).*

A home-network hub lets a build computer publish a port's prepared game-file folder locally and serve it straight over home Wi-Fi, Ethernet, or a tailnet to your own paired computers, handhelds, and Android devices — without uploading test builds to cloud storage first. On the pulling device, files stage and install through the same [`gamefiles::engine::external`](assets.md#files-another-transport-fetched-483) verifier, `.part` resume cache, and atomic update journal used by cloud game-file downloads.

## Command line (`save-relay hub`)

Every `save-relay hub` subcommand takes `--app <id>` (a portable app ID: 1–128 ASCII characters of `a-z`, `0-9`, `.`, `_`, `-`, starting with a letter or digit). Every subcommand except the long-running `hub serve` supports `--json` for single-line launcher envelopes (`hub serve` refuses `--json` with exit code `2`).

```text
save-relay hub publish --app <id> --os <os> --from <dir> [--build-id <id>] [--json]
save-relay hub serve   --app <id> --name <name> --address <ip:port> [--pair]
save-relay hub find    --app <id> [--wait-ms <n>] [--os <os>] [--json]
save-relay hub pair    --app <id> --address <ip:port> --hub <name> [--json]
save-relay hub paired  --app <id> [--wait-ms <n>] [--json]
save-relay hub pull    --app <id> [--address <ip:port>] [--wait-ms <n>] --dest <dir> --state <dir> [--json]
save-relay hub peers   --app <id> [--json]
save-relay hub forget  --app <id> <name> [--json]
```

### Build computer commands

- **`save-relay hub publish --app <id> --os <os> --from <dir> [--build-id <id>]`** (`src/hub/publish.rs`, #500): validates `--from` (either checking every file in an existing v1 `manifest.json` by size and SHA-256 or generating one with the optional printable-ASCII `--build-id` label, refusing symlinks and device-owned paths such as `user/` or `config.ini`), copies the payload into `<data>/save-relay/hub/<app-id>/<os>/<build>/` (`<build>` is the first 16 lowercase hex digits of the manifest SHA-256), writes `manifest.json` last so a partial publish is never served, and prunes older builds beyond the newest two (`KEEP_BUILDS = 2`). `<os>` is `android`, `ios`, `linux`, `macos`, `windows`, or `3ds` (note that `3ds` uses direct cloud CIA piece installs rather than hub pulls). Publishing identical bytes again is a no-op.
- **`save-relay hub serve --app <id> --name <name> --address <ip:port> [--pair]`** (`src/hub/host.rs`, `src/cli/hub.rs`, #526, #528): starts `HubHost` for `<app-id>` over the builds published under `<data>/save-relay/hub/<app-id>/` (runs until interrupted; refuses `--json`).
  - `--name <name>` (required) sets the hub display name advertised in mDNS and checked during pairing.
  - `--address <ip:port>` (required) binds the primary home-network or tailnet socket address (`hub::bind_listeners` over `hub::pick_listen_addresses`). When `--address` is a LAN address and this machine also has a tailnet interface (`hub::local_tailnet_address`), `hub serve` best-effort binds that tailnet IP on the same port (falling back to port `0`, and continuing on the primary listener if the tailnet bind fails), announcing `_save-relay._tcp.local.` over LAN mDNS and including `tailnet=<ip:port>` in the TXT record.
  - `--pair` arms the pairing window (`PairingSession`, open 5 minutes per window, one waiting attempt at a time, closed after 3 failed attempts and re-armed automatically while `--pair` is active). When a device asks to pair, the hub displays the waiting device name and six comparison digits and prompts you to confirm (`y`/`n`) within 2 minutes (`PAIR_WAIT`). Every attempt has its own id for as long as the hub runs, so an answer applies only to the device and digits it was asked about. Without `--pair`, pairing requests immediately receive `PairFailure::Closed` while already paired devices can still pull files.
- **`save-relay hub peers --app <id>`** (`src/hub/peers.rs`, #516): lists the names of devices paired with this hub for `<app-id>` (or `no paired devices`), reading `<data>/save-relay/hub/<app-id>/peers.json` and verifying each entry against the credential store. Never outputs a pairing key.
- **`save-relay hub forget --app <id> <name>`** (`src/hub/peers.rs`, #516): revokes a paired device by deleting its 32-byte key from the host credential store (`hub/<app-id>/<name>`) and removing `<name>` from `peers.json`. Use this immediately if a paired phone, tablet, or handheld is lost or retired.

### Client device commands

- **`save-relay hub find --app <id> [--wait-ms <n>] [--os <os>]`** (`src/hub/discover.rs`, #509): browses `_save-relay._tcp.local.` on the LAN for `--wait-ms` milliseconds (default `2000`), keeping only hubs whose TXT `app=` equals `<id>` (and whose `targets=` list includes `--os` when given) and whose addresses pass `hub::is_home_network`.
- **`save-relay hub pair --app <id> --address <ip:port> --hub <name>`** (`src/hub/pair.rs`, `src/hub/service.rs`, #520): connects to a hub running with `--pair`, runs the version-2 X25519 + HKDF numeric-comparison exchange, prints the six digits (or emits a `{"ok":true,"command":"hub-pair","stage":"confirm","data":{...}}` line under `--json`), and waits for `y`/`yes` or `n`/`no` on standard input. Only after both you and the hub confirm does the device save the derived 32-byte key in its credential store and record `--hub` and `--address` in `<data>/save-relay/hub/<app-id>/hub.json`.
- **`save-relay hub paired --app <id> [--wait-ms <n>]`** (`src/hub/peers.rs`, #529): resolves which paired hub to talk to right now. It browses mDNS for `--wait-ms` (default `2000`) to pick a live paired hub serving this platform's `HostOs`, and falls back to the remembered `hub.json` address (for example when reaching the hub across your tailnet away from LAN multicast).
- **`save-relay hub pull --app <id> [--address <ip:port>] [--wait-ms <n>] --dest <dir> --state <dir>`** (`src/hub/files.rs`, #524): connects to `--address` (or resolves the paired hub via `find_paired` using `--wait-ms`), opens the sealed channel, sends the index list of files already matching in `--dest` or staged in `--state/parts/`, streams missing files in 64 KiB sealed chunks, verifies every file's size and SHA-256 (on a second thread, so the connection never waits for a hash), and publishes into `--dest` through `gamefiles::engine::external::External`. `--dest` and `--state` must be separate folders on the same volume and never overlap save-relay's config, data, or remembered saves folders. Hashing what is already on disk may take longer than the hub waits for that list; when the connection fails there, the device connects once more and sends the list it has just computed. Pressing Ctrl-C stops cleanly at a chunk boundary, or after the last chunk while received files are still being checked, with exit code `7` (`cancelled`): nothing is published into `--dest`, and the `.part` files stay for the next run.

## First-run OS firewall prompt

The first time you run `save-relay hub serve`, your operating system's host firewall (Windows Defender Firewall, the macOS Application Firewall, or a Linux firewall such as `ufw` or `firewalld`) may prompt to allow incoming network connections for `save-relay`. Allow access on **Private / Home networks only** (never Public networks): `hub serve` needs UDP port `5353` on the LAN to answer mDNS discovery queries and its bound TCP port on your LAN (and optional tailnet interface) to accept `pair` and `files` connections.

## Who can reach the hub (home network and tailnet only)

Every hub listener, discovery response, and outbound client connection checks `hub::is_home_network(ip)` (`src/hub/net.rs`, `src/hub/stream.rs`) **by resolved IP address, never by hostname**, before opening or answering a socket:

- **Allowed IPv4:** loopback (`127.0.0.0/8`), RFC 1918 private networks (`10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`), link-local (`169.254.0.0/16`), and the CGNAT range used by tailnets (`100.64.0.0/10`).
- **Allowed IPv6:** loopback (`::1`), unique-local (`fc00::/7`, covering tailnet IPv6 addresses in `fd7a:115c:a1e0::/48`), and link-local (`fe80::/10`).
- **Always refused:** all public internet IPv4/IPv6 addresses, wildcard bind addresses (`0.0.0.0`, `::`), port `0`, and every IPv4-mapped IPv6 address (`::ffff:...`, even when the embedded IPv4 bytes look private, so dual-stack address mapping cannot slip past the IPv6 check).

mDNS multicast (`_save-relay._tcp.local.`) stays strictly on LAN interfaces; when the build computer also has a tailnet interface (`100.64.0.0/10`), `hub serve` binds that IP on the same port and advertises `tailnet=<ip:port>` inside the LAN TXT record so a paired device remembers or dials it directly.

## What goes on the wire and on disk

1. **Routing header (`src/hub/service.rs`).** Each TCP connection starts with an 8-byte per-app `RouteWire` magic (`SRLY` + 4 bytes of `SHA-256("save-relay/<app-id>/hub/route/v1")`), 1-byte operation (`Pair = 1` or `Files = 3`), 1-byte target `HostOs`, and the caller's UTF-8 device name (1–128 bytes). The whole header has `REQUEST_TIMEOUT` = 10 s, and so do the channel handshake and the pairing offer after it: each is one deadline, however many reads it takes. The long transfer timeout starts only once the handshake has checked the device's pairing key. `HubHost` caps active connections at `MAX_CONNECTIONS` (`32`) and at `MAX_CONNECTIONS_PER_ADDRESS` (`8`) from one address, accepting and closing a further one immediately. A hub reached only through a forwarder, where every device has the same address, can raise that with `HubHost::set_address_limit`.
2. **Commitment-first pairing (`src/hub/pair.rs`, `src/hub/session.rs`).** Under `PairWire::for_app(app_id)` (`SRLYPAR`, version 2, label `save-relay/<app-id>/hub/pair/v2`), the hub sends `SHA-256(label/commit || hub_key || hub_nonce)` **before** seeing the device's X25519 public key and nonce. After opening the commitment, both sides derive a 6-digit comparison code and session MAC keys via HKDF-SHA256 over the full transcript (including target `HostOs` and device name). An active man-in-the-middle cannot search for keys that match the six digits and gets at most a 1-in-1,000,000 chance per attempt, with every attempt requiring human confirmation on both screens inside a 3-failure window.
3. **Sealed transfer channel (`src/hub/channel.rs`, `src/hub/files.rs`).** `Files` requests verify that the device name is paired before running a mutual HMAC-SHA256 handshake over fresh 256-bit random salts and the target name (`ChannelWire`, `FilesWire`, `SRLYDAT2`). Both sides derive separate directional 256-bit **ChaCha20-Poly1305** keys and exchange length-prefixed AEAD frames with monotonic 64-bit counter nonces (zero-padded to 96 bits, never wrapping) and per-frame associated data (`manifest_aad`, `have_aad`, and `chunk_aad` binding the manifest SHA-256, file index, and 64 KiB chunk index). Keys, HKDF/HMAC intermediates, and AEAD states zeroize on drop.
4. **Local files and credentials (`src/hub/peers.rs`).**
   - **Pairing keys:** stored only in the host `CredentialStore` under `hub/<app-id>/<peer>` (`creds::hub_account`) — OS keyring on desktop, or the host app's credential callbacks (`FileCredentialStore` on Android).
   - **Hub state on the build machine:** `<data>/save-relay/hub/<app-id>/peers.json` (mode `0600`, holding paired device names only — any legacy file with `key_hex` is migrated atomically into `CredentialStore` on first read) and published builds under `<data>/save-relay/hub/<app-id>/<os>/<16-hex>/`.
   - **Remembered hub on the pulling device:** `<data>/save-relay/hub/<app-id>/hub.json` (mode `0600`, holding the paired hub's display name and last `ip:port`, plus `peers.json` naming that hub).
5. **Request log (`hub.log`).** `hub serve` writes one `RequestRecord` line per finished connection to `<data>/save-relay/hub.log`, rotating at **1 MiB** and keeping **5** files (`hub.log` and `hub.1.log` through `hub.4.log`). Each line records only the peer socket address, the paired device name (or `unpaired`), the operation (`pair` or `files`), `bytes_sent`, elapsed seconds, and `ok` or the sanitized error code — **never** the six pairing digits, pairing keys, or payload paths/bytes.

## Android integration (C interface and Kotlin wrapper)

Android apps built against the `.aar` (`save-relay-<version>-aarch64-linux-android.aar`, compiled with `--features ffi,hub`; see [`docs/android.md`](android.md)) discover, pair with, and pull from a hub without shelling out to the CLI:

| Operation | C interface (`include/save_relay.h`) | Kotlin (`org.saverelay.SaveRelay` & `HubMulticastLock.kt`) | Notes |
|---|---|---|---|
| Hub interface version | `save_relay_hub_version()` | `SaveRelay.HUB_VERSION`, `relay.hubVersion()` | Returns `1` when built with `hub` (`0` without), callable before `save_relay_init`; `save_relay_interface_version()` stays `1`. |
| Discover LAN hubs | `save_relay_hub_discover(app_id, timeout_ms)` | `relay.hubDiscover(context, appId, timeoutMs)` (and `relay.hubDiscover(appId, timeoutMs, multicastLock)`) | Acquires a non-reference-counted `WifiManager.MulticastLock` on Android while browsing `_save-relay._tcp.local.` for hubs serving `HostOs::Android` (`timeout_ms == 0` starts no mDNS), releasing it in `finally`. |
| Read paired state | `save_relay_hub_paired(app_id)` | `relay.hubPaired(appId)` | Offline disk read (`hub::read_paired_state`) returning `hub_name`, `hub_address` from `hub.json`, and paired `peers` from `peers.json` without running mDNS. |
| Start pairing | `save_relay_hub_pair_start(app_id, address, hub_name)` | `relay.hubPairStart(appId, address, hubName)` | Connects to `<ip:port>` `address` using this device's persisted hub identity (`<config>/save-relay/hub/device-id.txt`), declines any earlier unanswered attempt, and returns `data.digits` (6 digits) to display on screen. |
| Finish pairing | `save_relay_hub_pair_finish(accept)` | `relay.hubPairFinish(accept)` | Sends the MAC'd Accept (`accept = true` / `1`) or refusal (`false` / `0`), awaits the hub owner's confirmation, and persists the key via `SaveRelayHost.credentialSet` plus `peers.json` and `hub.json`. |
| Pull game files | `save_relay_hub_pull(app_id, address, dest_dir, state_dir)` | `relay.hubPull(context, appId, address, destDir, stateDir)` (and `relay.hubPull(appId, address, destDir, stateDir, multicastLock)`) | Blocks on a worker thread, staging into `stateDir` and publishing into `destDir` via `gamefiles::engine::external`. Pass `null` (or `""`) for `address` to resolve via `hub::find_paired` while holding `WifiManager.MulticastLock` on Android before falling back to `hub.json`. |
| Poll progress / cancel | `save_relay_game_files_progress()` / `save_relay_game_files_cancel()` | `relay.hubProgress()` / `relay.hubCancel()` (delegating to the shared `gameFilesProgress` / `gameFilesCancel` slot) | Hub pulls claim the same single process-wide download slot as cloud game-file downloads, so a concurrent cloud or hub download answers `busy` and progress/cancel work identically. |

See [`docs/android.md`](android.md) for `.aar` manifest permissions (`android.permission.INTERNET` and `android.permission.CHANGE_WIFI_MULTICAST_STATE`), Android 10–17 local-network multicast behavior, and `MulticastLock` fallback rules.

## What the hub does not do

- **No internet exposure:** public IPs are rejected before connecting or answering; there is no relay server, UPnP port mapping, or NAT traversal outside your own tailnet (`100.64.0.0/10` / `fc00::/7`).
- **No save sync:** game saves, save history, save cards, and open-elsewhere marks never travel through a hub; they sync directly with your configured cloud service(s) ([`docs/services.md`](services.md)).
- **No cloud accounts or OAuth tokens:** a hub neither reads nor distributes Dropbox, Google Drive, or Nextcloud credentials; `hub publish` and `hub serve` work on a machine that has never run `save-relay setup`.
- **No iOS / Swift hub client or 3DS hub client:** iOS support is after 1.0 (M18 / #370, so `SaveRelay.swift` has no hub wrapper), and the New 3DS XL installs packed CIA pieces from Dropbox or Google Drive ([ADR 0012](adr/0012-saves-and-installs-on-two-clouds.md)).
