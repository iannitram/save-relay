//! save-relay on a Nintendo 3DS: the console app's platform layer (#341).
//!
//! - [`http::CurlTransport`]: save-relay's [`save_relay::http::Transport`] over libcurl and
//!   mbedTLS, so the Dropbox backend runs on the console unchanged. Certificate and host-name
//!   checks are always on.
//! - [`signin`]: host-testable Dropbox OAuth (PKCE) sign-in with no browser on the console and
//!   atomic SD-card refresh-token storage (#619).
//! - [`drive_signin`]: host-testable Google Drive device-code sign-in with no browser on the
//!   console, the refresh token alone in its own SD-card file beside the Dropbox one (X19).
//! - [`install`]: the host-testable core of installing a published game from a cloud: plan (read
//!   `install.json`, check the version and the SD card's room), resumable piece downloads with a
//!   SHA-256 check each, and streaming them into the console's install service (X20, X21, #728).
//! - `ctr_fs` (console only): a title's save data or extdata archive through the FS service:
//!   list, read, write, delete and commit.
//! - [`skip`]: titles whose saves must not be synced.
//! - [`sync`]: the console's sync core (#677, #671, T12): [`sync::SaveArchive`], [`sync::Console`],
//!   [`sync::MemConsole`], [`sync::collect_title_set`], [`sync::TitleArchives`],
//!   [`sync::pull_title`] and [`sync::push_title`] (with `threeds::tie::resolve_conflict` and
//!   skip-list refusal).
//!
//! Parts are adapted from dwalker109/cloudpoint (MIT); see `NOTICE` and each file's header.

pub mod drive_signin;
pub mod http;
pub mod install;
pub mod signin;
pub mod skip;
pub mod sync;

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
