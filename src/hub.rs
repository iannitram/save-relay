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
//!
//! Failures are `Error::Hub`, code `hub`; the message never carries a key or a file's bytes.

pub mod discover;
pub mod net;
pub mod stream;

pub use discover::{announce, discover, Announcement, Found, SERVICE};
pub use net::{is_home_network, local_home_address, local_tailnet_address, pick_listen_addresses};
pub use stream::{MemoryHubStream, Stream, TcpHubStream, IO_TIMEOUT};
