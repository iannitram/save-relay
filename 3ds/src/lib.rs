//! save-relay on a Nintendo 3DS: the console app's platform layer and screens (#341, #624, #731).
//!
//! - [`app`]: host-testable state machine and 50x30 / 40x30 screen text renderer for the title
//!   list, single-title push and pull, conflict backup notices, game library installer, cloud
//!   source picker, resumable piece progress/cancel, and two-cloud settings (#624, #731). Zero
//!   `ctru` dependencies.
//! - [`http::CurlTransport`]: save-relay's [`save_relay::http::Transport`] over libcurl and
//!   mbedTLS, so the Dropbox, Google Drive and Nextcloud backends run on the console unchanged.
//!   Certificate and host-name checks are always on.
//! - [`tls_proof`]: host-testable TLS handshake proof runner and token-free report formatter for
//!   the console TLS proof app (`save-relay-tls-proof.3dsx`, #623).
//! - [`signin`]: host-testable Dropbox OAuth (PKCE) sign-in with no browser on the console and
//!   atomic SD-card refresh-token storage (#619).
//! - [`drive_signin`]: host-testable Google Drive device-code sign-in with no browser on the
//!   console, the refresh token alone in its own SD-card file beside the Dropbox one (X19).
//! - [`nextcloud_signin`]: host-testable Nextcloud sign-in with an app password over `https://`
//!   only, in its own SD-card file (#398, after 1.0).
//! - [`install`]: the host-testable core of installing a published game from a cloud: plan (read
//!   `install.json`, check the version and the SD card's room), resumable piece downloads with a
//!   SHA-256 check each, and streaming them into the console's install service (X20, X21, #728).
//! - `ctr_am` (console only): the console's `InstallTarget` over libctru's AM service (SD installs
//!   only) and `FSUSER_GetSdmcArchiveResource` (#729).
//! - `ctr_fs` (console only): a title's save data or extdata archive through the FS service:
//!   list, read, write, delete and commit.
//! - [`seen`]: when a title's save on this console last changed, for the conflict rule (#850).
//! - [`skip`]: titles whose saves must not be synced.
//! - [`sync`]: the console's sync core (#677, #671, #620, #730): [`sync::SaveArchive`],
//!   [`sync::Console`], [`sync::MemConsole`], [`sync::collect_title_set`], [`sync::TitleArchives`],
//!   [`sync::pull_title`], [`sync::push_title`], [`sync::pull_title_mirrored`],
//!   [`sync::push_title_mirrored`], [`sync::retry_title_pending`] and [`sync::CloudsSettings`].
//! - `ui` (console only): thin `ctru-rs` input and console-drawing shell driving [`app`].
//!
//! Parts are adapted from dwalker109/cloudpoint (MIT); see `NOTICE` and each file's header.

pub mod app;
pub mod drive_signin;
pub mod http;
pub mod install;
pub mod nextcloud_signin;
pub mod seen;
pub mod signin;
pub mod skip;
pub mod sync;
pub mod tls_proof;

#[cfg_attr(not(target_os = "horizon"), allow(dead_code))]
#[path = "ctr_fs/path.rs"]
mod ctr_path;

#[cfg_attr(not(target_os = "horizon"), allow(dead_code))]
#[path = "ctr_am/cia.rs"]
mod ctr_cia;

#[cfg(target_os = "horizon")]
pub mod ctr_am;

#[cfg(target_os = "horizon")]
pub mod ctr_fs;

#[cfg(target_os = "horizon")]
pub mod ui;
