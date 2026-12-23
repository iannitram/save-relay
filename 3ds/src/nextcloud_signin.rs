//! Nextcloud sign-in on the 3DS console (#398, after 1.0): the server address, the user name and
//! an app password typed once, checked against the server and then kept in their own SD-card
//! file ([`NEXTCLOUD_TOKEN_PATH`]). Saves travel over save-relay's [`WebDav`] through the
//! console's transport, which always checks the certificate and the host name.
//!
//! Only `https://` is accepted, private addresses included, and the address may not carry a user
//! name, a query or control characters. The file is written and read by [`TokenStore`], so a
//! half-written or cut-off file is never read back. The console's FAT32 SD card has no
//! permission bits: anything that runs on the console can read the app password, and revoking it
//! in Nextcloud is what makes it useless. Nothing here logs the address, user name or password,
//! and no error repeats what was typed or names the server.

use crate::signin::TokenStore;
use save_relay::creds::Secret;
use save_relay::http::{Request, Response, Transport};
use save_relay::webdav::{files_url, WebDav};
use save_relay::{Error, Result};
use std::fmt;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::Arc;

/// Suggested SD-card path for the console's Nextcloud account file.
pub const NEXTCLOUD_TOKEN_PATH: &str = "sdmc:/3ds/save-relay/nextcloud.token";

/// Header line of a complete, version-1 Nextcloud account file.
const FILE_HEADER: &str = "save-relay-3ds-nextcloud-v1";

/// Longest server address, user name and app password accepted, in bytes.
const MAX_SERVER_BYTES: usize = 512;
const MAX_USER_BYTES: usize = 256;
const MAX_PASSWORD_BYTES: usize = 512;

/// A checked Nextcloud server address, user name and app password.
///
/// `Debug` redacts the password, and the address and user name, which are the owner's own.
pub struct NextcloudAccount {
    server: String,
    user: String,
    password: Secret,
}

impl fmt::Debug for NextcloudAccount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NextcloudAccount")
            .field("server", &"***")
            .field("user", &"***")
            .field("password", &"***")
            .finish()
    }
}

impl NextcloudAccount {
    /// Check what was typed. Spaces around the address and the user name are dropped; the
    /// password is taken as it is. `Error::Usage` says what is wrong without repeating it.
    pub fn new(server: &str, user: &str, password: Secret) -> Result<Self> {
        let server = check_server(server.trim())?;
        let user = user.trim();
        if user.is_empty()
            || user.len() > MAX_USER_BYTES
            || user == "."
            || user == ".."
            || user.contains(['/', ':'])
            || user.contains(char::is_control)
        {
            return Err(usage(
                "Enter your Nextcloud user name (not an email address).",
            ));
        }
        let text = password.expose();
        if text.is_empty() || text.len() > MAX_PASSWORD_BYTES || text.contains(char::is_control) {
            return Err(usage("Enter the app password from Nextcloud."));
        }
        Ok(Self {
            server,
            user: user.to_string(),
            password,
        })
    }

    /// The server address, `https://...`, without a trailing `/`.
    pub fn server(&self) -> &str {
        &self.server
    }

    /// The Nextcloud user name.
    pub fn user(&self) -> &str {
        &self.user
    }

    /// The WebDAV client for this account over `transport`. Its errors name no host.
    // `WebDav` takes an `Arc`, and `dyn Transport` is not `Sync`, as in `save_relay::oauth`.
    #[allow(clippy::arc_with_non_send_sync)]
    pub fn open(&self, transport: Arc<dyn Transport>) -> Result<WebDav> {
        Ok(WebDav::new(
            &files_url(&self.server, &self.user)?,
            &self.user,
            Secret::new(self.password.expose()),
            Arc::new(HostlessErrors { inner: transport }),
        ))
    }
}

/// The transport given, with the server's name taken out of its errors: a transport starts an
/// `Unreachable` text with the host, which for Nextcloud is the owner's own server and may
/// reach neither a log nor a screen.
struct HostlessErrors {
    inner: Arc<dyn Transport>,
}

impl HostlessErrors {
    fn clean<T>(request: &Request, result: Result<T>) -> Result<T> {
        result.map_err(|err| match err {
            Error::Unreachable(text) => {
                let host = request.url.split('/').nth(2).unwrap_or("");
                let reason = text
                    .strip_prefix(host)
                    .and_then(|rest| rest.strip_prefix(": "))
                    .unwrap_or(&text);
                Error::Unreachable(format!("Nextcloud: {reason}"))
            }
            other => other,
        })
    }
}

impl Transport for HostlessErrors {
    fn send(&self, request: &Request) -> Result<Response> {
        Self::clean(request, self.inner.send(request))
    }

    fn send_streaming(&self, request: &Request, body: &mut dyn Read, len: u64) -> Result<Response> {
        Self::clean(request, self.inner.send_streaming(request, body, len))
    }

    fn send_to(&self, request: &Request, sink: &mut dyn Write, max: u64) -> Result<Response> {
        Self::clean(request, self.inner.send_to(request, sink, max))
    }
}

fn usage(text: &str) -> Error {
    Error::Usage(text.to_string())
}

/// `server` as it is stored: `https://`, a host and perhaps a port and folder, no trailing `/`.
fn check_server(server: &str) -> Result<String> {
    let bad = || usage("The server address must look like https://cloud.example.org");
    let rest = match server.split_once("://") {
        Some((scheme, rest)) if scheme.eq_ignore_ascii_case("https") => rest,
        _ => return Err(usage("The server address must start with https://")),
    };
    if server.len() > MAX_SERVER_BYTES
        || server.contains(|c: char| c.is_control() || c.is_whitespace())
        || rest.contains(['?', '#', '\\'])
    {
        return Err(bad());
    }
    let rest = rest.trim_end_matches('/');
    let authority = rest.split('/').next().unwrap_or("");
    if authority.contains('@') {
        return Err(usage(
            "Leave the user name and password out of the address.",
        ));
    }
    if authority.is_empty() || authority.starts_with(':') {
        return Err(bad());
    }
    Ok(format!("https://{rest}"))
}

/// The Nextcloud account file on the SD card.
#[derive(Debug)]
pub struct NextcloudStore {
    file: TokenStore,
}

impl NextcloudStore {
    /// A store at `path`. Nothing is read or written until asked.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            file: TokenStore::new(path),
        }
    }

    /// The stored account, `Ok(None)` when none is stored, and an error that repeats none of the
    /// file when it is cut off, corrupt or holds what [`NextcloudAccount::new`] refuses. An
    /// account whose replacement a power loss cut short is put back as [`TokenStore::load`] does.
    pub fn load(&self) -> Result<Option<NextcloudAccount>> {
        self.file
            .load_lines(FILE_HEADER, |values| match values.as_slice() {
                [server, user, password] => NextcloudAccount::new(
                    server.expose(),
                    user.expose(),
                    Secret::new(password.expose()),
                )
                .ok(),
                _ => None,
            })
    }

    /// Write `account` atomically, as [`TokenStore::save`] does.
    pub fn save(&self, account: &NextcloudAccount) -> Result<()> {
        self.file.save_lines(
            FILE_HEADER,
            &[&account.server, &account.user, account.password.expose()],
        )
    }

    /// Whether the file or any copy beside it is there, readable or not.
    pub fn has_any_copy(&self) -> bool {
        self.file.has_any_copy()
    }

    /// Delete the file and every copy beside it, as [`TokenStore::remove`] does.
    pub fn remove(&self) -> Result<()> {
        self.file.remove()
    }
}

/// Ask the server for the account's files root (`PROPFIND`, depth 0) over `transport` and, only
/// when it answers, store the account. A refused password (`Error::AuthFailed`), a wrong address
/// or a certificate that does not check out stores nothing.
pub fn sign_in(
    account: &NextcloudAccount,
    transport: Arc<dyn Transport>,
    store: &NextcloudStore,
) -> Result<()> {
    if let Err(err) = account.open(transport)?.check_root() {
        log::warn!("3ds nextcloud sign-in failed: {}", err.code());
        return Err(err);
    }
    store.save(account)?;
    log::info!("3ds nextcloud sign-in finished; account stored");
    Ok(())
}
