// SPDX-License-Identifier: MIT
// Adapted from iannitram/ACNH-Universal at 5d403cb8 (crates/core/src/hub.rs, hub/host.rs), which
// adapted its discovery and transport from iannitram/totk-universal at
// 80148e16e60b5ca5d34ca87d3ef3360567490352 (crates/core/src/hub.rs 27-285). See NOTICE.
//! The home-network hub (#433, behind the `hub` feature): a device finds the build computer on
//! the home network, pairs with it once, and pulls the prepared game from it instead of from a
//! cloud account. Ported from ACNH-Universal in pieces; this one is the ground every later piece
//! stands on:
//!
//! - `net`: which addresses count as the home network (`is_home_network`: private ranges, link
//!   local, and the owner's tailnet), this device's own home and tailnet addresses, and the
//!   addresses a hub listens on.
//! - `stream`: the byte stream every hub protocol runs over (`Stream`), a TCP one that refuses a
//!   peer outside the home network before a byte is sent (`TcpHubStream`), and an in-memory pair
//!   for tests (`MemoryHubStream`).
//! - `discover`: announce a hub, and find one, over mDNS: one service for every app, the app id
//!   in the TXT record (`announce`, `discover`, `SERVICE`).
//! - `peers`: the devices this one paired with: names in `peers.json` in a folder the app names
//!   (private), each pairing key in the host's credential store, wiped from memory once used; the
//!   remembered hub in `hub.json` (`HubPeers`, `remember_peer`, `forget_peer`).
//! - `session`: a hub's pairing window (`PairingSession`: open five minutes, one attempt at a
//!   time, closed by a success or three failures) and the owner's answer.
//! - `pair`: the pairing exchange by numeric comparison (X25519, HKDF-SHA256, a commitment so a
//!   man in the middle gets one guess in a million), with the app's own magic and labels
//!   (`PairWire`: an app that already shipped pairing passes its own values, a new one takes
//!   `PairWire::for_app`).
//! - `channel`: the sealed transfer channel (mutual HMAC-SHA256 handshake over fresh 256-bit
//!   salts and target, then length-prefixed ChaCha20-Poly1305 frames with directional keys and
//!   monotonic counter nonces), configured per app by `ChannelWire`.
//! - `service`: TCP hub request routing (one header carrying a per-app `RouteWire` magic, the
//!   operation `Pair`, `Files` or `Report`, the target `HostOs` and the device name;
//!   `REQUEST_TIMEOUT` before the header, `IO_TIMEOUT` for `Files` transfers, paired-device
//!   enforcement, and a `RequestHandler` trait for pluggable handlers).
//! - `fleet`: what each paired device last reported (`DeviceRecord`, the private `fleet` file) and
//!   whether the device that made the latest save runs another build (`drift`).
//! - `host`: what a running hub reports (`RequestRecord` and its one-line display, never the
//!   pairing digits; `HostStatus`), and the `RequestHook` a routed request is reported to once.
//! - `publish`: a build computer offers a prepared game (`publish`: copy it into
//!   `<hub>/<app-id>/<os>/<build>/` with the gamefiles v1 `manifest.json` written last, keep the
//!   newest two, and `newest` to serve the newest valid one).
//! - `files`: serving and pulling a published game-files tree over a sealed channel (`serve_files`,
//!   `pull_files`, `pull_hub`, `FilesWire`: manifest or short refusal frame, device have-list,
//!   64 KiB chunks opened through `gamefiles::fsx`, and installation through
//!   `gamefiles::engine::external::External`).
//!
//! Failures are `Error::Hub`, or `Error::Pairing(PairFailure)` for a pairing that ended without
//! a peer; both are code `hub`, and a message never carries a key or a file's bytes.

pub mod channel;
pub mod discover;
pub mod files;
pub mod fleet;
pub mod host;
pub mod net;
pub mod pair;
pub mod peers;
pub mod publish;
pub mod service;
pub mod session;
pub mod stream;

pub use crate::error::PairFailure;
pub use channel::{
    handshake, handshake_device_in, handshake_hub_in, handshake_peer, transfer_error, Channel,
    ChannelWire, CHUNK_SIZE, SAVE_RELAY_CHANNEL_TAG,
};
pub use discover::{announce, discover, Announcement, Found, SERVICE};
pub use files::{
    chunk_aad, hub_peer, pull_files, pull_files_in, pull_from_stream, pull_hub, refusal_reason,
    serve_files, serve_files_in, sweep_hub_stage, FilesWire, PullOptions, PullOutcome, PullReport,
    HUB_STAGE_DIR, MAX_REFUSAL_CHARS, SAVE_RELAY_FILES_TAG,
};
pub use fleet::{
    drift, latest_save_device, read_fleet, remove_record, save_record, DeviceRecord, Drift,
    FLEET_FILE, MAX_FLEET_BYTES, MAX_RECORDS,
};
pub use host::{
    FilesHandler, HostConfig, HostStatus, HubHost, RequestHook, RequestRecord, MAX_CONNECTIONS,
    MAX_CONNECTIONS_PER_ADDRESS,
};
pub use net::{is_home_network, local_home_address, local_tailnet_address, pick_listen_addresses};
pub use pair::{
    pair_device_in, pair_failure, pair_hub_in, DeviceAttempt, PairWire, PAIR_VERSION,
    PAIR_VERSION_3, SAVE_RELAY_MAGIC,
};
pub use peers::{
    find_paired, find_paired_with, find_peer, forget_peer, pairing_key, peers_path, read_hub,
    read_paired_state, read_peers, remember_hub, remember_peer, remove_peer, HubPeers,
    PairedChoice, PairedState, Peer, RememberedHub, HUB_FILE, PEERS_FILE,
};
pub use publish::{is_build_name, newest, Published};
pub use service::{
    connect, name_ok, pair_context, pair_hub, read_route, report_hub, send_report, serve_pair,
    serve_report, serve_request, serve_request_hooked, serve_request_reported, write_route,
    DevicePairing, FleetWire, Operation, RequestHandler, RequestReport, RouteWire,
    MAX_DEVICE_NAME_LEN, REQUEST_TIMEOUT, SAVE_RELAY_ROUTE_PREFIX, UNPAIRED_DEVICE,
};
pub use session::{
    Clock, PairingSession, Refused, SystemClock, WaitingDevice, CODE_LIFETIME, MAX_FAILED_ATTEMPTS,
    PAIR_WAIT,
};
pub use stream::{MemoryHubStream, Stream, TcpHubStream, IO_TIMEOUT};
