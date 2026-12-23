//! Dropbox OAuth 2.0 (PKCE, `S256`) sign-in with no browser on the 3DS console (#341, #619).
//!
//! The 3DS has no browser suitable for Dropbox sign-in, so the console uses save-relay's
//! existing Dropbox no-redirect authorization code flow ([`save_relay::oauth`]):
//!
//! 1. [`start`] (or [`start_with_client`]) generates a 32-byte random PKCE verifier, its `S256`
//!    challenge, a random `state`, and the Dropbox authorization URL for the save-relay App
//!    folder scope with `token_access_type=offline` and no `redirect_uri`.
//! 2. The console screen layer (a separate issue) encodes [`qr_payload`] as a QR code and can
//!    also display [`short_link`] for manual entry. No QR rendering dependency is pulled in here,
//!    and no URL shortener sits in the sign-in flow.
//! 3. The owner approves access on a phone, reads the authorization code Dropbox shows, and
//!    types or pastes it into the console.
//! 4. [`finish`] exchanges that code and the PKCE verifier through [`save_relay::oauth::finish_code`]
//!    over the caller's [`Transport`] (`CurlTransport` on the console) and stores only the refresh
//!    token in [`TokenStore`].
//!
//! The refresh token is written atomically (sibling temp file in the same folder, flushed and
//! synced, then renamed) so a half-written file is never read back. On Unix hosts the file mode
//! is `0600` (and newly created parent folders are `0700`); on the console's FAT32 SD card there
//! are no Unix permission bits, so the boundary is Dropbox's App folder scope and revocation
//! (`docs/adr/0005-3ds-direct-to-dropbox.md`). Nothing here logs a code, verifier, or token.

use save_relay::clients::{self, Client};
use save_relay::creds::Secret;
use save_relay::http::Transport;
use save_relay::local::{aside_path, card_rules_apply};
use save_relay::oauth::{self, Pending, Tokens, DROPBOX};
use save_relay::service::Service;
use save_relay::stamp::Clock;
use save_relay::{Error, Result};
use std::ffi::OsString;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};

/// Suggested SD-card path for the console's Dropbox refresh token file.
pub const DEFAULT_TOKEN_PATH: &str = "sdmc:/3ds/save-relay/dropbox.token";

/// Header line identifying a complete, version-1 3DS refresh-token file.
const TOKEN_FILE_HEADER: &str = "save-relay-3ds-token-v1";
/// Footer line required so a truncated file is never mistaken for a valid token.
const TOKEN_FILE_FOOTER: &str = "end";
/// Upper bound on a token file read from disk (prevents unbounded reads on a small console heap).
const MAX_TOKEN_FILE_BYTES: u64 = 16 * 1024;

/// An in-progress Dropbox PKCE sign-in waiting for the person to enter the code from Dropbox.
///
/// `Debug` redacts the PKCE verifier so formatting a session never leaks it.
#[derive(Clone, PartialEq, Eq)]
pub struct SignInSession {
    client: Client,
    pending: Pending,
    challenge: String,
    state: String,
}

impl fmt::Debug for SignInSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SignInSession")
            .field("url", &self.pending.url)
            .field("challenge", &self.challenge)
            .field("state", &self.state)
            .field("expires_at", &self.pending.expires_at)
            .field("verifier", &"***")
            .finish()
    }
}

impl SignInSession {
    /// The Dropbox authorization URL to open on a phone (no `redirect_uri`, no secrets).
    pub fn url(&self) -> &str {
        &self.pending.url
    }

    /// The exact UTF-8 bytes to encode in a QR code for this sign-in's URL.
    pub fn qr_payload(&self) -> &[u8] {
        qr_payload(self.url())
    }

    /// The link form to display for manual entry (the same URL; no URL shortener is used).
    pub fn short_link(&self) -> &str {
        short_link(self.url())
    }

    /// The `S256` PKCE code challenge embedded in the authorization URL.
    pub fn challenge(&self) -> &str {
        &self.challenge
    }

    /// The random OAuth `state` parameter embedded in the authorization URL.
    pub fn state(&self) -> &str {
        &self.state
    }

    /// Unix seconds after which this sign-in session expires and must be started again.
    pub fn expires_at(&self) -> u64 {
        self.pending.expires_at
    }

    /// The underlying save-relay [`Pending`] record (its `secret` field is a redacted [`Secret`]).
    pub fn pending(&self) -> &Pending {
        &self.pending
    }

    /// Exchange the typed or pasted Dropbox authorization `code` over `transport` and persist
    /// only the returned refresh token to `store`.
    pub fn finish(
        &self,
        code: &str,
        transport: &dyn Transport,
        store: &TokenStore,
        now: Clock,
    ) -> Result<Tokens> {
        finish(self, code, transport, store, now)
    }
}

/// Start a Dropbox sign-in using save-relay's shipped Dropbox app registration.
pub fn start(now: u64) -> Result<SignInSession> {
    start_with_client(clients::DROPBOX, now)
}

/// Start a Dropbox sign-in using an explicit app registration and OS random entropy.
pub fn start_with_client(client: Client, now: u64) -> Result<SignInSession> {
    let mut verifier_bytes = oauth::random_bytes()?;
    let state_bytes = oauth::random_bytes()?;
    let session = start_from_bytes(client, &verifier_bytes, &state_bytes, now);
    // Clear the stack copy of verifier entropy once wrapped in `Secret`.
    verifier_bytes.fill(0);
    session
}

/// Pure session builder from caller-supplied 32-byte verifier and state entropy.
///
/// Built directly on save-relay's [`oauth::verifier_from_bytes`], [`oauth::challenge`],
/// [`oauth::base64url`], and [`oauth::authorize_url`] for [`oauth::DROPBOX`] with an empty
/// `redirect_uri` (Dropbox's no-redirect authorization code flow).
pub fn start_from_bytes(
    client: Client,
    verifier_bytes: &[u8; 32],
    state_bytes: &[u8; 32],
    now: u64,
) -> Result<SignInSession> {
    let client = clients::registered(client, "Dropbox")?;
    let verifier = Secret::new(oauth::verifier_from_bytes(verifier_bytes));
    let challenge = oauth::challenge(verifier.expose());
    let state = oauth::base64url(state_bytes);
    let url = oauth::authorize_url(&DROPBOX, client.id, "", &challenge, &state);
    let expires_at = now.saturating_add(oauth::SIGN_IN_TIMEOUT);
    let pending = Pending {
        service: Service::Dropbox,
        url,
        user_code: None,
        expires_at,
        interval: 0,
        secret: verifier,
    };
    log::info!("3ds dropbox sign-in started (expires_at={expires_at})");
    Ok(SignInSession {
        client,
        pending,
        challenge,
        state,
    })
}

/// The exact UTF-8 bytes to encode into a QR code (QR Byte mode) for `url`.
///
/// Rendering the QR matrix is left to the console screen layer, so this crate needs no QR
/// rendering dependency.
pub fn qr_payload(url: &str) -> &[u8] {
    url.as_bytes()
}

/// The link form shown on screen when the person types the sign-in URL instead of scanning a QR.
///
/// Save-relay does not run or depend on a URL shortener so no third party sits in the sign-in
/// path; this returns `url` unchanged.
pub fn short_link(url: &str) -> &str {
    url
}

/// Finish a 3DS Dropbox sign-in: exchange `code` via [`oauth::finish_code`] over `transport`,
/// and store only the refresh token atomically in `store`.
///
/// A refused, empty, or expired code (or a reply without a refresh token) returns an error and
/// writes no token file. Nothing logs the code, verifier, or any token.
pub fn finish(
    session: &SignInSession,
    code: &str,
    transport: &dyn Transport,
    store: &TokenStore,
    now: Clock,
) -> Result<Tokens> {
    let tokens = match oauth::finish_code(
        &DROPBOX,
        session.client,
        &session.pending,
        Some(code),
        transport,
        now,
    ) {
        Ok(tokens) => tokens,
        Err(err) => {
            log::warn!("3ds dropbox sign-in exchange failed: {}", err.code());
            return Err(err);
        }
    };

    let Some(refresh) = tokens.refresh.as_ref() else {
        log::warn!("3ds dropbox sign-in failed: missing refresh token");
        return Err(Error::SignInFailed(
            "Dropbox did not return a refresh token".into(),
        ));
    };

    if let Err(err) = store.save(refresh) {
        log::warn!("3ds dropbox sign-in token store failed: {}", err.code());
        return Err(err);
    }

    log::info!("3ds dropbox sign-in finished; refresh token stored");
    Ok(tokens)
}

/// Single-token file store for the console's Dropbox refresh token on the SD card.
///
/// Writes go to a sibling temporary file in the same folder, are flushed and synced, and are
/// renamed into place so a crash mid-write never leaves a half-written file at `path`. On the
/// console's card the old token is set aside first (`save_relay::local::rename_replacing`): a
/// power loss at that point leaves no token at `path`, and [`Self::load`] puts one back.
///
/// Permissions:
/// - On Unix hosts (including host tests), newly created parent folders get mode `0700`, and both
///   the staging temp file and target file are restricted to mode `0600`.
/// - On the Nintendo 3DS console (`target_os = "horizon"`), the SD card is FAT32 and has no Unix
///   permission modes. Protection relies on Dropbox's App folder scope and token revocation from
///   Dropbox or the app's sign-out (`docs/adr/0005-3ds-direct-to-dropbox.md`).
pub struct TokenStore {
    path: PathBuf,
}

impl fmt::Debug for TokenStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TokenStore")
            .field("path", &self.path)
            .finish()
    }
}

impl TokenStore {
    /// Create a token store at `path`. Nothing is read or written until [`Self::load`],
    /// [`Self::save`], or [`Self::remove`] is called.
    pub fn new(path: impl Into<PathBuf>) -> TokenStore {
        TokenStore { path: path.into() }
    }

    /// The token file path on disk or SD card.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The sibling temporary path in the same folder used during atomic writes.
    pub fn temp_path(&self) -> Result<PathBuf> {
        temp_path_for(&self.path)
    }

    /// Atomically write `refresh_token` to the token file.
    ///
    /// Writes to a sibling temp file in the same folder with restrictive permissions where
    /// supported (`0600` on Unix), flushes and syncs it, closes the handle, and renames it into
    /// place. Any failure removes the temp file (best effort) and never includes token bytes in
    /// the returned error.
    pub fn save(&self, refresh_token: &Secret) -> Result<()> {
        let token = refresh_token.expose();
        if !is_valid_token_text(token) {
            return Err(Error::Credentials("the refresh token is invalid".into()));
        }
        self.save_lines(TOKEN_FILE_HEADER, &[token])
    }

    /// The write behind [`Self::save`], shared with the Nextcloud account file
    /// ([`crate::nextcloud_signin`]): `header`, then `values` one per line, then the footer. The
    /// caller refuses control characters in `values`, so none can hold a line break.
    pub(crate) fn save_lines(&self, header: &str, values: &[&str]) -> Result<()> {
        let parent = parent_dir(&self.path);
        create_private_dir(parent)?;
        let tmp = self.temp_path()?;

        let write_result = (|| -> std::io::Result<()> {
            let mut file = create_private_temp(&tmp)?;
            for line in std::iter::once(&header).chain(values) {
                file.write_all(line.as_bytes())?;
                file.write_all(b"\n")?;
            }
            file.write_all(TOKEN_FILE_FOOTER.as_bytes())?;
            file.write_all(b"\n")?;
            file.flush()?;
            sync_file(&file)?;
            Ok(())
        })();

        if write_result.is_err() {
            let _ = fs::remove_file(&tmp);
            log::warn!("3ds token file staging write failed");
            return Err(Error::Credentials(
                "the token file cannot be written".into(),
            ));
        }

        if let Err(err) = crate::sync::rename_atomic(&tmp, &self.path) {
            let _ = fs::remove_file(&tmp);
            log::warn!("3ds token file rename failed: {:?}", err.kind());
            return Err(Error::Credentials(
                "the token file cannot be written".into(),
            ));
        }

        make_private(&self.path)?;
        log::debug!("3ds token file written atomically");
        Ok(())
    }

    /// Read the stored refresh token, or `Ok(None)` when no sign-in is stored.
    ///
    /// While a token file exists only that file is read; if it is truncated or corrupt, returns
    /// `Error::Credentials` without echoing file bytes. When it is absent, a power loss while it
    /// was being replaced may have left a whole token beside it: the newest one is put back as
    /// the token file, and any other copy is deleted, so no sign-in stays on the card unseen.
    pub fn load(&self) -> Result<Option<Secret>> {
        self.load_lines(TOKEN_FILE_HEADER, |mut values| {
            let token = values.pop()?;
            (values.is_empty() && is_valid_token_text(token.expose())).then_some(token)
        })
    }

    /// The read behind [`Self::load`], shared with the Nextcloud account file: `parse` gets the
    /// lines [`Self::save_lines`] wrote between `header` and the footer, and answers `None` when
    /// they are not a whole sign-in. It checks how many there are, so a file cut off after a
    /// value that reads like the footer is not accepted. A copy beside the file is put back
    /// only when `parse` accepts it.
    pub(crate) fn load_lines<T>(
        &self,
        header: &str,
        parse: impl Fn(Vec<Secret>) -> Option<T>,
    ) -> Result<Option<T>> {
        match read_token_file(&self.path, header, &parse)? {
            Some(value) => Ok(Some(value)),
            None => self.recover(header, &parse),
        }
    }

    /// [`Self::load_lines`] without a token file: put back a whole copy, or delete what is not
    /// one.
    fn recover<T>(
        &self,
        header: &str,
        parse: &impl Fn(Vec<Secret>) -> Option<T>,
    ) -> Result<Option<T>> {
        for copy in self.copies_beside() {
            let Ok(Some(value)) = read_token_file(&copy, header, parse) else {
                continue;
            };
            if crate::sync::rename_atomic(&copy, &self.path).is_ok() {
                log::info!("3ds token file put back after an interrupted write");
                if self.remove_beside().is_err() {
                    log::warn!("3ds token copy cannot be removed");
                }
            } else {
                // Still a sign-in: the app shows it, so sign-out can delete the copy.
                log::warn!("3ds token file cannot be put back");
            }
            return Ok(Some(value));
        }
        self.remove_beside()?;
        Ok(None)
    }

    /// Where a copy of a sign-in can be beside the token file, the newest first: the temporary
    /// file, and the old token set aside on the console's card
    /// ([`save_relay::local::aside_path`]).
    fn copies_beside(&self) -> Vec<PathBuf> {
        [self.temp_path().ok(), aside_path(&self.path)]
            .into_iter()
            .flatten()
            .collect()
    }

    /// Whether the token file or any copy beside it is there, readable or not.
    pub fn has_any_copy(&self) -> bool {
        self.copies_beside()
            .iter()
            .chain([&self.path])
            .any(|path| fs::symlink_metadata(path).is_ok())
    }

    /// Remove the stored token file and every other copy of a sign-in beside it: the temporary
    /// file, and the old token set aside on the console's card. Missing files are `Ok`; all
    /// three are tried.
    pub fn remove(&self) -> Result<()> {
        let beside = self.remove_beside();
        remove_files(std::slice::from_ref(&self.path)).and(beside)
    }

    fn remove_beside(&self) -> Result<()> {
        remove_files(&self.copies_beside())
    }
}

/// Delete each of `paths`, trying all of them. A missing file is `Ok`.
fn remove_files(paths: &[PathBuf]) -> Result<()> {
    let mut failed = false;
    for path in paths {
        match fs::remove_file(path) {
            Ok(()) => log::info!("3ds token file removed"),
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(_) => failed = true,
        }
    }
    if failed {
        log::warn!("3ds token file cannot be removed");
        return Err(Error::Credentials(
            "the token file cannot be removed".into(),
        ));
    }
    Ok(())
}

/// What `parse` makes of the lines between `header` and the footer in the file at `path`, or
/// `Ok(None)` when there is no such file. No error or log line holds any byte of the file.
fn read_token_file<T>(
    path: &Path,
    header: &str,
    parse: &impl Fn(Vec<Secret>) -> Option<T>,
) -> Result<Option<T>> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(_) => {
            log::warn!("3ds token file cannot be opened");
            return Err(Error::Credentials("the token file cannot be read".into()));
        }
    };

    let len = file
        .metadata()
        .map_err(|_| Error::Credentials("the token file cannot be read".into()))?
        .len();
    if len > MAX_TOKEN_FILE_BYTES {
        log::warn!("3ds token file exceeds size limit");
        return Err(Error::Credentials("the token file is too large".into()));
    }

    // Pre-sized and wrapped in `Secret` immediately so the raw file contents are wiped on
    // drop whether parsing succeeds or fails.
    let mut raw = String::with_capacity(len as usize);
    if file.read_to_string(&mut raw).is_err() {
        let _wipe = Secret::new(raw);
        log::warn!("3ds token file is not readable UTF-8");
        return Err(Error::Credentials("the token file cannot be read".into()));
    }
    let raw = Secret::new(raw);
    let Some(value) = parse_token_file(raw.expose(), header).and_then(parse) else {
        log::warn!("3ds token file is incomplete or unreadable");
        return Err(Error::Credentials(
            "the token file is incomplete or unreadable".into(),
        ));
    };
    log::debug!("3ds token file loaded");
    Ok(Some(value))
}

fn is_valid_token_text(token: &str) -> bool {
    !token.is_empty()
        && !token
            .bytes()
            .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
}

/// The lines between `header` and the footer, or `None` when either is missing.
fn parse_token_file(text: &str, header: &str) -> Option<Vec<Secret>> {
    if !text.ends_with('\n') {
        return None;
    }
    let mut lines = text.lines();
    if lines.next() != Some(header) || lines.next_back() != Some(TOKEN_FILE_FOOTER) {
        return None;
    }
    Some(lines.map(|line| Secret::new(line.to_owned())).collect())
}

fn parent_dir(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

fn temp_path_for(path: &Path) -> Result<PathBuf> {
    let name = path
        .file_name()
        .ok_or_else(|| Error::Credentials("the token file path has no file name".into()))?;
    let mut tmp_name = OsString::from(".");
    tmp_name.push(name);
    tmp_name.push(".tmp");
    Ok(parent_dir(path).join(tmp_name))
}

fn sync_file(file: &File) -> std::io::Result<()> {
    match file.sync_all() {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::Unsupported => Ok(()),
        Err(err) => Err(err),
    }
}

/// Set the owner-only `mode` on `path` where files have Unix mode bits; nothing elsewhere. The
/// console is in the `unix` family, but its card has no modes and `chmod` there only fails, so
/// under the card's rules nothing asks for one.
fn set_private_mode(path: &Path, mode: u32) -> std::io::Result<()> {
    #[cfg(unix)]
    if !card_rules_apply() {
        use std::os::unix::fs::PermissionsExt;
        return fs::set_permissions(path, fs::Permissions::from_mode(mode));
    }
    let _ = (path, mode);
    Ok(())
}

fn create_private_temp(path: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    if !card_rules_apply() {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(path)?;
    // Tighten in case a stale temp file already existed with looser mode bits.
    set_private_mode(path, 0o600)?;
    Ok(file)
}

fn make_private(path: &Path) -> Result<()> {
    set_private_mode(path, 0o600)
        .map_err(|_| Error::Credentials("the token file cannot be made private".into()))
}

fn create_private_dir(dir: &Path) -> Result<()> {
    if dir.is_dir() {
        return Ok(());
    }
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    if !card_rules_apply() {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(dir)
        .map_err(|_| Error::Credentials("the token folder cannot be made".into()))?;
    set_private_mode(dir, 0o700)
        .map_err(|_| Error::Credentials("the token folder cannot be made".into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use log::{LevelFilter, Log, Metadata, Record};
    use save_relay::fake::{FakeDropbox, REFRESH_TOKEN, SIGN_IN_CODE};
    use save_relay::http::{Request, Response};
    use save_relay::oauth::TokenSource;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex, OnceLock};

    const TEST_CLIENT: Client = Client {
        id: "test-3ds-dropbox-key",
        secret: None,
    };

    /// RFC 7636 Appendix B 32-byte verifier input.
    const RFC_OCTETS: [u8; 32] = [
        116, 24, 223, 180, 151, 153, 224, 37, 79, 250, 96, 125, 216, 173, 187, 186, 22, 212, 37,
        77, 105, 214, 191, 240, 91, 88, 5, 88, 83, 132, 141, 121,
    ];
    const RFC_VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
    const RFC_CHALLENGE: &str = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";

    /// A unique temp folder for one test, removed on drop.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Scratch {
            let dir = std::env::temp_dir().join(format!(
                "save-relay-3ds-signin-{name}-{}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Scratch(dir)
        }

        fn token_path(&self) -> PathBuf {
            self.0.join("dropbox.token")
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn parse_query(url: &str) -> HashMap<String, String> {
        let query = url.split_once('?').map(|(_, q)| q).unwrap_or("");
        query
            .split('&')
            .filter(|pair| !pair.is_empty())
            .map(|pair| {
                let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
                (percent_decode(k), percent_decode(v))
            })
            .collect()
    }

    fn percent_decode(s: &str) -> String {
        let mut out = Vec::with_capacity(s.len());
        let bytes = s.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'%' && i + 2 < bytes.len() {
                if let Ok(b) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                    out.push(b);
                    i += 3;
                    continue;
                }
            } else if bytes[i] == b'+' {
                out.push(b' ');
                i += 1;
                continue;
            }
            out.push(bytes[i]);
            i += 1;
        }
        String::from_utf8_lossy(&out).into_owned()
    }

    struct FixedReplyTransport {
        status: u16,
        body: String,
    }

    impl Transport for FixedReplyTransport {
        fn send(&self, _request: &Request) -> Result<Response> {
            Ok(Response::new(self.status, self.body.clone()))
        }
    }

    struct CaptureLogger {
        lines: Mutex<Vec<String>>,
    }

    impl Log for CaptureLogger {
        fn enabled(&self, _metadata: &Metadata<'_>) -> bool {
            true
        }

        fn log(&self, record: &Record<'_>) {
            let line = format!(
                "[{}] {}: {}",
                record.level(),
                record.target(),
                record.args()
            );
            self.lines
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(line);
        }

        fn flush(&self) {}
    }

    static TEST_LOGGER: CaptureLogger = CaptureLogger {
        lines: Mutex::new(Vec::new()),
    };
    static LOGGER_INIT: OnceLock<()> = OnceLock::new();

    fn install_capture_logger() {
        LOGGER_INIT.get_or_init(|| {
            let _ = log::set_logger(&TEST_LOGGER);
            log::set_max_level(LevelFilter::Trace);
        });
    }

    #[test]
    fn verifier_length_and_charset() {
        let first = start(1_000).expect("start succeeds");
        let second = start(1_000).expect("second start succeeds");

        let verifier = first.pending().secret.expose();
        assert_eq!(verifier.len(), 43, "32 random bytes base64url is 43 chars");
        assert!(
            (43..=128).contains(&verifier.len()),
            "RFC 7636 verifier length range"
        );
        assert!(
            verifier
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-._~".contains(&b)),
            "verifier must use RFC 7636 unreserved characters only"
        );
        assert_ne!(
            verifier,
            second.pending().secret.expose(),
            "each session generates a fresh verifier"
        );
        assert_ne!(
            first.state(),
            second.state(),
            "each session generates a fresh state"
        );
    }

    #[test]
    fn challenge_matches_rfc7636_vector() {
        let session = start_from_bytes(TEST_CLIENT, &RFC_OCTETS, &[0x42; 32], 1_000)
            .expect("deterministic start succeeds");
        assert_eq!(session.pending().secret.expose(), RFC_VERIFIER);
        assert_eq!(session.challenge(), RFC_CHALLENGE);
    }

    #[test]
    fn authorize_url_has_app_folder_scope_offline_challenge_and_no_secrets() {
        let session = start_from_bytes(TEST_CLIENT, &RFC_OCTETS, &[0x11; 32], 1_000)
            .expect("start_from_bytes succeeds");
        let url = session.url();

        assert!(url.starts_with("https://www.dropbox.com/oauth2/authorize?"));
        let params = parse_query(url);
        assert_eq!(
            params.get("client_id").map(String::as_str),
            Some(TEST_CLIENT.id)
        );
        assert!(
            !params.contains_key("redirect_uri"),
            "no-redirect code flow omits redirect_uri"
        );
        assert_eq!(
            params.get("response_type").map(String::as_str),
            Some("code")
        );
        assert_eq!(params.get("scope").map(String::as_str), Some(DROPBOX.scope));
        assert_eq!(
            params.get("code_challenge").map(String::as_str),
            Some(RFC_CHALLENGE)
        );
        assert_eq!(
            params.get("code_challenge_method").map(String::as_str),
            Some("S256")
        );
        assert_eq!(
            params.get("state").map(String::as_str),
            Some(session.state())
        );
        assert_eq!(
            params.get("token_access_type").map(String::as_str),
            Some("offline")
        );

        // No verifier or client secret may ever appear in the URL.
        assert!(!url.contains(RFC_VERIFIER));
        assert!(!url.contains("code_verifier"));
        assert!(!url.contains("client_secret"));
        assert!(!url.contains("refresh_token"));
        assert!(!url.contains("access_token"));
    }

    #[test]
    fn qr_payload_returns_exact_bytes_for_fixed_url() {
        let fixed = "https://www.dropbox.com/oauth2/authorize?client_id=key1&response_type=code\
            &scope=account_info.read%20files.metadata.read%20files.metadata.write\
            %20files.content.read%20files.content.write\
            &code_challenge=E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM\
            &code_challenge_method=S256&state=fixed-state&token_access_type=offline";
        let payload = qr_payload(fixed);
        assert_eq!(payload, fixed.as_bytes());
        assert_eq!(std::str::from_utf8(payload).unwrap(), fixed);

        let session = start_from_bytes(TEST_CLIENT, &RFC_OCTETS, &[0x22; 32], 1_000).unwrap();
        assert_eq!(session.qr_payload(), session.url().as_bytes());
    }

    #[test]
    fn short_link_returns_the_same_url() {
        let fixed = "https://www.dropbox.com/oauth2/authorize?client_id=key1&response_type=code";
        assert_eq!(short_link(fixed), fixed);

        let session = start_from_bytes(TEST_CLIENT, &RFC_OCTETS, &[0x33; 32], 1_000).unwrap();
        assert_eq!(session.short_link(), session.url());
    }

    struct RecordingTransport<'a, T: Transport> {
        inner: &'a T,
        bodies: Mutex<Vec<String>>,
    }

    impl<T: Transport> Transport for RecordingTransport<'_, T> {
        fn send(&self, request: &Request) -> Result<Response> {
            self.bodies
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(String::from_utf8_lossy(&request.body).into_owned());
            self.inner.send(request)
        }
    }

    #[test]
    fn code_exchange_against_fake_dropbox_stores_refresh_token() {
        let dir = Scratch::new("exchange");
        let nested = dir.0.join("sdmc").join("dropbox.token");
        let store = TokenStore::new(&nested);
        let fake = Arc::new(FakeDropbox::new());
        let recorded = RecordingTransport {
            inner: fake.as_ref(),
            bodies: Mutex::new(Vec::new()),
        };

        let session = start_with_client(TEST_CLIENT, 1_000).expect("start succeeds");
        let tokens = session
            .finish(&format!("  {SIGN_IN_CODE}\n"), &recorded, &store, || 1_050)
            .expect("code exchange succeeds against FakeDropbox");

        assert_eq!(tokens.access.expose(), "fake-access-1");
        assert_eq!(
            tokens.refresh.as_ref().map(Secret::expose),
            Some(REFRESH_TOKEN)
        );
        assert_eq!(
            fake.requests(),
            vec!["POST https://api.dropboxapi.com/oauth2/token".to_string()]
        );

        let bodies = recorded.bodies.lock().unwrap();
        assert_eq!(bodies.len(), 1);
        let form = parse_query(&format!("?{}", bodies[0]));
        assert_eq!(
            form.get("grant_type").map(String::as_str),
            Some("authorization_code")
        );
        assert_eq!(form.get("code").map(String::as_str), Some(SIGN_IN_CODE));
        assert_eq!(
            form.get("client_id").map(String::as_str),
            Some(TEST_CLIENT.id)
        );
        assert_eq!(
            form.get("code_verifier").map(String::as_str),
            Some(session.pending().secret.expose())
        );
        assert!(!form.contains_key("redirect_uri"));
        assert!(!form.contains_key("client_secret"));

        let loaded = store
            .load()
            .expect("load succeeds")
            .expect("refresh token was written");
        assert_eq!(loaded.expose(), REFRESH_TOKEN);
        assert!(
            !store.temp_path().unwrap().exists(),
            "staging temp file must not linger after atomic rename"
        );

        // Only the refresh token is written on disk (never access token, code, or verifier).
        let raw_on_disk = fs::read_to_string(&nested).unwrap();
        assert!(raw_on_disk.contains(REFRESH_TOKEN));
        assert!(!raw_on_disk.contains(tokens.access.expose()));
        assert!(!raw_on_disk.contains(SIGN_IN_CODE));
        assert!(!raw_on_disk.contains(session.pending().secret.expose()));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let file_mode = fs::metadata(&nested).unwrap().permissions().mode() & 0o777;
            let dir_mode = fs::metadata(nested.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(file_mode, 0o600, "token file must be mode 0600 on Unix");
            assert_eq!(dir_mode, 0o700, "created token folder must be mode 0700");
        }

        // Prove the stored refresh token feeds save-relay's TokenSource against FakeDropbox.
        let source = TokenSource::new(&DROPBOX, TEST_CLIENT, loaded, fake.clone(), || 2_000);
        let refreshed = source.bearer().expect("stored refresh token refreshes");
        assert_eq!(refreshed.expose(), "fake-access-2");
    }

    #[test]
    fn refused_or_expired_code_leaves_no_token_file() {
        let dir = Scratch::new("refused");
        let store = TokenStore::new(dir.token_path());
        let fake = FakeDropbox::new();
        let session = start_with_client(TEST_CLIENT, 1_000).unwrap();

        // Refused by FakeDropbox (invalid_grant -> ReauthNeeded).
        let err = finish(&session, "wrong-code", &fake, &store, || 1_050)
            .expect_err("wrong code must fail");
        assert_eq!(err, Error::ReauthNeeded("Dropbox".into()));
        assert!(!store.path().exists());
        assert!(!store.temp_path().unwrap().exists());
        assert!(store.load().unwrap().is_none());

        // Refused with access_denied.
        let denied = FixedReplyTransport {
            status: 400,
            body: r#"{"error":"access_denied","error_description":"user refused"}"#.into(),
        };
        let err = finish(&session, SIGN_IN_CODE, &denied, &store, || 1_050)
            .expect_err("access_denied must fail");
        assert!(matches!(err, Error::SignInFailed(_)), "{err:?}");
        assert!(!store.path().exists());

        // Expired session fails before contacting Dropbox.
        assert_eq!(session.expires_at(), 1_000 + oauth::SIGN_IN_TIMEOUT);
        let fresh_fake = FakeDropbox::new();
        let err = finish(&session, SIGN_IN_CODE, &fresh_fake, &store, || {
            1_000 + oauth::SIGN_IN_TIMEOUT
        })
        .expect_err("expired session must fail");
        assert_eq!(
            err,
            Error::SignInFailed("the code expired: run setup again".into())
        );
        assert!(fresh_fake.requests().is_empty());
        assert!(!store.path().exists());

        // Blank code fails before contacting Dropbox.
        let err = finish(&session, "  \n", &fresh_fake, &store, || 1_050)
            .expect_err("blank code must fail");
        assert!(matches!(err, Error::SignInFailed(_)), "{err:?}");
        assert!(fresh_fake.requests().is_empty());
        assert!(!store.path().exists());

        // Reply lacking a refresh token writes no file.
        let no_refresh = FixedReplyTransport {
            status: 200,
            body: r#"{"access_token":"only-access","expires_in":3600}"#.into(),
        };
        let err = finish(&session, SIGN_IN_CODE, &no_refresh, &store, || 1_050)
            .expect_err("missing refresh_token must fail");
        assert!(matches!(err, Error::SignInFailed(_)), "{err:?}");
        assert!(!store.path().exists());
    }

    #[test]
    fn half_written_temp_file_and_truncated_target_are_never_read_back() {
        let dir = Scratch::new("atomic");
        let store = TokenStore::new(dir.token_path());
        let tmp = store.temp_path().unwrap();

        // A crash mid-write that left only a half-written temp file yields no token.
        fs::write(&tmp, "save-relay-3ds-token-v1\npartial-uncommitted-token").unwrap();
        assert!(store.load().unwrap().is_none());

        // After a clean save, a later half-written temp file never replaces the intact token.
        store.save(&Secret::new("intact-refresh-token")).unwrap();
        assert!(!tmp.exists());
        fs::write(&tmp, "save-relay-3ds-token-v1\nhalf-written-replacement").unwrap();
        assert_eq!(
            store.load().unwrap().unwrap().expose(),
            "intact-refresh-token"
        );

        // Even if the target file itself is truncated mid-write, load refuses it without leaking.
        for truncated in [
            "save-relay-3ds-token-v1\nhalf-secret-999",
            "save-relay-3ds-token-v1\nhalf-secret-999\n",
            "save-relay-3ds-token-v1\nhalf-secret-999\nend",
            "wrong-header\nhalf-secret-999\nend\n",
            "save-relay-3ds-token-v1\n\nend\n",
        ] {
            fs::write(store.path(), truncated).unwrap();
            let err = store
                .load()
                .expect_err("truncated or corrupt token file must be rejected");
            assert_eq!(err.code(), "credentials");
            assert!(!err.to_string().contains("half-secret-999"));
            assert!(!format!("{err:?}").contains("half-secret-999"));
        }

        // Remove clears both the target and any leftover temp file.
        store.remove().unwrap();
        assert!(!store.path().exists());
        assert!(!tmp.exists());
    }

    #[cfg(unix)]
    #[test]
    fn existing_looser_files_are_tightened_to_0600() {
        use std::os::unix::fs::PermissionsExt;
        let dir = Scratch::new("tighten");
        let store = TokenStore::new(dir.token_path());
        let tmp = store.temp_path().unwrap();
        fs::write(store.path(), "old").unwrap();
        fs::set_permissions(store.path(), fs::Permissions::from_mode(0o644)).unwrap();
        fs::write(&tmp, "stale").unwrap();
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o644)).unwrap();

        store.save(&Secret::new("fresh-token")).unwrap();
        let mode = fs::metadata(store.path()).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert!(!tmp.exists());
    }

    /// Turns the console card's rules on for this thread until dropped.
    struct CardRules(bool);

    impl CardRules {
        fn new() -> Self {
            Self(crate::sync::simulate_card_rules(true))
        }
    }

    impl Drop for CardRules {
        fn drop(&mut self) {
            crate::sync::simulate_card_rules(self.0);
        }
    }

    #[test]
    fn a_sign_in_is_stored_and_replaced_under_the_cards_rules() {
        let dir = Scratch::new("card");
        let store = TokenStore::new(dir.0.join("nested").join("dropbox.token"));
        let _card = CardRules::new();
        for token in ["first-token", "second-token"] {
            store.save(&Secret::new(token)).unwrap();
            assert_eq!(store.load().unwrap().unwrap().expose(), token);
        }
        let left: Vec<_> = fs::read_dir(store.path().parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(left, ["dropbox.token"]);
        // No mode was asked for: the card has none, and `chmod` fails there.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
            let plain = dir.0.join("plain");
            fs::write(&plain, "x").unwrap();
            assert_eq!(mode(store.path()), mode(&plain));
            let plain_dir = dir.0.join("plain-dir");
            fs::create_dir(&plain_dir).unwrap();
            assert_eq!(
                mode(store.path().parent().unwrap()),
                mode(&plain_dir),
                "the folder's mode"
            );
        }
    }

    /// What a power loss can leave when the token file itself is absent: the newest whole token
    /// is put back, and nothing is left beside it.
    #[test]
    fn an_interrupted_replace_is_put_back_or_cleared() {
        let whole = |token: &str| format!("{TOKEN_FILE_HEADER}\n{token}\n{TOKEN_FILE_FOOTER}\n");
        let half = format!("{TOKEN_FILE_HEADER}\nhalf-tok");
        let _card = CardRules::new();
        for (name, temp, old, expected) in [
            ("both", Some(whole("new")), Some(whole("old")), Some("new")),
            ("half", Some(half.clone()), Some(whole("old")), Some("old")),
            ("old", None, Some(whole("old")), Some("old")),
            ("temp", Some(whole("new")), None, Some("new")),
            ("none", Some(half.clone()), Some(half), None),
        ] {
            let dir = Scratch::new(&format!("interrupted-{name}"));
            let store = TokenStore::new(dir.0.join("dropbox.token"));
            if let Some(text) = temp {
                fs::write(store.temp_path().unwrap(), text).unwrap();
            }
            if let Some(text) = old {
                fs::write(dir.0.join(".dropbox.token.old"), text).unwrap();
            }
            // The second read finds what the first one put back.
            for _ in 0..2 {
                let token = store.load().unwrap();
                assert_eq!(token.as_ref().map(Secret::expose), expected, "{name}");
            }
            assert_eq!(store.path().exists(), expected.is_some(), "{name}");
            let left = fs::read_dir(&dir.0).unwrap().count();
            assert_eq!(left, usize::from(expected.is_some()), "{name}");
        }
    }

    /// A power loss or a failed remove can leave the old token set aside, and a half-written one
    /// in the temporary file: sign-out deletes both, with or without a token file.
    #[test]
    fn sign_out_deletes_every_copy_of_a_sign_in() {
        let dir = Scratch::new("sign-out");
        let store = TokenStore::new(dir.0.join("dropbox.token"));
        for signed_in in [true, false] {
            if signed_in {
                store.save(&Secret::new(REFRESH_TOKEN)).unwrap();
            }
            fs::write(dir.0.join(".dropbox.token.old"), "old-token").unwrap();
            fs::write(store.temp_path().unwrap(), "half-token").unwrap();
            store.remove().unwrap();
            assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 0);
        }
    }

    /// A copy that will not go is an error, and the token file is deleted all the same.
    #[test]
    fn sign_out_reports_a_copy_it_cannot_delete() {
        let dir = Scratch::new("sign-out-refused");
        let store = TokenStore::new(dir.0.join("dropbox.token"));
        store.save(&Secret::new(REFRESH_TOKEN)).unwrap();
        fs::create_dir(dir.0.join(".dropbox.token.old")).unwrap();
        let error = store.remove().unwrap_err();
        assert!(!error.to_string().contains(REFRESH_TOKEN));
        assert!(!store.path().exists());
    }

    #[test]
    fn logging_never_contains_code_verifier_or_tokens() {
        install_capture_logger();
        let start_idx = TEST_LOGGER
            .lines
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len();

        let dir = Scratch::new("logging");
        let store = TokenStore::new(dir.token_path());
        let fake = FakeDropbox::new();

        let session = start_from_bytes(TEST_CLIENT, &RFC_OCTETS, &[0x55; 32], 1_000).unwrap();
        let refused_code = "refused-secret-code-999";

        let refused_err = finish(&session, refused_code, &fake, &store, || 1_010).unwrap_err();
        let expired_err = finish(&session, SIGN_IN_CODE, &fake, &store, || 2_000).unwrap_err();
        let tokens = finish(&session, SIGN_IN_CODE, &fake, &store, || 1_020).unwrap();
        let loaded = store.load().unwrap().unwrap();
        store.remove().unwrap();

        // Also check Debug and Display formatting of all public values and errors.
        let formatted = [
            format!("{session:?}"),
            format!("{store:?}"),
            format!("{tokens:?}"),
            format!("{loaded:?}"),
            format!("{loaded}"),
            format!("{refused_err:?}"),
            format!("{refused_err}"),
            format!("{expired_err:?}"),
            format!("{expired_err}"),
        ];

        let captured: Vec<String> =
            TEST_LOGGER.lines.lock().unwrap_or_else(|e| e.into_inner())[start_idx..].to_vec();

        assert!(
            captured
                .iter()
                .any(|line| line.contains("3ds dropbox sign-in")),
            "expected captured log lines from signin, got: {captured:?}"
        );

        let secrets = [
            RFC_VERIFIER,
            SIGN_IN_CODE,
            refused_code,
            REFRESH_TOKEN,
            tokens.access.expose(),
        ];

        for line in captured.iter().chain(formatted.iter()) {
            for secret in secrets {
                assert!(
                    !line.contains(secret),
                    "secret leaked into log or debug output: {line}"
                );
            }
        }
    }
}
