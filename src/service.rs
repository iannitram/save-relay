//! Which service holds the saves: chosen once at setup, the same on every machine (SPEC.md M6),
//! recorded in `local::Config`, and named by `status`. Every service is a `Remote`, so the sync
//! engine never knows which one it talks to (M9, docs/adr/0002-storage-backends.md).
//!
//! The config keeps format 1's shape: its `server` field holds the Nextcloud address
//! (`https://...`), or the service key `gdrive` or `dropbox` for those services.

use crate::clients::{Client, ClientSet};
use crate::creds::{self, CredentialStore, Secret};
use crate::dropbox::Dropbox;
use crate::error::{Error, Result};
use crate::gamefiles::mirror::MirrorSources;
use crate::gamefiles::GameSource;
use crate::gdrive::Drive;
use crate::http::Transport;
use crate::local::{Config, MirrorConfig};
use crate::oauth::{self, TokenSource};
use crate::remote::Remote;
use crate::stamp::Clock;
use crate::webdav::{self, WebDav};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Service {
    /// The person's own Nextcloud, over WebDAV, with an app password.
    Nextcloud,
    /// Google Drive, signed in through the browser, `drive.file` access only (M10).
    Gdrive,
    /// Dropbox, signed in through the browser, an App folder only (M10).
    Dropbox,
}

impl Service {
    /// Every service, in the order setup offers them.
    pub const ALL: [Service; 3] = [Service::Nextcloud, Service::Gdrive, Service::Dropbox];

    /// The key used in `--service`, the config and `--json`: "nextcloud", "gdrive", "dropbox".
    pub fn key(self) -> &'static str {
        match self {
            Service::Nextcloud => "nextcloud",
            Service::Gdrive => "gdrive",
            Service::Dropbox => "dropbox",
        }
    }

    /// The name shown to a person: "Nextcloud", "Google Drive", "Dropbox".
    pub fn label(self) -> &'static str {
        match self {
            Service::Nextcloud => "Nextcloud",
            Service::Gdrive => "Google Drive",
            Service::Dropbox => "Dropbox",
        }
    }

    /// The service for a `--service` value: exactly a key above. Anything else is
    /// `Error::Usage("unknown service '<text>': use nextcloud, gdrive or dropbox")`.
    pub fn parse(text: &str) -> Result<Service> {
        match text {
            "nextcloud" => Ok(Service::Nextcloud),
            "gdrive" => Ok(Service::Gdrive),
            "dropbox" => Ok(Service::Dropbox),
            _ => Err(crate::Error::Usage(format!(
                "unknown service '{text}': use nextcloud, gdrive or dropbox"
            ))),
        }
    }

    /// The service a config's `server` field names: `http://` or `https://` at the start is
    /// Nextcloud; exactly `gdrive` or `dropbox` is that service; anything else is
    /// `Error::StateInvalid("config: unknown server '<server>'")`.
    pub fn from_server(server: &str) -> Result<Service> {
        match server {
            s if s.starts_with("http://") || s.starts_with("https://") => Ok(Service::Nextcloud),
            "gdrive" => Ok(Service::Gdrive),
            "dropbox" => Ok(Service::Dropbox),
            _ => Err(crate::Error::StateInvalid(format!(
                "config: unknown server '{server}'"
            ))),
        }
    }

    /// Signs in through the browser (Google Drive, Dropbox) rather than with an app password.
    pub fn uses_oauth(self) -> bool {
        matches!(self, Service::Gdrive | Service::Dropbox)
    }
}

/// The credential-store account a service's refresh token is filed under:
/// `"<key>:<user>"`, e.g. `token_account(Service::Gdrive, "me@example.org")` ->
/// `"gdrive:me@example.org"`. Nextcloud keeps an app password under `creds::account` instead,
/// so `Service::Nextcloud` is `Error::Usage`; an empty `user` is `Error::Usage` too.
pub fn token_account(service: Service, user: &str) -> Result<String> {
    if service == Service::Nextcloud {
        return Err(crate::Error::Usage(
            "Nextcloud uses an app password, not a refresh token".into(),
        ));
    }
    if user.is_empty() {
        return Err(crate::Error::Usage("user must not be empty".into()));
    }
    Ok(format!("{}:{user}", service.key()))
}

/// The credential-store account the game-file sign-in is kept under when save sync is turned off:
/// `"game-files:<key>:<user>"`, e.g. `game_files_account(Service::Dropbox, "me")` ->
/// `"game-files:dropbox:me"`. Unlike `token_account` it serves Nextcloud too (an app password).
/// An empty `user` is `Error::Usage`.
pub fn game_files_account(service: Service, user: &str) -> Result<String> {
    if user.is_empty() {
        return Err(crate::Error::Usage("user must not be empty".into()));
    }
    Ok(format!("game-files:{}:{user}", service.key()))
}

/// A backend opened for a command, and the token source behind it (Google Drive and Dropbox
/// only). Run the command inside `storing_rotation`, so a rotated refresh token is stored the
/// moment the service issues it.
pub struct Opened {
    pub remote: Box<dyn Remote>,
    pub tokens: Option<TokenSource>,
}

/// Run `work`, a command over the backend `tokens` feeds, with every refresh token the service
/// rotates written to `store` under the config's `token_account` the moment it is issued
/// (`TokenSource::storing_rotation_in`, K8). A store that refuses it fails the command with
/// `Error::TokenNotStored` before the new token is used any further; the store is then tried
/// once more after `work`, so a store that recovered still keeps the token. `work`'s own error
/// comes first. With no token source (Nextcloud) this is just `work()`.
pub fn storing_rotation<T>(
    tokens: Option<&TokenSource>,
    config: &Config,
    store: &dyn CredentialStore,
    work: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let Some(tokens) = tokens else {
        return work();
    };
    let account = token_account(Service::from_server(&config.server)?, &config.user)?;
    storing_rotation_to(tokens, &account, store, work)
}

/// `storing_rotation` with the credential account named.
fn storing_rotation_to<T>(
    tokens: &TokenSource,
    account: &str,
    store: &dyn CredentialStore,
    work: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let result = tokens.storing_rotation_in(store, account, work);
    let stored = match tokens.rotated() {
        Some(rotated) => store.set(account, &rotated).map_err(|error| match error {
            Error::Credentials(why) => Error::TokenNotStored(why),
            other => Error::TokenNotStored(other.code().to_string()),
        }),
        None => Ok(()),
    };
    let value = result?;
    stored?;
    Ok(value)
}

/// The credential-store account a service's pending sign-in (`oauth::Pending`) waits under
/// between `setup --no-browser` and `setup --finish`: `"pending:<key>"`.
pub fn pending_account(service: Service) -> String {
    format!("pending:{}", service.key())
}

/// The account that records which Google client a refresh token was issued to: `"gdrive-client:<user>"`,
/// holding `"device"` (the TVs and limited-input client) or `"desktop"`. A refresh token only works
/// with the client that issued it, so `open` needs this to pick the right id.
pub fn google_client_account(user: &str) -> String {
    format!("gdrive-client:{user}")
}

/// Every credential-store account the config's sign-in lives under: the Nextcloud app password,
/// or a Google Drive or Dropbox refresh token with its bookkeeping (and any pending sign-in).
/// Switching services deletes these (docs/adr/0002-storage-backends.md: switching starts fresh).
pub fn credential_accounts(config: &Config) -> Result<Vec<String>> {
    let service = Service::from_server(&config.server)?;
    Ok(match service {
        Service::Nextcloud => vec![creds::account(&config.server, &config.user)?],
        Service::Gdrive => vec![
            token_account(service, &config.user)?,
            google_client_account(&config.user),
            pending_account(service),
        ],
        Service::Dropbox => vec![
            token_account(service, &config.user)?,
            pending_account(service),
        ],
    })
}

/// Open the service the config names, as a `Remote`: `webdav::WebDav` with the app password,
/// or `dropbox::Dropbox` / `gdrive::Drive` with a `oauth::TokenSource` over the stored
/// refresh token. No credential stored is `Error::NotSetUp`. The clients are this build's
/// (`ClientSet::shipped`); `open_with` takes others.
pub fn open(
    config: &Config,
    store: &dyn CredentialStore,
    transport: Arc<dyn Transport>,
    clock: Clock,
) -> Result<Box<dyn Remote>> {
    open_with(config, store, transport, clock, &ClientSet::shipped()).map(|opened| opened.remote)
}

/// `open` with the client ids passed in, and the token source returned for `storing_rotation`.
pub fn open_with(
    config: &Config,
    store: &dyn CredentialStore,
    transport: Arc<dyn Transport>,
    clock: Clock,
    clients: &ClientSet,
) -> Result<Opened> {
    let service = Service::from_server(&config.server)?;
    if !service.uses_oauth() {
        let url = webdav::files_url(&config.server, &config.user)?;
        let account = creds::account(&config.server, &config.user)?;
        let password = store.get(&account)?.ok_or(Error::NotSetUp)?;
        let remote = WebDav::new(&url, &config.user, password, transport);
        return Ok(Opened {
            remote: Box::new(remote),
            tokens: None,
        });
    }

    let refresh = store
        .get(&token_account(service, &config.user)?)?
        .ok_or(Error::NotSetUp)?;
    let kind = match service {
        Service::Gdrive => store.get(&google_client_account(&config.user))?,
        _ => None,
    };
    let client = client_for(service, clients, kind.as_ref().map(Secret::expose))?;
    let provider =
        oauth::provider(service).ok_or_else(|| Error::Usage("no OAuth provider".into()))?;
    let tokens = TokenSource::new(provider, client, refresh, transport.clone(), clock);
    let handle = tokens.clone();
    Ok(Opened {
        remote: backend(service, tokens, transport, clock)?,
        tokens: Some(handle),
    })
}

/// The second cloud opened like `open_with` opens the first: the mirror's service and user, the
/// primary's root and device. No credential stored is `Error::NotSetUp`.
pub fn open_mirror(
    primary: &Config,
    mirror: &MirrorConfig,
    store: &dyn CredentialStore,
    transport: Arc<dyn Transport>,
    clock: Clock,
    clients: &ClientSet,
) -> Result<Opened> {
    let config = Config {
        format: crate::local::FORMAT,
        server: mirror.server.clone(),
        user: mirror.user.clone(),
        root: primary.root.clone(),
        device: primary.device.clone(),
    };
    open_with(&config, store, transport, clock, clients)
}

/// A game-file source opened for the configured service, with the token source (when the
/// service uses OAuth) for `storing_rotation`.
pub struct OpenedGameSource {
    pub source: Box<dyn GameSource>,
    pub tokens: Option<TokenSource>,
    /// The credential account a rotated refresh token is written under: the sync token account
    /// while save sync is set up, or the game-files account after "turn off save sync". `None`
    /// for Nextcloud (an app password does not rotate).
    pub account: Option<String>,
    /// The second cloud's OAuth tokens, when this is a `MirrorSource`.
    pub secondary_tokens: Option<TokenSource>,
    /// The credential account for the second cloud's OAuth tokens.
    pub secondary_account: Option<String>,
}

/// The game-file source (`gamefiles::GameSource`) of the service this machine is set up for:
/// `webdav::WebDav` with the app password for Nextcloud, `dropbox::Dropbox` or `gdrive::Drive`
/// with a `TokenSource` over the stored refresh token (Drive keeps `drive.file`). No credential
/// stored is `Error::NotSetUp`. Every game-file entry point opens its source here, so no caller
/// is tied to one service.
pub fn open_game_source(
    config: &Config,
    store: &dyn CredentialStore,
    transport: Arc<dyn Transport>,
    clock: Clock,
    clients: &ClientSet,
) -> Result<OpenedGameSource> {
    let service = Service::from_server(&config.server)?;
    if !service.uses_oauth() {
        let url = webdav::files_url(&config.server, &config.user)?;
        let account = creds::account(&config.server, &config.user)?;
        let password = store.get(&account)?.ok_or(Error::NotSetUp)?;
        return Ok(OpenedGameSource {
            source: Box::new(WebDav::new(&url, &config.user, password, transport)),
            tokens: None,
            account: None,
            secondary_tokens: None,
            secondary_account: None,
        });
    }
    let refresh = store
        .get(&token_account(service, &config.user)?)?
        .ok_or(Error::NotSetUp)?;
    let kind = match service {
        Service::Gdrive => store.get(&google_client_account(&config.user))?,
        _ => None,
    };
    let client = client_for(service, clients, kind.as_ref().map(Secret::expose))?;
    let provider =
        oauth::provider(service).ok_or_else(|| Error::Usage("no OAuth provider".into()))?;
    let tokens = TokenSource::new(provider, client, refresh, transport.clone(), clock);
    let handle = tokens.clone();
    let source: Box<dyn GameSource> = match service {
        Service::Gdrive => Box::new(Drive::new(tokens, transport, clock)),
        _ => Box::new(Dropbox::new(tokens, transport)),
    };
    Ok(OpenedGameSource {
        source,
        tokens: Some(handle),
        account: Some(token_account(service, &config.user)?),
        secondary_tokens: None,
        secondary_account: None,
    })
}

/// The game-file source for a machine after "turn off save sync": the game-files setup record
/// and the game-files account (`game_files_account`), with the Google client kind the record
/// kept. `Error::NotSetUp` when there is neither. This is the fallback for game-file work only;
/// the save-sync commands still require the config.
pub fn open_game_source_from_setup(
    setup: &crate::local::GameFilesSetup,
    store: &dyn CredentialStore,
    transport: Arc<dyn Transport>,
    clock: Clock,
    clients: &ClientSet,
) -> Result<OpenedGameSource> {
    let service = Service::from_server(&setup.server)?;
    let account = game_files_account(service, &setup.user)?;
    let secret = store.get(&account)?.ok_or(Error::NotSetUp)?;
    if !service.uses_oauth() {
        let url = webdav::files_url(&setup.server, &setup.user)?;
        return Ok(OpenedGameSource {
            source: Box::new(WebDav::new(&url, &setup.user, secret, transport)),
            tokens: None,
            account: None,
            secondary_tokens: None,
            secondary_account: None,
        });
    }
    let client = client_for(service, clients, setup.client_kind.as_deref())?;
    let provider =
        oauth::provider(service).ok_or_else(|| Error::Usage("no OAuth provider".into()))?;
    let tokens = TokenSource::new(provider, client, secret, transport.clone(), clock);
    let handle = tokens.clone();
    let source: Box<dyn GameSource> = match service {
        Service::Gdrive => Box::new(Drive::new(tokens, transport, clock)),
        _ => Box::new(Dropbox::new(tokens, transport)),
    };
    Ok(OpenedGameSource {
        source,
        tokens: Some(handle),
        account: Some(account),
        secondary_tokens: None,
        secondary_account: None,
    })
}

/// The second cloud's game-file source, opened like the primary's (`open_game_source`): the
/// mirror's service and user, its own stored sign-in (the sync token account). The mirror's
/// `root` and `device` are the primary's and unused for a game-file source. No secret stored is
/// `Error::NotSetUp`.
fn open_mirror_game_source(
    mirror: &MirrorConfig,
    store: &dyn CredentialStore,
    transport: Arc<dyn Transport>,
    clock: Clock,
    clients: &ClientSet,
) -> Result<OpenedGameSource> {
    let config = Config {
        format: crate::local::FORMAT,
        server: mirror.server.clone(),
        user: mirror.user.clone(),
        root: String::new(),
        device: String::new(),
    };
    open_game_source(&config, store, transport, clock, clients)
}

/// An opened source, or `None` when that side has no stored sign-in. A missing sign-in is never
/// an error: the other cloud is used alone.
fn signed_in(opened: Result<OpenedGameSource>) -> Result<Option<OpenedGameSource>> {
    match opened {
        Ok(opened) => Ok(Some(opened)),
        Err(Error::NotSetUp) => Ok(None),
        Err(error) => Err(error),
    }
}

/// The one source when only one cloud is signed in, else a `MirrorSource` over both. A rotated
/// refresh token is kept for whichever cloud's sign-in was opened first, so the primary's while
/// it is set up.
fn combine(
    primary: Option<OpenedGameSource>,
    secondary: Option<OpenedGameSource>,
) -> Result<OpenedGameSource> {
    match (primary, secondary) {
        (Some(primary), Some(secondary)) => Ok(OpenedGameSource {
            source: Box::new(MirrorSources::new(primary.source, secondary.source)),
            tokens: primary.tokens,
            account: primary.account,
            secondary_tokens: secondary.tokens,
            secondary_account: secondary.account,
        }),
        (Some(primary), None) => Ok(primary),
        (None, Some(secondary)) => Ok(secondary),
        (None, None) => Err(Error::NotSetUp),
    }
}

/// `open_game_source` combined with the second cloud when one is recorded (docs/assets.md,
/// docs/services.md): a `MirrorSource` over the two when both are signed in, else whichever one
/// is. A cloud that is not signed in is skipped, never an error.
pub fn open_game_source_with_mirror(
    config: &Config,
    mirror: Option<&MirrorConfig>,
    store: &dyn CredentialStore,
    transport: Arc<dyn Transport>,
    clock: Clock,
    clients: &ClientSet,
) -> Result<OpenedGameSource> {
    let primary = signed_in(open_game_source(
        config,
        store,
        transport.clone(),
        clock,
        clients,
    ))?;
    let secondary = match mirror {
        Some(mirror) => signed_in(open_mirror_game_source(
            mirror, store, transport, clock, clients,
        ))?,
        None => None,
    };
    combine(primary, secondary)
}

/// `open_game_source_from_setup` combined with the second cloud, as `open_game_source_with_mirror`
/// is for the save-sync config.
pub fn open_game_source_from_setup_with_mirror(
    setup: &crate::local::GameFilesSetup,
    mirror: Option<&MirrorConfig>,
    store: &dyn CredentialStore,
    transport: Arc<dyn Transport>,
    clock: Clock,
    clients: &ClientSet,
) -> Result<OpenedGameSource> {
    let primary = signed_in(open_game_source_from_setup(
        setup,
        store,
        transport.clone(),
        clock,
        clients,
    ))?;
    let secondary = match mirror {
        Some(mirror) => signed_in(open_mirror_game_source(
            mirror, store, transport, clock, clients,
        ))?,
        None => None,
    };
    combine(primary, secondary)
}

/// `open_game_source` for game-file work: the save-sync config's service when it is set up,
/// else the record "turn off save sync" kept. When a second cloud is recorded, the two are
/// combined into a `MirrorSource` (docs/assets.md, docs/services.md); a side that is not signed
/// in is skipped. `Error::NotSetUp` when neither cloud exists.
pub fn open_game_files_source(
    store: &crate::local::LocalStore,
    creds: &dyn CredentialStore,
    transport: Arc<dyn Transport>,
    clock: Clock,
    clients: &ClientSet,
) -> Result<OpenedGameSource> {
    if let Some(config) = store.load_config()? {
        let mirror = store.load_mirror()?;
        return open_game_source_with_mirror(
            &config,
            mirror.as_ref(),
            creds,
            transport,
            clock,
            clients,
        );
    }
    let setup = store.load_game_files_setup()?.ok_or(Error::NotSetUp)?;
    let mirror = store.load_mirror()?;
    open_game_source_from_setup_with_mirror(
        &setup,
        mirror.as_ref(),
        creds,
        transport,
        clock,
        clients,
    )
}

/// Like `storing_rotation`, for a game-file source: a rotated refresh token goes to the account
/// `opened` was opened with (the sync token account, or the game-files account after sync-off).
pub fn storing_game_rotation<T>(
    opened: &OpenedGameSource,
    store: &dyn CredentialStore,
    work: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let primary = opened.tokens.as_ref().zip(opened.account.as_deref());
    let secondary = opened
        .secondary_tokens
        .as_ref()
        .zip(opened.secondary_account.as_deref());
    let result = match (primary, secondary) {
        (Some((tokens, account)), Some((secondary, secondary_account))) => tokens
            .storing_rotation_in(store, account, || {
                secondary.storing_rotation_in(store, secondary_account, work)
            }),
        (Some((tokens, account)), None) => tokens.storing_rotation_in(store, account, work),
        (None, Some((tokens, account))) => tokens.storing_rotation_in(store, account, work),
        (None, None) => return work(),
    };
    let stored = [primary, secondary]
        .into_iter()
        .flatten()
        .try_for_each(|(tokens, account)| match tokens.rotated() {
            Some(rotated) => store.set(account, &rotated).map_err(|error| match error {
                Error::Credentials(why) => Error::TokenNotStored(why),
                other => Error::TokenNotStored(other.code().to_string()),
            }),
            None => Ok(()),
        });
    let value = result?;
    stored?;
    Ok(value)
}

/// One cloud of `with_game_files_remotes`: its backend and where its rotated token goes.
struct GameFilesCloud {
    service: Service,
    opened: Opened,
    account: Option<String>,
}

impl GameFilesCloud {
    fn named(&self) -> (&'static str, &dyn Remote) {
        (self.service.key(), &*self.opened.remote)
    }

    fn storing<T>(
        &self,
        store: &dyn CredentialStore,
        work: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        match (self.opened.tokens.as_ref(), self.account.as_deref()) {
            (Some(tokens), Some(account)) => storing_rotation_to(tokens, account, store, work),
            _ => work(),
        }
    }
}

/// The primary cloud after "turn off save sync": the game-files record and its own account.
fn open_from_setup(
    setup: &crate::local::GameFilesSetup,
    store: &dyn CredentialStore,
    transport: Arc<dyn Transport>,
    clock: Clock,
    clients: &ClientSet,
) -> Result<GameFilesCloud> {
    let service = Service::from_server(&setup.server)?;
    let account = game_files_account(service, &setup.user)?;
    let secret = store.get(&account)?.ok_or(Error::NotSetUp)?;
    if !service.uses_oauth() {
        let url = webdav::files_url(&setup.server, &setup.user)?;
        let remote = WebDav::new(&url, &setup.user, secret, transport);
        return Ok(GameFilesCloud {
            service,
            opened: Opened {
                remote: Box::new(remote),
                tokens: None,
            },
            account: None,
        });
    }
    let client = client_for(service, clients, setup.client_kind.as_deref())?;
    let provider =
        oauth::provider(service).ok_or_else(|| Error::Usage("no OAuth provider".into()))?;
    let tokens = TokenSource::new(provider, client, secret, transport.clone(), clock);
    let handle = tokens.clone();
    Ok(GameFilesCloud {
        service,
        opened: Opened {
            remote: backend(service, tokens, transport, clock)?,
            tokens: Some(handle),
        },
        account: Some(account),
    })
}

/// Run `work` with a `Remote` for each cloud that serves game files, the primary first, each
/// named by its `Service::key`: what `open_game_files_source` opens, for work that has to list
/// folders and tell the clouds apart. A side with no stored sign-in is skipped;
/// `Error::NotSetUp` when neither exists. Rotated refresh tokens are stored as they are issued.
pub fn with_game_files_remotes<T>(
    store: &crate::local::LocalStore,
    creds: &dyn CredentialStore,
    transport: Arc<dyn Transport>,
    clock: Clock,
    clients: &ClientSet,
    work: impl FnOnce(&[(&'static str, &dyn Remote)]) -> Result<T>,
) -> Result<T> {
    // `None` for a side with no stored sign-in, as `signed_in` does for a source.
    fn present(cloud: Result<GameFilesCloud>) -> Result<Option<GameFilesCloud>> {
        match cloud {
            Ok(cloud) => Ok(Some(cloud)),
            Err(Error::NotSetUp) => Ok(None),
            Err(error) => Err(error),
        }
    }
    let synced = |config: &Config, opened: Result<Opened>| -> Result<GameFilesCloud> {
        let service = Service::from_server(&config.server)?;
        let account = if service.uses_oauth() {
            Some(token_account(service, &config.user)?)
        } else {
            None
        };
        Ok(GameFilesCloud {
            service,
            opened: opened?,
            account,
        })
    };

    let config = store.load_config()?;
    let primary = match &config {
        Some(config) => {
            let opened = open_with(config, creds, transport.clone(), clock, clients);
            present(synced(config, opened))?
        }
        None => {
            let setup = store.load_game_files_setup()?.ok_or(Error::NotSetUp)?;
            present(open_from_setup(
                &setup,
                creds,
                transport.clone(),
                clock,
                clients,
            ))?
        }
    };
    let secondary = match store.load_mirror()? {
        Some(mirror) => {
            let config = Config {
                format: crate::local::FORMAT,
                server: mirror.server,
                user: mirror.user,
                root: String::new(),
                device: String::new(),
            };
            let opened = open_with(&config, creds, transport, clock, clients);
            present(synced(&config, opened))?
        }
        None => None,
    };

    match (primary, secondary) {
        (Some(one), Some(two)) => one.storing(creds, || {
            two.storing(creds, || work(&[one.named(), two.named()]))
        }),
        (Some(one), None) | (None, Some(one)) => one.storing(creds, || work(&[one.named()])),
        (None, None) => Err(Error::NotSetUp),
    }
}

/// The `Remote` of an OAuth service over `tokens`.
fn backend(
    service: Service,
    tokens: TokenSource,
    transport: Arc<dyn Transport>,
    clock: Clock,
) -> Result<Box<dyn Remote>> {
    match service {
        Service::Gdrive => Ok(Box::new(Drive::new(tokens, transport, clock))),
        Service::Dropbox => Ok(Box::new(Dropbox::new(tokens, transport))),
        Service::Nextcloud => Err(Error::Usage("Nextcloud does not use OAuth".into())),
    }
}

/// The signed-in account's e-mail address, and the backend over `tokens`, straight after a
/// sign-in: `setup` needs the address for the config and the account's folder for `ensure_dir`.
pub fn sign_in_account(
    service: Service,
    tokens: TokenSource,
    transport: Arc<dyn Transport>,
    clock: Clock,
) -> Result<(String, Box<dyn Remote>)> {
    match service {
        Service::Gdrive => {
            let drive = Drive::new(tokens, transport, clock);
            let email = drive.account_email()?;
            Ok((email, Box::new(drive)))
        }
        Service::Dropbox => {
            let dropbox = Dropbox::new(tokens, transport);
            let email = dropbox.account_email()?;
            Ok((email, Box::new(dropbox)))
        }
        Service::Nextcloud => Err(Error::Usage("Nextcloud does not use OAuth".into())),
    }
}

/// The client a service's tokens are issued to: Dropbox's, or for Google Drive the device one
/// when the sign-in recorded `"device"` (`google_client_account`), else the desktop one.
pub fn client_for(
    service: Service,
    clients: &ClientSet,
    google_kind: Option<&str>,
) -> Result<Client> {
    match service {
        Service::Dropbox => Ok(clients.dropbox),
        Service::Gdrive if google_kind == Some("device") => Ok(clients.google_device),
        Service::Gdrive => Ok(clients.google_desktop),
        Service::Nextcloud => Err(Error::Usage("Nextcloud does not use OAuth".into())),
    }
}
