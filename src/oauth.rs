//! Signing in to Google Drive and Dropbox (SPEC.md M6, M10; docs/adr/0002-storage-backends.md).
//!
//! OAuth 2.0 for a desktop app with PKCE (RFC 7636, `S256`): no secret is relied on, and the
//! narrow scope is part of every sign-in request (M10). Three ways to finish a sign-in:
//!
//! - **Browser** (the default): open the system browser on `authorize_url`, wait on a loopback
//!   redirect (`http://127.0.0.1:<port>/`, std `TcpListener`), exchange the code.
//! - **Code, Dropbox**: no redirect; Dropbox shows a code that the person types back
//!   (`setup --no-browser`, then `setup --finish` with the code on standard input).
//! - **Device, Google**: a short code shown on screen and typed at google.com/device on a
//!   phone (RFC 8628), polled by `setup --finish`. This is the Game Mode path.
//!
//! The refresh token goes to the credential store (`service::token_account`) and nowhere
//! else; access tokens live in memory only (`TokenSource`). A refresh token the service rotates
//! is stored the moment it is issued (`TokenSource::storing_rotation_in`), and a store that
//! refuses it stops the command with `Error::TokenNotStored` (K8). Token-endpoint forms and
//! answers are wiped from memory once read, and every token is a `Secret`, wiped when dropped.
//! The pure parts (PKCE, URLs, the redirect, token answers, expiry) are separate functions so
//! each is tested on its own.

use crate::clients::Client;
use crate::creds::{json_secret, CredentialStore, Secret};
use crate::error::{Error, Result};
use crate::http::{Request, Transport};
use crate::service::Service;
use crate::stamp::Clock;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use std::collections::BTreeMap;
use std::fmt;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use zeroize::{Zeroize, Zeroizing};

/// Refresh an access token this many seconds before it expires.
pub const REFRESH_MARGIN: u64 = 60;

/// How long `sign_in_browser` waits for the redirect before `Error::SignInFailed`.
pub const SIGN_IN_TIMEOUT: u64 = 300;

/// One service's OAuth endpoints and the narrow access it asks for (M10).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Provider {
    pub service: Service,
    pub authorize_url: &'static str,
    pub token_url: &'static str,
    /// The revocation endpoint; `None` when the service has no token to revoke.
    pub revoke_url: Option<&'static str>,
    /// The device-code endpoint (Google only).
    pub device_url: Option<&'static str>,
    /// Space-separated scopes, sent in every sign-in request.
    pub scope: &'static str,
    /// Extra query pairs for `authorize_url`, appended in this order.
    pub extra: &'static [(&'static str, &'static str)],
}

/// Google: `drive.file` only (files this app created; never the rest of the Drive).
/// `access_type=offline` and `prompt=consent` make Google return a refresh token every time.
pub const GOOGLE: Provider = Provider {
    service: Service::Gdrive,
    authorize_url: "https://accounts.google.com/o/oauth2/v2/auth",
    token_url: "https://oauth2.googleapis.com/token",
    revoke_url: Some("https://oauth2.googleapis.com/revoke"),
    device_url: Some("https://oauth2.googleapis.com/device/code"),
    scope: "https://www.googleapis.com/auth/drive.file",
    extra: &[("access_type", "offline"), ("prompt", "consent")],
};

/// Dropbox: an App folder app, so these scopes reach only `Apps/<app>/`.
/// `token_access_type=offline` makes Dropbox return a refresh token.
pub const DROPBOX: Provider = Provider {
    service: Service::Dropbox,
    authorize_url: "https://www.dropbox.com/oauth2/authorize",
    token_url: "https://api.dropboxapi.com/oauth2/token",
    revoke_url: Some("https://api.dropboxapi.com/2/auth/token/revoke"),
    device_url: None,
    scope: "account_info.read files.metadata.read files.metadata.write files.content.read files.content.write",
    extra: &[("token_access_type", "offline")],
};

/// The provider for a service; `None` for Nextcloud.
pub fn provider(service: Service) -> Option<&'static Provider> {
    match service {
        Service::Gdrive => Some(&GOOGLE),
        Service::Dropbox => Some(&DROPBOX),
        Service::Nextcloud => None,
    }
}

/// Base64url without padding (RFC 4648 §5): `b"hi?"` -> `"aGk_"`; `[0xfb, 0xff]` -> `"-_8"`.
pub fn base64url(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(ALPHABET[((n >> 18) & 0x3f) as usize] as char);
        out.push(ALPHABET[((n >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(ALPHABET[((n >> 6) & 0x3f) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(ALPHABET[(n & 0x3f) as usize] as char);
        }
    }
    out
}

/// A PKCE code verifier from 32 random bytes: their base64url, 43 characters.
pub fn verifier_from_bytes(bytes: &[u8; 32]) -> String {
    base64url(bytes)
}

/// The PKCE `S256` challenge: base64url of the SHA-256 of the verifier's ASCII. RFC 7636
/// appendix B: `"dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"` ->
/// `"E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"`.
pub fn challenge(verifier: &str) -> String {
    use sha2::{Digest, Sha256};
    base64url(&Sha256::digest(verifier.as_bytes()))
}

/// 32 bytes from the OS's secure random source (the `getrandom` crate, pure Rust, added by
/// its issue). Failure is `Error::SignInFailed("no secure random source")`.
pub fn random_bytes() -> Result<[u8; 32]> {
    let mut bytes = [0u8; 32];
    getrandom::getrandom(&mut bytes)
        .map_err(|_| crate::error::Error::SignInFailed("no secure random source".into()))?;
    Ok(bytes)
}

/// `application/x-www-form-urlencoded` pairs joined with `&`, in the given order: keep
/// `A-Z a-z 0-9 - . _ ~`, every other UTF-8 byte as `%XX` (uppercase hex; a space is `%20`).
/// `[("a", "b c"), ("x", "1&2")]` -> `"a=b%20c&x=1%262"`.
///
/// Pre-sized to the exact output length so pushing a token or code never reallocates and leaves
/// an unwiped prefix behind (K8).
pub fn form_encode(pairs: &[(&str, &str)]) -> String {
    fn encoded_len(s: &str) -> usize {
        s.bytes()
            .map(|b| match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => 1,
                _ => 3,
            })
            .sum()
    }

    fn push_encoded(out: &mut String, s: &str) {
        for &b in s.as_bytes() {
            match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                    out.push(b as char);
                }
                _ => {
                    let high = char::from_digit((b >> 4) as u32, 16).unwrap();
                    let low = char::from_digit((b & 0x0f) as u32, 16).unwrap();
                    out.push('%');
                    out.push(high.to_ascii_uppercase());
                    out.push(low.to_ascii_uppercase());
                }
            }
        }
    }

    let total = pairs
        .iter()
        .map(|(key, value)| encoded_len(key) + 1 + encoded_len(value))
        .sum::<usize>()
        + pairs.len().saturating_sub(1);
    let mut out = String::with_capacity(total);
    for (i, (key, value)) in pairs.iter().enumerate() {
        if i > 0 {
            out.push('&');
        }
        push_encoded(&mut out, key);
        out.push('=');
        push_encoded(&mut out, value);
    }
    debug_assert_eq!(out.len(), total);
    out
}

/// Revoke `refresh_token` at the service, best effort (K20): the caller signs out whether or not
/// this succeeds. Nextcloud keeps an app password and has no revocation endpoint, so it is
/// `Error::Usage`. Google takes the token as a form; `400` with `invalid_token` means it was
/// already revoked. Dropbox takes the token as a bearer; `401` means it was already invalid.
/// Every buffer that held the token is wiped once the call returns (K8).
pub fn revoke(service: Service, refresh_token: &Secret, transport: &dyn Transport) -> Result<()> {
    let provider = provider(service).ok_or_else(|| {
        Error::Usage("Nextcloud uses an app password, not a token to revoke".into())
    })?;
    let url = provider.revoke_url.ok_or_else(|| {
        Error::Usage("Nextcloud uses an app password, not a token to revoke".into())
    })?;

    /// Wipes the request body, which carries the refresh token; `Request::drop` wipes the headers.
    struct WipeRequest(Request);
    impl Drop for WipeRequest {
        fn drop(&mut self) {
            self.0.body.zeroize();
        }
    }

    let mut form: Option<Zeroizing<String>> = None;
    let request = match service {
        Service::Gdrive => {
            let encoded = Zeroizing::new(form_encode(&[("token", refresh_token.expose())]));
            let request = Request::new("POST", url)
                .header("Content-Type", "application/x-www-form-urlencoded")
                .body(encoded.as_bytes().to_vec());
            form = Some(encoded);
            WipeRequest(request)
        }
        Service::Dropbox => WipeRequest(Request::new("POST", url).bearer(refresh_token.expose())),
        Service::Nextcloud => unreachable!("Nextcloud has no revocation endpoint"),
    };

    let mut response = transport.send(&request.0)?;
    drop(request);
    drop(form);
    let status = response.status;
    let already_revoked =
        service == Service::Gdrive && status == 400 && response.text().contains("invalid_token");
    response.body.zeroize();
    match (service, status) {
        (Service::Gdrive, 200) => Ok(()),
        (Service::Gdrive, 400) if already_revoked => Ok(()),
        (Service::Dropbox, 200 | 401) => Ok(()),
        _ => Err(Error::Server(format!("token endpoint: {status}"))),
    }
}

/// The sign-in URL: `<authorize_url>?` + `form_encode` of, in this order, `client_id`,
/// `redirect_uri` (left out when `redirect_uri` is empty: Dropbox's code flow),
/// `response_type=code`, `scope`, `code_challenge`, `code_challenge_method=S256`, `state`,
/// then `provider.extra`.
pub fn authorize_url(
    provider: &Provider,
    client_id: &str,
    redirect_uri: &str,
    challenge: &str,
    state: &str,
) -> String {
    let mut pairs: Vec<(&str, &str)> = Vec::new();
    pairs.push(("client_id", client_id));
    if !redirect_uri.is_empty() {
        pairs.push(("redirect_uri", redirect_uri));
    }
    pairs.push(("response_type", "code"));
    pairs.push(("scope", provider.scope));
    pairs.push(("code_challenge", challenge));
    pairs.push(("code_challenge_method", "S256"));
    pairs.push(("state", state));
    pairs.extend(provider.extra.iter().copied());
    format!("{}?{}", provider.authorize_url, form_encode(&pairs))
}

/// The code from the loopback redirect's request target (`"/?code=..&state=..&scope=.."`;
/// query values percent-decoded, `+` read as a space). `state` must equal `want_state`, else
/// `Error::SignInFailed("the answer did not match this sign-in")`. An `error` pair (the person
/// refused: `error=access_denied`) is `Error::SignInFailed("<error value>")`, checked before
/// the state. No `code` is `Error::SignInFailed("no code in the answer")`.
pub fn parse_redirect(target: &str, want_state: &str) -> Result<String> {
    parse_redirect_secret(target, want_state).map(|mut code| std::mem::take(&mut *code))
}

fn parse_redirect_secret(target: &str, want_state: &str) -> Result<Zeroizing<String>> {
    let (code, state, error) = redirect_parameters(target);
    if let Some(error) = error {
        return Err(crate::error::Error::SignInFailed(error));
    }
    match state {
        Some(state) if state == want_state => {}
        _ => {
            return Err(crate::error::Error::SignInFailed(
                "the answer did not match this sign-in".into(),
            ));
        }
    }
    code.ok_or_else(|| crate::error::Error::SignInFailed("no code in the answer".into()))
}

fn redirect_parameters(
    target: &str,
) -> (Option<Zeroizing<String>>, Option<String>, Option<String>) {
    fn hex(b: u8) -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    }

    fn decode(s: &str) -> Zeroizing<String> {
        let bytes = s.as_bytes();
        // Upper bound: percent-decoding never expands past the input byte length.
        let mut out = Zeroizing::new(Vec::with_capacity(bytes.len()));
        let mut i = 0;
        while i < bytes.len() {
            match bytes[i] {
                b'+' => {
                    out.push(b' ');
                    i += 1;
                }
                b'%' if i + 2 < bytes.len() => match (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                    (Some(high), Some(low)) => {
                        out.push(high * 16 + low);
                        i += 3;
                    }
                    _ => {
                        out.push(b'%');
                        i += 1;
                    }
                },
                b => {
                    out.push(b);
                    i += 1;
                }
            }
        }
        // Not `from_utf8_lossy`: its copy of a code with a stray byte grows unwiped (K8).
        crate::creds::lossy_text(&out)
    }

    let query = target.split_once('?').map(|(_, q)| q).unwrap_or("");
    let mut code: Option<Zeroizing<String>> = None;
    let mut state: Option<String> = None;
    let mut error: Option<String> = None;
    for pair in query.split('&').filter(|p| !p.is_empty()) {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        let key = decode(key);
        let mut value = decode(value);
        match key.as_str() {
            "code" => code = Some(value),
            "state" => state = Some(std::mem::take(&mut *value)),
            "error" => error = Some(std::mem::take(&mut *value)),
            _ => {}
        }
    }

    (code, state, error)
}

/// Tokens from a token endpoint. `Debug` shows `***` for both secrets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tokens {
    pub access: Secret,
    /// Unix seconds: `now + expires_in` (`expires_in` 3600 when the answer leaves it out).
    pub expires_at: u64,
    /// Present on a sign-in; on a refresh only when the service rotated it.
    pub refresh: Option<Secret>,
}

/// POST `pairs` as a form to a token endpoint. The form (it carries a refresh token, a code, a
/// PKCE verifier or a client secret) and the raw answer (it carries the tokens) are wiped once
/// sent and read (K8); the answer comes back as text that wipes itself when dropped. A transport
/// failure is returned as it is.
fn post_token_form(
    transport: &dyn Transport,
    url: &str,
    pairs: &[(&str, &str)],
) -> Result<(u16, Zeroizing<String>)> {
    struct WipeRequest(Request);
    impl Drop for WipeRequest {
        fn drop(&mut self) {
            self.0.body.zeroize();
        }
    }
    let request = WipeRequest(
        Request::new("POST", url)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body(form_encode(pairs).into_bytes()),
    );
    let mut response = transport.send(&request.0)?;
    drop(request);
    // Not `Response::text`: its lossy copy grows unwiped when a byte is not UTF-8.
    let text = crate::creds::lossy_text(&response.body);
    response.body.zeroize();
    Ok((response.status, text))
}

/// Read a token endpoint's answer (a code exchange or a refresh), checked in this order:
///
/// 1. status 500-599, or a body that is not JSON: `Error::Server("token endpoint: <status>")`;
/// 2. `"error": "invalid_grant"` (any status: the refresh token expired or was withdrawn):
///    `Error::ReauthNeeded(<service label>)`;
/// 3. any other `error`: `Error::SignInFailed("<error>: <error_description>")`, or just
///    `"<error>"` with no description;
/// 4. status 200 with a string `access_token`: `Tokens` (`expires_in` a JSON number, 3600
///    when left out; `refresh_token` when present);
/// 5. anything else: `Error::Server("token endpoint: <status>")`.
pub fn parse_token_response(service: Service, status: u16, body: &str, now: u64) -> Result<Tokens> {
    let server_error = || crate::Error::Server(format!("token endpoint: {status}"));
    if (500..=599).contains(&status) {
        return Err(server_error());
    }
    // Each value as its raw JSON, borrowed from `body`: the tokens are unescaped from there
    // straight into `Secret`s, so no copy of one is left in serde_json's buffers (K8).
    let answer = json_fields(body).ok_or_else(server_error)?;
    match field_text(&answer, "error").as_deref() {
        Some("invalid_grant") => {
            return Err(crate::Error::ReauthNeeded(service_label(service).into()));
        }
        Some(error) => {
            let message = match field_text(&answer, "error_description") {
                Some(description) => format!("{error}: {description}"),
                None => error.to_string(),
            };
            return Err(crate::Error::SignInFailed(message));
        }
        None => {}
    }
    if status == 200 {
        if let Some(access) = answer.get("access_token").and_then(|raw| json_secret(raw)) {
            let expires_in = field_u64(&answer, "expires_in").unwrap_or(3600);
            let refresh = answer.get("refresh_token").and_then(|raw| json_secret(raw));
            return Ok(Tokens {
                access,
                expires_at: now.saturating_add(expires_in),
                refresh,
            });
        }
    }
    Err(server_error())
}

/// A JSON object's members as raw JSON borrowed from `text` (nothing copied); `None` when
/// `text` is not a JSON object.
fn json_fields(text: &str) -> Option<BTreeMap<String, &RawValue>> {
    serde_json::from_str(text).ok()
}

/// A member that is a JSON string, as text: for the non-secret members (`error`, `user_code`).
fn field_text(fields: &BTreeMap<String, &RawValue>, name: &str) -> Option<String> {
    fields
        .get(name)
        .and_then(|raw| serde_json::from_str(raw.get()).ok())
}

/// A member that is a JSON number that fits a `u64`.
fn field_u64(fields: &BTreeMap<String, &RawValue>, name: &str) -> Option<u64> {
    fields
        .get(name)
        .and_then(|raw| serde_json::from_str(raw.get()).ok())
}

/// The name a service is shown by, for a message about its sign-in.
fn service_label(service: Service) -> &'static str {
    match service {
        Service::Gdrive => "Google Drive",
        Service::Dropbox => "Dropbox",
        Service::Nextcloud => "Nextcloud",
    }
}

/// True when an access token expiring at `expires_at` should be refreshed at `now`:
/// `now + REFRESH_MARGIN >= expires_at`.
pub fn needs_refresh(expires_at: u64, now: u64) -> bool {
    now.saturating_add(REFRESH_MARGIN) >= expires_at
}

/// Access tokens for one service, refreshed from the stored refresh token as needed.
/// Interior mutability (a `Mutex`), used through `&self` by a backend. A clone shares the state
/// (the cached access token and any rotated refresh token), so a command can keep one clone to
/// read `rotated()` after a backend took the other.
///
/// A service may answer a refresh with a new refresh token (rotation; Google and Dropbox both
/// can), after which the old one may stop working. Inside `storing_rotation_in` the new one is
/// written to the credential store before `bearer` hands out the access token that came with
/// it; when the store refuses, `bearer` fails with `Error::TokenNotStored` (and keeps failing,
/// trying the store again first, until it takes the token), so a command never carries on with a
/// token that would be lost. Outside such a scope a rotated token waits in `rotated()`.
///
/// Not `Send`: the scope's store is borrowed, and only the thread that opened the scope may
/// reach it.
#[derive(Clone)]
pub struct TokenSource {
    provider: &'static Provider,
    client: Client,
    transport: Arc<dyn Transport>,
    clock: Clock,
    state: Arc<Mutex<State>>,
}

struct State {
    cached: Option<Tokens>,
    refresh: Secret,
    /// Issued by the service and not yet stored (with a store) or taken by `rotated()`.
    rotated: Option<Secret>,
    /// Where a rotated token goes, while a `storing_rotation_in` scope runs.
    store: Option<RotationStore>,
}

/// The credential store and account of a `storing_rotation_in` scope.
///
/// `store` is a borrowed `&dyn CredentialStore` with its lifetime erased. It is set only by
/// `storing_rotation_in`, which puts the previous value back before it returns or unwinds, so it
/// is never read after the borrow ends. The raw pointer also makes `State`, and so
/// `TokenSource`, neither `Send` nor `Sync`: no other thread can reach it while it is set.
#[derive(Clone)]
struct RotationStore {
    store: *const (dyn CredentialStore + 'static),
    account: String,
}

impl RotationStore {
    /// Write `secret` to the scope's store; a refusal is `Error::TokenNotStored`.
    fn keep(&self, secret: &Secret) -> Result<()> {
        // SAFETY: see `RotationStore`: the borrow this pointer came from outlives the scope that
        // set it, and only that scope's thread reads it.
        let store = unsafe { &*self.store };
        store.set(&self.account, secret).map_err(|error| {
            Error::TokenNotStored(match error {
                Error::Credentials(why) => why,
                other => other.code().to_string(),
            })
        })
    }
}

impl fmt::Debug for TokenSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TokenSource")
            .field("service", &self.provider.service)
            .finish()
    }
}

impl TokenSource {
    /// `client` from `clients`; `refresh` from the credential store.
    pub fn new(
        provider: &'static Provider,
        client: Client,
        refresh: Secret,
        transport: Arc<dyn Transport>,
        clock: Clock,
    ) -> TokenSource {
        // The state is shared by clones on one thread only (`Transport` is not `Send` either);
        // the scope's store pointer makes it neither `Send` nor `Sync` on purpose.
        #[allow(clippy::arc_with_non_send_sync)]
        TokenSource {
            provider,
            client,
            transport,
            clock,
            state: Arc::new(Mutex::new(State {
                cached: None,
                refresh,
                rotated: None,
                store: None,
            })),
        }
    }

    /// Store any pending rotated refresh token in the active scope's store without holding
    /// `self.state`'s lock, so a re-entrant store callback cannot deadlock and a panic in the
    /// store cannot poison `TokenSource`.
    fn flush_rotated(&self) -> Result<()> {
        loop {
            let pending = {
                let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                match (&state.store, &state.rotated) {
                    (Some(store), Some(rotated)) => Some((store.clone(), rotated.clone())),
                    _ => None,
                }
            };
            let Some((store, rotated)) = pending else {
                return Ok(());
            };
            store.keep(&rotated)?;
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.rotated.as_ref() == Some(&rotated) {
                state.rotated = None;
            }
        }
    }

    /// A valid access token: the cached one, or a new one from the token endpoint when none is
    /// cached or `needs_refresh`. `invalid_grant` is `Error::ReauthNeeded`. Inside
    /// `storing_rotation_in`, a rotated refresh token is stored first; a store that refuses it is
    /// `Error::TokenNotStored`, now and on every later call until the store takes it.
    ///
    /// Calling `bearer` from inside a `CredentialStore::set` or `Transport::send` callback is
    /// unsupported (it may re-enter rotation storage or issue a duplicate refresh).
    pub fn bearer(&self) -> Result<Secret> {
        // A rotation an earlier call could not store is stored before anything uses its tokens.
        self.flush_rotated()?;

        let now = (self.clock)();
        let refresh = {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ref tokens) = state.cached {
                if !needs_refresh(tokens.expires_at, now) {
                    return Ok(tokens.access.clone());
                }
            }
            state.refresh.clone()
        };

        let mut pairs: Vec<(&str, &str)> = Vec::new();
        pairs.push(("client_id", self.client.id));
        if self.provider.service == Service::Gdrive {
            pairs.push(("client_secret", self.client.secret.unwrap_or("")));
        }
        pairs.push(("refresh_token", refresh.expose()));
        pairs.push(("grant_type", "refresh_token"));

        let (status, text) = post_token_form(&*self.transport, self.provider.token_url, &pairs)?;
        let tokens = parse_token_response(self.provider.service, status, &text, now)?;

        let access = tokens.access.clone();
        let issued = tokens.refresh.clone();
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.cached = Some(tokens);
            if let Some(new_refresh) = issued {
                state.refresh = new_refresh.clone();
                state.rotated = Some(new_refresh);
            }
        }
        self.flush_rotated()?;
        Ok(access)
    }

    /// Forget the cached access token (a backend calls this after a 401, then retries once).
    pub fn invalidate(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.cached = None;
    }

    /// A new refresh token the service sent on a refresh and that is not stored yet, which the
    /// caller must store in place of the old one; `None` when it did not rotate, or when
    /// `storing_rotation_in` already stored it. Taken once.
    pub fn rotated(&self) -> Option<Secret> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.rotated.take()
    }

    /// Run `work` with every refresh token the service rotates written to `store` under `account`
    /// the moment it is issued, before the access token that came with it is handed out (K8).
    /// A store that refuses makes `bearer` fail with `Error::TokenNotStored`; the token then
    /// stays in `rotated()` for the caller to try once more. Outside `work`, nothing is stored.
    /// Scopes nest; the outer one is back in force when the inner one returns.
    pub fn storing_rotation_in<R>(
        &self,
        store: &dyn CredentialStore,
        account: &str,
        work: impl FnOnce() -> R,
    ) -> R {
        /// Puts the previous scope back when `work` returns or unwinds.
        struct Restore<'a> {
            state: &'a Mutex<State>,
            previous: Option<RotationStore>,
        }
        impl Drop for Restore<'_> {
            fn drop(&mut self) {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                state.store = self.previous.take();
            }
        }

        let account = account.to_string();
        let borrowed: *const (dyn CredentialStore + '_) = store;
        // SAFETY: only the lifetime is erased. `Restore` takes the pointer out of the state
        // before this function returns or unwinds, while `store` is still borrowed, and the
        // state cannot leave this thread (`RotationStore` is neither `Send` nor `Sync`).
        let erased: *const (dyn CredentialStore + 'static) =
            unsafe { std::mem::transmute(borrowed) };
        let previous = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.store.replace(RotationStore {
                store: erased,
                account,
            })
        };
        let _restore = Restore {
            state: &self.state,
            previous,
        };
        work()
    }
}

/// A sign-in waiting for its `setup --finish`: kept in the credential store (as JSON in a
/// `Secret`, account `"pending:<service key>"`) between the two commands, never in a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pending {
    pub service: Service,
    /// The page the person opens (Dropbox: the sign-in URL; Google: the device page).
    pub url: String,
    /// The code the person types on that page (Google); `None` for Dropbox.
    pub user_code: Option<String>,
    /// Unix seconds after which the sign-in has to start again.
    pub expires_at: u64,
    /// Seconds between polls (Google); 0 for Dropbox.
    pub interval: u64,
    /// The PKCE verifier (Dropbox) or the device code (Google).
    pub secret: Secret,
}

/// A `Pending` as it is written: borrowed, so the verifier or device code is not copied first.
#[derive(Serialize)]
struct PendingOut<'a> {
    service: Service,
    url: &'a str,
    user_code: Option<&'a str>,
    expires_at: u64,
    interval: u64,
    secret: &'a str,
}

/// A `Pending` as it is read: the secret stays raw JSON in the stored `Secret` until it is
/// unescaped into its own (`json_secret`), never through serde_json's scratch buffer.
#[derive(Deserialize)]
struct PendingIn<'a> {
    service: Service,
    url: String,
    user_code: Option<String>,
    expires_at: u64,
    interval: u64,
    #[serde(borrow)]
    secret: &'a RawValue,
}

impl Pending {
    /// The sign-in as JSON in a `Secret`. Written once into a buffer of its exact length, which
    /// becomes the `Secret` itself, so no smaller copy of the verifier or device code is left
    /// behind by a growing buffer (K8).
    pub fn to_secret(&self) -> Secret {
        let record = PendingOut {
            service: self.service,
            url: &self.url,
            user_code: self.user_code.as_deref(),
            expires_at: self.expires_at,
            interval: self.interval,
            secret: self.secret.expose(),
        };
        crate::creds::to_json(&record)
            .ok()
            .and_then(crate::creds::secret_from_json_bytes)
            .expect("pending sign-in serializes to JSON")
    }

    /// The error never repeats serde_json's message, which can quote a value.
    pub fn from_secret(secret: &Secret) -> Result<Pending> {
        let invalid = || crate::error::Error::Credentials("invalid pending secret".into());
        let record: PendingIn = serde_json::from_str(secret.expose()).map_err(|_| invalid())?;
        Ok(Pending {
            service: record.service,
            url: record.url,
            user_code: record.user_code,
            expires_at: record.expires_at,
            interval: record.interval,
            secret: json_secret(record.secret).ok_or_else(invalid)?,
        })
    }
}

/// The Dropbox desktop browser sign-in's loopback redirect URIs, in the order tried: the
/// registered `53710` first, then the fixed backup `28710` when it is busy (#489).
const DROPBOX_REDIRECTS: [(&str, u16); 2] = [
    (crate::clients::DROPBOX_REDIRECT, 53710),
    (crate::clients::DROPBOX_BACKUP_REDIRECT, 28710),
];

/// Bind Dropbox's loopback listener on `127.0.0.1`: `53710` first, then the fixed backup
/// `28710`. Any bind failure counts as busy (Windows answers a port held exclusively by another
/// program with "access denied", not "in use"). When both are busy, the error names both and
/// keeps save-relay's `--no-browser` hint.
// The fallback below is ported from iannitram/ACNH-Universal (MIT)
// `crates/core/src/relay/loopback.rs` (`PORT`, `BACKUP_PORT`, `PORTS`, `Loopback::bind`,
// `bind_first`, `bind_port`), commit d088071a0c69674ad3d38ca55c1cb2a9a44c6b2e, landed in ACNH commit 599b1dd0 (#818).
fn bind_dropbox_loopback() -> Result<(TcpListener, &'static str)> {
    for &(redirect, port) in &DROPBOX_REDIRECTS {
        if let Ok(listener) = TcpListener::bind(("127.0.0.1", port)) {
            return Ok((listener, redirect));
        }
    }
    Err(crate::error::Error::SignInFailed(format!(
        "ports {} and {} are in use: close what holds them or use --no-browser",
        DROPBOX_REDIRECTS[0].1, DROPBOX_REDIRECTS[1].1
    )))
}

/// The browser sign-in: a PKCE verifier and a random `state`, a loopback listener
/// (`127.0.0.1`, any free port for Google, `53710` or its fixed backup `28710` for Dropbox),
/// `open(url)`, one redirect answered with a short "signed in, you can close this tab" page,
/// then the code exchange. No redirect within `SIGN_IN_TIMEOUT` is `Error::SignInFailed`.
pub fn sign_in_browser(
    provider: &'static Provider,
    client: Client,
    transport: &dyn Transport,
    open: &dyn Fn(&str) -> Result<()>,
    now: Clock,
) -> Result<Tokens> {
    sign_in_browser_timeout(
        provider,
        client,
        transport,
        open,
        now,
        Duration::from_secs(SIGN_IN_TIMEOUT),
    )
}

/// A version of `sign_in_browser` taking an explicit redirect timeout (for tests).
pub fn sign_in_browser_timeout(
    provider: &'static Provider,
    client: Client,
    transport: &dyn Transport,
    open: &dyn Fn(&str) -> Result<()>,
    now: Clock,
    timeout: Duration,
) -> Result<Tokens> {
    let (listener, redirect_uri) = match provider.service {
        Service::Gdrive => {
            let listener = TcpListener::bind("127.0.0.1:0").map_err(|e| {
                crate::error::Error::SignInFailed(format!("could not bind loopback socket: {e}"))
            })?;
            let port = listener
                .local_addr()
                .map_err(|e| {
                    crate::error::Error::SignInFailed(format!("could not get local address: {e}"))
                })?
                .port();
            (listener, format!("http://127.0.0.1:{port}/"))
        }
        Service::Dropbox => {
            let (listener, redirect_uri) = bind_dropbox_loopback()?;
            (listener, redirect_uri.to_string())
        }
        Service::Nextcloud => {
            return Err(crate::error::Error::Usage(
                "Nextcloud does not use OAuth".into(),
            ));
        }
    };

    listener.set_nonblocking(true).map_err(|e| {
        crate::error::Error::SignInFailed(format!("could not set nonblocking socket: {e}"))
    })?;

    let mut rand = random_bytes()?;
    let verifier = Secret::new(verifier_from_bytes(&rand));
    rand.zeroize();
    let state_bytes = random_bytes()?;
    let state = base64url(&state_bytes);
    let ch = challenge(verifier.expose());
    let auth_url = authorize_url(provider, client.id, &redirect_uri, &ch, &state);

    open(&auth_url)?;

    let start = std::time::Instant::now();
    let code = loop {
        let (mut stream, _) = loop {
            match listener.accept() {
                Ok(pair) => break pair,
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    if start.elapsed() >= timeout {
                        if redirect_uri.as_str() == crate::clients::DROPBOX_BACKUP_REDIRECT {
                            return Err(crate::error::Error::SignInFailed(
                                "timed out waiting for sign-in in browser on port 28710: Dropbox accepts it only after http://127.0.0.1:28710/ is a Redirect URI of the save-relay app (owed from ACNH #348/#818); use --no-browser".into(),
                            ));
                        }
                        return Err(crate::error::Error::SignInFailed(
                            "timed out waiting for sign-in in browser".into(),
                        ));
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => {
                    return Err(crate::error::Error::SignInFailed(format!(
                        "listener accept failed: {e}"
                    )));
                }
            }
        };

        // Some platforms (BSD, macOS) hand out accepted sockets in the listener's non-blocking
        // mode, which would make the request read below fail before the browser has sent it.
        let _ = stream.set_nonblocking(false);
        let request_line = match read_request_head(&mut stream) {
            RequestHead::Line(line) => line,
            RequestHead::TooLarge => {
                reject_oversized_head(&mut stream);
                continue;
            }
            RequestHead::Incomplete => continue,
        };

        let parts: Vec<&str> = request_line.split_whitespace().collect();
        if parts.len() < 2 {
            continue;
        }
        let target = parts[1];
        if target.starts_with("/favicon.ico") {
            let resp = b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            let _ = stream.write_all(resp);
            let _ = stream.flush();
            continue;
        }

        // Both providers redirect to the listener root. A stray request on another path is
        // unrelated, even if it happens to include OAuth-looking query parameters.
        if target.split(['?', '#']).next() != Some("/") {
            let resp = b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            let _ = stream.write_all(resp);
            let _ = stream.flush();
            continue;
        }

        // Only the state from this sign-in identifies the provider's answer. Stray
        // requests, including errors for a different sign-in, must not end the wait.
        let (_, received_state, _) = redirect_parameters(target);
        if received_state.as_deref() != Some(state.as_str()) {
            let resp = b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            let _ = stream.write_all(resp);
            let _ = stream.flush();
            continue;
        }

        // Check the redirect before answering, so the page never claims a sign-in that failed.
        let code = match parse_redirect_secret(target, &state) {
            Ok(code) => code,
            Err(e) => {
                let html = "<!DOCTYPE html><html><body><p>The sign-in did not complete. Run setup again.</p></body></html>";
                let resp = format!(
                    "HTTP/1.1 400 Bad Request\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    html.len(),
                    html
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
                return Err(e);
            }
        };
        let html = "<!DOCTYPE html><html><body><p>Signed in to save-relay. You can close this tab.</p></body></html>";
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            html.len(),
            html
        );
        let _ = stream.write_all(resp.as_bytes());
        let _ = stream.flush();
        break code;
    };

    exchange_code(
        provider,
        client,
        &code,
        &redirect_uri,
        verifier.expose(),
        transport,
        now,
    )
}

// The request-head read below is adapted from iannitram/ACNH-Universal (MIT)
// `crates/core/src/relay/loopback.rs` (`read_request_head`, `classify_head`, `head_end`,
// `reject_oversized_head`), commit 5b6448d4286ae60746b1a179c95ac2026c119566.

/// The most of a request head the loopback listener reads (a browser's is well under this).
const MAX_REQUEST_HEAD: usize = 8192;
/// How long one connection may take to send its whole head, in all.
const HEAD_READ_TIMEOUT: Duration = Duration::from_secs(5);

/// What one read of a client's request head found.
enum RequestHead {
    /// A complete head arrived within the cap; here is its request line, wiped on drop (K8).
    Line(Zeroizing<String>),
    /// The head filled [`MAX_REQUEST_HEAD`] before its end arrived.
    TooLarge,
    /// The client closed or timed out before a complete head arrived.
    Incomplete,
}

/// Read the request head up to its blank line under one [`HEAD_READ_TIMEOUT`] in all, so a
/// client that sends nothing or trickles bytes cannot hold the listener. The headers are read,
/// not only the request line: on Windows, closing a connection with request bytes still unread
/// resets it, and the browser shows "connection reset" instead of the page.
///
/// Both the read chunk and the accumulated head buffer are wrapped in `Zeroizing` and pre-sized
/// past the loop's upper bound so the auth code in the request line never reallocates into an
/// unwiped buffer and is wiped on every return path (K8).
fn read_request_head(stream: &mut TcpStream) -> RequestHead {
    let deadline = Instant::now() + HEAD_READ_TIMEOUT;
    let mut chunk = Zeroizing::new([0_u8; 1024]);
    let mut data = Zeroizing::new(Vec::with_capacity(MAX_REQUEST_HEAD + chunk.len()));
    while data.len() < MAX_REQUEST_HEAD && head_end(&data).is_none() {
        let Some(left) = deadline.checked_duration_since(Instant::now()) else {
            break;
        };
        if stream
            .set_read_timeout(Some(left.max(Duration::from_millis(1))))
            .is_err()
        {
            break;
        }
        match stream.read(&mut chunk[..]) {
            Ok(0) | Err(_) => break,
            Ok(n) => data.extend_from_slice(&chunk[..n]),
        }
    }
    classify_head(&data)
}

/// Judge what was read by where the head ends: a complete head within the cap is a `Line`; a
/// complete head past the cap, or no end once the cap is full, is `TooLarge`; anything else
/// (including a head with no line end at all) is `Incomplete`.
fn classify_head(data: &[u8]) -> RequestHead {
    match head_end(data) {
        Some(end) if end <= MAX_REQUEST_HEAD => {
            let Some(line_end) = data.iter().position(|&b| b == b'\n') else {
                return RequestHead::Incomplete;
            };
            // Lossy: a redirect's target is ASCII, so a stray byte cannot make a wrong request
            // look like one.
            RequestHead::Line(crate::creds::lossy_text(&data[..line_end]))
        }
        Some(_) => RequestHead::TooLarge,
        None if data.len() >= MAX_REQUEST_HEAD => RequestHead::TooLarge,
        None => RequestHead::Incomplete,
    }
}

/// The offset just past the head's first blank line (`\r\n\r\n` or `\n\n`), if it has arrived.
fn head_end(data: &[u8]) -> Option<usize> {
    let crlf = data
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|i| i + 4);
    let lf = data.windows(2).position(|w| w == b"\n\n").map(|i| i + 2);
    match (crlf, lf) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

/// Answer an over-cap head with `431`, then close so the client sees a clean end rather than a
/// reset: shut the write side and read (and drop) what the client still sends, for at most one
/// [`HEAD_READ_TIMEOUT`].
fn reject_oversized_head(stream: &mut TcpStream) {
    let response = b"HTTP/1.1 431 Request Header Fields Too Large\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
    let _ = stream.write_all(response);
    let _ = stream.flush();
    let _ = stream.shutdown(Shutdown::Write);
    let deadline = Instant::now() + HEAD_READ_TIMEOUT;
    let mut chunk = Zeroizing::new([0_u8; 1024]);
    while let Some(left) = deadline.checked_duration_since(Instant::now()) {
        if stream
            .set_read_timeout(Some(left.max(Duration::from_millis(1))))
            .is_err()
        {
            break;
        }
        match stream.read(&mut chunk[..]) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
    }
}

/// Exchange an authorization code for tokens: the same request for the loopback and the
/// platform browser sessions. Google sends its client secret only when one is registered
/// (never `client_secret=`).
fn exchange_code(
    provider: &'static Provider,
    client: Client,
    code: &str,
    redirect_uri: &str,
    verifier: &str,
    transport: &dyn Transport,
    now: Clock,
) -> Result<Tokens> {
    let mut pairs = vec![
        ("grant_type", "authorization_code"),
        ("code", code),
        ("redirect_uri", redirect_uri),
        ("code_verifier", verifier),
        ("client_id", client.id),
    ];
    if provider.service == Service::Gdrive {
        // Like the device flow, send the secret only when one is registered (never `client_secret=`).
        if let Some(secret) = client.secret.filter(|s| !s.is_empty()) {
            pairs.push(("client_secret", secret));
        }
    }

    let (status, text) = post_token_form(transport, provider.token_url, &pairs)?;
    parse_token_response(provider.service, status, &text, (now)())
}

/// A sign-in the app's own browser session completes (Android Custom Tabs, iOS
/// `ASWebAuthenticationSession`): the app opens `url` and receives the redirect at its own URI,
/// then hands the redirect back to `finish_platform_sign_in`. The same PKCE parts as the desktop
/// browser sign-in (`sign_in_browser`), with no loopback listener (#254).
#[derive(Debug, Clone)]
pub struct PlatformSignIn {
    pub service: Service,
    /// The page the app opens in its browser session.
    pub url: String,
    /// The app's redirect URI, sent in the sign-in request and in the code exchange.
    pub redirect_uri: String,
    /// The random `state` the redirect must repeat.
    pub state: String,
    verifier: Secret,
    /// Unix seconds after which the sign-in has to start again.
    pub expires_at: u64,
}

/// Start a platform browser sign-in: a PKCE verifier and a random `state`, the sign-in URL for
/// the app's browser session to open, and the redirect URI it comes back to. Nothing is stored.
pub fn start_platform_sign_in(
    provider: &'static Provider,
    client: Client,
    redirect_uri: &str,
    now: u64,
) -> Result<PlatformSignIn> {
    if redirect_uri.trim().is_empty() {
        return Err(crate::error::Error::Usage(
            "the app's sign-in redirect URI is empty".into(),
        ));
    }
    let mut rand = random_bytes()?;
    let verifier = Secret::new(verifier_from_bytes(&rand));
    rand.zeroize();
    let state = base64url(&random_bytes()?);
    let url = authorize_url(
        provider,
        client.id,
        redirect_uri,
        &challenge(verifier.expose()),
        &state,
    );
    Ok(PlatformSignIn {
        service: provider.service,
        url,
        redirect_uri: redirect_uri.to_string(),
        state,
        verifier,
        expires_at: now.saturating_add(SIGN_IN_TIMEOUT),
    })
}

/// Finish a platform browser sign-in: check `redirect` against this sign-in's `state` (the same
/// checks as the loopback redirect), then exchange its code with the PKCE verifier. A different
/// service, an expired sign-in, a redirect that does not match, or a refused sign-in is
/// `Error::SignInFailed`; the refresh token goes back to the caller and nowhere else.
pub fn finish_platform_sign_in(
    provider: &'static Provider,
    client: Client,
    sign_in: &PlatformSignIn,
    redirect: &str,
    transport: &dyn Transport,
    now: Clock,
) -> Result<Tokens> {
    if provider.service != sign_in.service {
        return Err(crate::error::Error::SignInFailed(
            "the waiting sign-in is for another service: start it again".into(),
        ));
    }
    if (now)() >= sign_in.expires_at {
        return Err(crate::error::Error::SignInFailed(
            "the sign-in expired: start it again".into(),
        ));
    }
    let code = parse_redirect_secret(redirect, &sign_in.state)?;
    exchange_code(
        provider,
        client,
        &code,
        &sign_in.redirect_uri,
        sign_in.verifier.expose(),
        transport,
        now,
    )
}

/// Start a sign-in with no browser on this machine: Dropbox's code flow (the URL with no
/// `redirect_uri`) or Google's device flow (`device_url`). The caller shows `url` and
/// `user_code` and stores the `Pending`.
pub fn start_code(
    provider: &'static Provider,
    client: Client,
    transport: &dyn Transport,
    now: u64,
) -> Result<Pending> {
    match provider.service {
        Service::Dropbox => {
            let mut rand = random_bytes()?;
            let verifier = Secret::new(verifier_from_bytes(&rand));
            rand.zeroize();
            let state_bytes = random_bytes()?;
            let state = base64url(&state_bytes);
            let ch = challenge(verifier.expose());
            let url = authorize_url(provider, client.id, "", &ch, &state);
            Ok(Pending {
                service: Service::Dropbox,
                url,
                user_code: None,
                expires_at: now.saturating_add(SIGN_IN_TIMEOUT),
                interval: 0,
                secret: verifier,
            })
        }
        Service::Gdrive => {
            let device_url = provider.device_url.ok_or_else(|| {
                crate::error::Error::Usage("Google provider missing device_url".into())
            })?;
            let (status, text) = post_token_form(
                transport,
                device_url,
                &[("client_id", client.id), ("scope", provider.scope)],
            )?;
            if (500..=599).contains(&status) {
                return Err(crate::error::Error::Server(format!(
                    "device endpoint: {status}"
                )));
            }
            let server = || crate::error::Error::Server(format!("device endpoint: {status}"));
            // Raw members borrowed from the answer: the device code goes from there straight
            // into a `Secret`, no copy left in serde_json's buffers (K8).
            let answer = json_fields(&text).ok_or_else(server)?;
            if status != 200 {
                let err = field_text(&answer, "error").unwrap_or_else(|| "unknown error".into());
                let msg = match field_text(&answer, "error_description") {
                    Some(desc) => format!("{err}: {desc}"),
                    None => err,
                };
                return Err(crate::error::Error::SignInFailed(msg));
            }
            let device_code = answer
                .get("device_code")
                .and_then(|raw| json_secret(raw))
                .ok_or_else(|| {
                    crate::error::Error::Server("device endpoint: missing device_code".into())
                })?;
            let user_code = field_text(&answer, "user_code").ok_or_else(|| {
                crate::error::Error::Server("device endpoint: missing user_code".into())
            })?;
            let url = field_text(&answer, "verification_url")
                .or_else(|| field_text(&answer, "verification_uri"))
                .ok_or_else(|| {
                    crate::error::Error::Server("device endpoint: missing verification_url".into())
                })?;
            let expires_in = field_u64(&answer, "expires_in").unwrap_or(1800);
            let interval = field_u64(&answer, "interval").unwrap_or(5);
            Ok(Pending {
                service: Service::Gdrive,
                url,
                user_code: Some(user_code),
                expires_at: now.saturating_add(expires_in),
                interval,
                secret: device_code,
            })
        }
        Service::Nextcloud => Err(crate::error::Error::Usage(
            "Nextcloud does not use OAuth".into(),
        )),
    }
}

/// Finish a `Pending` sign-in: Dropbox exchanges `typed_code` (the first line of standard
/// input); Google polls the token endpoint every `interval` seconds until the person
/// finished, refused (`Error::SignInFailed("access_denied")`) or the code expired
/// (`Error::SignInFailed("the code expired: run setup again")`).
pub fn finish_code(
    provider: &'static Provider,
    client: Client,
    pending: &Pending,
    typed_code: Option<&str>,
    transport: &dyn Transport,
    now: Clock,
) -> Result<Tokens> {
    finish_code_with_sleep(
        provider,
        client,
        pending,
        typed_code,
        transport,
        now,
        &|secs| {
            if secs > 0 {
                std::thread::sleep(Duration::from_secs(secs));
            }
        },
    )
}

/// A version of `finish_code` taking an explicit sleep callback (for tests).
pub fn finish_code_with_sleep(
    provider: &'static Provider,
    client: Client,
    pending: &Pending,
    typed_code: Option<&str>,
    transport: &dyn Transport,
    now: Clock,
    sleep: &dyn Fn(u64),
) -> Result<Tokens> {
    match pending.service {
        Service::Dropbox => {
            let code = typed_code
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| crate::error::Error::SignInFailed("no code provided".into()))?;

            if (now)() >= pending.expires_at {
                return Err(crate::error::Error::SignInFailed(
                    "the code expired: run setup again".into(),
                ));
            }

            let pairs = vec![
                ("grant_type", "authorization_code"),
                ("code", code),
                ("client_id", client.id),
                ("code_verifier", pending.secret.expose()),
            ];

            let (status, text) = post_token_form(transport, provider.token_url, &pairs)?;
            parse_token_response(Service::Dropbox, status, &text, (now)())
        }
        Service::Gdrive => {
            // A server interval of 0 would poll with no pause: floor it at one second.
            let mut interval = pending.interval.max(1);
            loop {
                if (now)() >= pending.expires_at {
                    return Err(crate::error::Error::SignInFailed(
                        "the code expired: run setup again".into(),
                    ));
                }

                let mut pairs = vec![
                    ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                    ("device_code", pending.secret.expose()),
                    ("client_id", client.id),
                ];
                if let Some(secret) = client.secret {
                    if !secret.is_empty() {
                        pairs.push(("client_secret", secret));
                    }
                }

                let (status, text) = post_token_form(transport, provider.token_url, &pairs)?;

                if (500..=599).contains(&status) {
                    return Err(crate::error::Error::Server(format!(
                        "token endpoint: {status}"
                    )));
                }

                if status == 200 {
                    return parse_token_response(Service::Gdrive, status, &text, (now)());
                }

                let answer: serde_json::Value = serde_json::from_str(&text).map_err(|_| {
                    crate::error::Error::Server(format!("token endpoint: {status}"))
                })?;

                match answer.get("error").and_then(serde_json::Value::as_str) {
                    Some("authorization_pending") => {
                        sleep(interval);
                    }
                    Some("slow_down") => {
                        interval = interval.saturating_add(5);
                        sleep(interval);
                    }
                    Some("access_denied") => {
                        return Err(crate::error::Error::SignInFailed("access_denied".into()));
                    }
                    Some("expired_token") => {
                        return Err(crate::error::Error::SignInFailed(
                            "the code expired: run setup again".into(),
                        ));
                    }
                    Some(err) => {
                        let message = match answer
                            .get("error_description")
                            .and_then(serde_json::Value::as_str)
                        {
                            Some(desc) => format!("{err}: {desc}"),
                            None => err.to_string(),
                        };
                        return Err(crate::error::Error::SignInFailed(message));
                    }
                    None => {
                        return Err(crate::error::Error::Server(format!(
                            "token endpoint: {status}"
                        )));
                    }
                }
            }
        }
        Service::Nextcloud => Err(crate::error::Error::Usage(
            "Nextcloud does not use OAuth".into(),
        )),
    }
}

/// True when this looks like Steam's Game Mode on Linux (`XDG_CURRENT_DESKTOP` is
/// `gamescope`, or `SteamGamepadUI` is set), read through `var` like `platform::PathVars`.
/// There a desktop browser may never appear, so setup defaults to the code flows.
pub fn in_game_mode(var: &dyn Fn(&str) -> Option<String>) -> bool {
    if let Some(desktop) = var("XDG_CURRENT_DESKTOP") {
        if desktop == "gamescope" {
            return true;
        }
    }
    if let Some(ui) = var("SteamGamepadUI") {
        if !ui.is_empty() {
            return true;
        }
    }
    false
}

/// Open `url` in the system browser: `xdg-open` on Linux, `rundll32 url.dll,FileProtocolHandler`
/// on Windows (no `cmd` quoting of `&`), `open` on macOS. Failing to start one is
/// `Error::SignInFailed("could not open a browser: use --no-browser")`.
pub fn open_browser(url: &str) -> Result<()> {
    #[cfg(target_os = "windows")]
    let mut cmd = {
        let mut c = std::process::Command::new("rundll32");
        c.args(["url.dll,FileProtocolHandler", url]);
        c
    };
    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut c = std::process::Command::new("open");
        c.arg(url);
        c
    };
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let mut cmd = {
        let mut c = std::process::Command::new("xdg-open");
        c.arg(url);
        c
    };

    cmd.spawn().map(|_| ()).map_err(|_| {
        crate::error::Error::SignInFailed("could not open a browser: use --no-browser".into())
    })
}

#[cfg(test)]
mod wipe_tests {
    use super::*;

    #[test]
    fn form_encode_pre_sizes_to_exact_length_without_reallocation() {
        let long_token = "rt/secret+token=with spaces&symbols!".repeat(16);
        let pairs = [
            ("grant_type", "refresh_token"),
            ("client_id", "save-relay-app"),
            ("refresh_token", long_token.as_str()),
            (
                "code_verifier",
                "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk",
            ),
        ];
        let encoded = form_encode(&pairs);
        assert_eq!(
            encoded.capacity(),
            encoded.len(),
            "form_encode must allocate exact capacity upfront"
        );
        assert!(encoded.contains("refresh_token=rt%2Fsecret%2Btoken%3Dwith%20spaces%26symbols%21"));
        assert_eq!(form_encode(&[]).capacity(), 0);
    }

    #[test]
    fn redirect_head_and_parsed_code_are_zeroizing() {
        fn wipes_on_drop<T: zeroize::ZeroizeOnDrop>() {}

        let head =
            classify_head(b"GET /?code=auth%2Fcode&state=st HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n");
        let RequestHead::Line(line) = head else {
            panic!("expected RequestHead::Line");
        };
        wipes_on_drop::<Zeroizing<String>>();
        let line: Zeroizing<String> = line;
        assert!(line.contains("code=auth%2Fcode"));

        let (code, state, error) = redirect_parameters("/?code=auth%2Fcode&state=st");
        let code: Option<Zeroizing<String>> = code;
        assert_eq!(code.as_deref().map(String::as_str), Some("auth/code"));
        assert_eq!(state.as_deref(), Some("st"));
        assert_eq!(error, None);
    }
}
