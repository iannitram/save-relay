//! Google Drive OAuth 2.0 device-code sign-in with no browser on the 3DS console (X19).
//!
//! The console has no browser, so Drive sign-in uses Google's device-code flow (RFC 8628), the
//! same one save-relay's Game Mode path uses: [`save_relay::oauth::start_code`] asks the device
//! endpoint with the "TVs and Limited Input devices" client ([`save_relay::clients::GOOGLE_DEVICE`])
//! and the narrow `drive.file` scope only, and [`save_relay::oauth::finish_code_with_sleep`] polls
//! the token endpoint until the person approved on a phone.
//!
//! 1. [`start`] returns a [`DriveSession`]: the short [`DriveSession::user_code`] to show on the
//!    console screen, the [`DriveSession::url`] page a QR code is encoded from
//!    ([`DriveSession::qr_payload`], exactly the URL's bytes, rendered by the console screen layer
//!    as for [`crate::signin`]), and when the sign-in expires.
//! 2. The owner opens the page on a phone, types the code, and approves the narrow access.
//! 3. [`finish`] polls until the sign-in is approved, refused or expired, then stores only the
//!    refresh token, alone, in a [`crate::signin::TokenStore`] (the same atomic write and framing
//!    as the Dropbox token file) at [`DRIVE_TOKEN_PATH`], a file beside, never inside, the
//!    Dropbox token file.
//!
//! An expired session, a refusal, or a reply without a refresh token is `Error::SignInFailed` and
//! writes no token file. Nothing here logs a code or a token. Not built for the console or run
//! against live Google; see `docs/3ds.md`.

use save_relay::clients::{self, Client};
use save_relay::http::Transport;
use save_relay::oauth::{self, Pending, GOOGLE};
use save_relay::stamp::Clock;
use save_relay::{Error, Result};
use std::fmt;

/// Suggested SD-card path for the console's Google Drive refresh token file: beside, never
/// inside, the Dropbox token file ([`crate::signin::DEFAULT_TOKEN_PATH`]).
pub const DRIVE_TOKEN_PATH: &str = "sdmc:/3ds/save-relay/gdrive.token";

/// An in-progress Google Drive device-code sign-in waiting for the person to approve it on a
/// phone with the code shown on the console screen.
///
/// `Debug` redacts the device code so formatting a session never leaks it.
#[derive(Clone, PartialEq, Eq)]
pub struct DriveSession {
    client: Client,
    pending: Pending,
}

impl fmt::Debug for DriveSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DriveSession")
            .field("url", &self.pending.url)
            .field("user_code", &self.pending.user_code)
            .field("expires_at", &self.pending.expires_at)
            .field("interval", &self.pending.interval)
            .field("device_code", &"***")
            .finish()
    }
}

impl DriveSession {
    /// The short code the person types at [`Self::url`] on a phone.
    pub fn user_code(&self) -> &str {
        self.pending.user_code.as_deref().unwrap_or_default()
    }

    /// The page the person opens on a phone (`https://www.google.com/device`).
    pub fn url(&self) -> &str {
        &self.pending.url
    }

    /// The exact UTF-8 bytes of [`Self::url`], for the console screen layer to encode as a QR
    /// code (the same rule as [`crate::signin::qr_payload`]).
    pub fn qr_payload(&self) -> &[u8] {
        self.url().as_bytes()
    }

    /// Unix seconds after which this sign-in expires and must be started again.
    pub fn expires_at(&self) -> u64 {
        self.pending.expires_at
    }
}

/// Start a Google Drive sign-in: the device-code request for the `drive.file` scope only, over
/// `transport` (the "TVs and Limited Input devices" client, `clients::GOOGLE_DEVICE`). Nothing
/// is stored; the session must be finished within its expiry.
pub fn start(transport: &dyn Transport, now: u64) -> Result<DriveSession> {
    let pending = oauth::start_code(&GOOGLE, clients::GOOGLE_DEVICE, transport, now)?;
    log::info!(
        "3ds drive sign-in started (expires_at={})",
        pending.expires_at
    );
    Ok(DriveSession {
        client: clients::GOOGLE_DEVICE,
        pending,
    })
}

/// Finish a Google Drive device-code sign-in: poll the token endpoint over `transport` until the
/// person approved it on a phone, sleeping `interval` seconds between polls through `sleep` (the
/// console screen layer can keep the UI alive meanwhile), then store only the returned refresh
/// token atomically in `store`.
///
/// An expired session, a refusal, or a reply without a refresh token returns `Error::SignInFailed`
/// and writes no token file. Nothing logs the device code or any token.
pub fn finish(
    session: &DriveSession,
    transport: &dyn Transport,
    now: Clock,
    sleep: &dyn Fn(u64),
    store: &crate::signin::TokenStore,
) -> Result<()> {
    let tokens = match oauth::finish_code_with_sleep(
        &GOOGLE,
        session.client,
        &session.pending,
        None,
        transport,
        now,
        sleep,
    ) {
        Ok(tokens) => tokens,
        Err(err) => {
            log::warn!("3ds drive sign-in failed: {}", err.code());
            return Err(err);
        }
    };

    let Some(refresh) = tokens.refresh.as_ref() else {
        log::warn!("3ds drive sign-in failed: missing refresh token");
        return Err(Error::SignInFailed(
            "Google Drive did not return a refresh token".into(),
        ));
    };

    if let Err(err) = store.save(refresh) {
        log::warn!("3ds drive sign-in token store failed: {}", err.code());
        return Err(err);
    }

    log::info!("3ds drive sign-in finished; refresh token stored");
    Ok(())
}
