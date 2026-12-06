//! save-relay on a Nintendo 3DS: the console app's platform layer (#341).
//!
//! - [`http::CurlTransport`]: save-relay's [`save_relay::http::Transport`] over libcurl and
//!   mbedTLS, so the Dropbox backend runs on the console unchanged. Certificate and host-name
//!   checks are always on.
//! - `ctr_fs` (console only): a title's save data or extdata archive through the FS service:
//!   list, read, write, delete and commit.
//! - [`skip`]: titles whose saves must not be synced.
//!
//! Parts are adapted from dwalker109/cloudpoint (MIT); see `NOTICE` and each file's header.

pub mod http;
pub mod skip;

#[cfg_attr(not(target_os = "horizon"), allow(dead_code))]
#[path = "ctr_fs/path.rs"]
mod ctr_path;

#[cfg(target_os = "horizon")]
pub mod ctr_fs;
