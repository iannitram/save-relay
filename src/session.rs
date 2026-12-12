//! The before-Play save-sync session controller (issue #491) over save-relay's own sync
//! engine, local store and service layer.
//!
//! Before a game starts, [`Controller::before_play`] checks whether save sync is configured:
//! - Not set up: offers the first-start sign-in screen once (unless the player already chose
//!   "Not now", stored in `LocalStore`'s `settings.json`).
//! - Set up: reads [`sync::status`]'s `push_waiting` flag, runs [`sync::pull`], and maps the
//!   answer through [`decide`] into one [`Action`].
//!
//! A game starts only after a sync succeeds (`Start::Synced`), after Play anyway resolves a
//! held game (`Start::Synced`), or with save sync off (`Start::SyncOff`). Every screen is drawn
//! by the embedding app through the [`Prompt`] trait; sign-in itself stays with save-relay's
//! existing setup and sign-in start/finish calls so Nextcloud, Google Drive and Dropbox all work.

use crate::api::{self, Side, SyncReport};
use crate::card::Card;
use crate::clients::ClientSet;
use crate::creds::{self, CredentialStore};
use crate::error::{Error, Result};
use crate::http::Transport;
use crate::layout::Layout;
use crate::local::{Config, GameFilesSetup, LocalStore, MirrorConfig};
use crate::mirror::run;
use crate::service::{self, Service};
use crate::stamp::Clock;
use crate::sync::{self, Game, Resolve};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

/// Both sides of a conflict, as [`SyncReport`] returned them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conflict {
    pub server: Option<Side>,
    pub local: Option<Side>,
    pub server_card: Option<Card>,
    pub local_card: Option<Card>,
}

/// What one pull or push answer means for the app. Pure: [`decide`] makes it, the loop acts on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Pulled, pushed, adopted or nothing to do: the game may start.
    Play,
    /// Save sync is not set up (or off): the game starts with sync off.
    PlaySyncOff,
    /// The server could not be reached: the game does not start; offer Retry.
    RefuseOffline,
    /// Both sides changed: show both, start nothing until one is picked.
    PickConflict(Box<Conflict>),
    /// Another device has the game open: name it; start only on Play anyway.
    AskHeld { device: String, since: String },
    /// The service refused the sign-in (or it expired): ask the player to sign in again.
    SignInAgain,
    /// Any other error (including `busy` behind a running sync): show its message and offer Retry.
    ShowError(String),
}

/// Map a [`sync::pull`] (or [`sync::push`]) result to one [`Action`].
///
/// `api::Action::Offline` / `Deferred` and `Error::Unreachable` map to [`Action::RefuseOffline`].
/// `Error::Busy` (another sync holds the game's lock, #438) maps to [`Action::ShowError`],
/// never `RefuseOffline`.
pub fn decide(result: &Result<SyncReport>) -> Action {
    match result {
        Ok(report) => match report.sync.action {
            api::Action::Noop
            | api::Action::Adopted
            | api::Action::Pulled
            | api::Action::Pushed => Action::Play,
            api::Action::Offline | api::Action::Deferred => Action::RefuseOffline,
            api::Action::Conflict => Action::PickConflict(Box::new(Conflict {
                server: report.sync.server.clone(),
                local: report.sync.local.clone(),
                server_card: report.server_card.clone(),
                local_card: report.local_card.clone(),
            })),
            api::Action::Held => match &report.held {
                Some(held) => Action::AskHeld {
                    device: held.device.clone(),
                    since: held.since.clone(),
                },
                None => Action::ShowError(report.sync.message.clone()),
            },
        },
        Err(Error::NotSetUp) => Action::PlaySyncOff,
        Err(Error::AuthFailed | Error::ReauthNeeded(_)) => Action::SignInAgain,
        Err(Error::Unreachable(_)) => Action::RefuseOffline,
        Err(other) => Action::ShowError(other.to_string()),
    }
}

/// What the sign-in screen needs to show: either the first start's offer (`allow_not_now: true`)
/// or sign-in again after the service refused or lost the stored sign-in (`allow_not_now: false`,
/// with the configured `service`, `server` and `user` filled in). Sign-in itself runs through
/// save-relay's existing setup or sign-in start/finish calls; this struct carries no secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignInForm {
    /// Configured service when signing in again; `None` on first start.
    pub service: Option<Service>,
    /// Configured server address or service key when signing in again; empty on first start.
    pub server: String,
    /// Configured user or account when signing in again; empty on first start.
    pub user: String,
    /// True on first start (offer "Not now"); false when save sync is already set up.
    pub allow_not_now: bool,
    /// Why sign-in is shown (e.g. the service refused the sign-in); `None` on first start.
    pub message: Option<String>,
}

/// What the player did on the sign-in screen. The app runs save-relay's own setup or sign-in
/// start/finish calls for any of the three services; no password or token ever passes through
/// this enum.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignInAnswer {
    /// Sign-in finished and stored the config and credential.
    SignedIn,
    /// First start only: leave save sync off and do not ask again.
    NotNow,
    /// Closed the screen without signing in.
    Cancel,
}

/// Why the game is not starting yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Blocked {
    /// The server could not be reached.
    Offline,
    /// Any other error (including `busy` behind a running sync).
    Error(String),
    /// The sign-in screen was cancelled while save sync is set up.
    SignInCancelled,
}

/// What the player chose on a blocked screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockedAnswer {
    Retry,
    /// Only offered after a cancelled sign-in.
    SignInAgain,
    /// Turn save sync off on this device (keeping any game-file sign-in, #493) and start with
    /// sync off (`ask_off = true` too). Offered after a cancelled sign-in and on an error, never
    /// when offline: the player chose it, nothing chose it for them.
    TurnOff,
}

/// What the player chose when another device has the game open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeldAnswer {
    PlayAnyway,
    CheckAgain,
}

/// The screens. Hangar or the app draws them; tests supply a scripted prompt. Every method blocks
/// on the controller's thread until the player answers.
pub trait Prompt {
    fn sign_in(&self, form: &SignInForm) -> SignInAnswer;
    /// Both sides of a conflict; `Resolve::KeepLocal` keeps this device's saves.
    fn conflict(&self, conflict: &Conflict) -> Resolve;
    fn held(&self, device: &str, since: &str) -> HeldAnswer;
    /// The game does not start yet; offer Retry (and Sign in again when `SignInCancelled`;
    /// Turn off save sync when `SignInCancelled` or `Error`, never when `Offline`).
    fn blocked(&self, why: &Blocked) -> BlockedAnswer;
}

/// How the controller opens the configured service as a [`crate::remote::Remote`] and turns save
/// sync off. [`TransportConnector`] opens Nextcloud, Google Drive or Dropbox over any
/// [`http::Transport`](crate::http::Transport); tests plug in a connector backed by
/// [`crate::remote::MemoryRemote`].
pub trait Connector {
    /// Open the configured service as a `Remote` (with any OAuth token source for rotation).
    /// Return `Err(Error::NotSetUp)` when the config exists but the credential is missing.
    fn open(&self, config: &Config, creds: &dyn CredentialStore) -> Result<service::Opened>;

    /// Open the second cloud configured in `mirror.json` (#776). Defaults to calling
    /// [`Connector::open`] with a synthetic `Config` carrying `mirror`'s `server` and `user` and
    /// `primary`'s `root` and `device`, so custom connectors inherit two-cloud support cleanly.
    fn open_mirror(
        &self,
        primary: &Config,
        mirror: &MirrorConfig,
        creds: &dyn CredentialStore,
    ) -> Result<service::Opened> {
        let config = Config {
            format: crate::local::FORMAT,
            server: mirror.server.clone(),
            user: mirror.user.clone(),
            root: primary.root.clone(),
            device: primary.device.clone(),
        };
        self.open(&config, creds)
    }

    /// Turn off save sync on this device, keeping any game-file sign-in (#493) and clearing
    /// sync state. The default calls [`turn_off_sync`].
    fn turn_off(&self, store: &LocalStore, creds: &dyn CredentialStore) -> Result<()> {
        turn_off_sync(store, creds)
    }
}

/// Real [`Connector`] over any [`Transport`] (including a host app's callback transport on mobile
/// builds without the `http` feature) and [`ClientSet`].
pub struct TransportConnector {
    transport: Arc<dyn Transport>,
    clients: ClientSet,
    clock: Clock,
}

impl TransportConnector {
    pub fn new(transport: Arc<dyn Transport>, clients: ClientSet, clock: Clock) -> Self {
        TransportConnector {
            transport,
            clients,
            clock,
        }
    }

    /// Connector using `UreqTransport`, shipped OAuth clients and the system clock.
    #[cfg(feature = "http")]
    pub fn live() -> Self {
        TransportConnector {
            transport: Arc::new(crate::http::UreqTransport::new()),
            clients: ClientSet::shipped(),
            clock: unix_now,
        }
    }
}

impl Connector for TransportConnector {
    fn open(&self, config: &Config, creds: &dyn CredentialStore) -> Result<service::Opened> {
        service::open_with(
            config,
            creds,
            self.transport.clone(),
            self.clock,
            &self.clients,
        )
    }

    fn open_mirror(
        &self,
        primary: &Config,
        mirror: &MirrorConfig,
        creds: &dyn CredentialStore,
    ) -> Result<service::Opened> {
        service::open_mirror(
            primary,
            mirror,
            creds,
            self.transport.clone(),
            self.clock,
            &self.clients,
        )
    }
}

/// Current Unix timestamp in seconds.
pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs())
}

/// Whether a game screen restored in a new process may start without running the before-Play
/// controller first: true when [`Controller::before_play`] already ran in this process (`booted`),
/// or when save sync is not set up (`!configured`) and the player already opted out of the
/// first-start offer (`ask_off`).
pub fn ready_without_prompt(booted: bool, configured: bool, ask_off: bool) -> bool {
    booted || (!configured && ask_off)
}

/// What the sign-in screen says when the service refused this device's sign-in: an app password
/// for Nextcloud, a new sign-in for Dropbox or Google Drive.
pub fn sign_in_again_message(server: &str) -> String {
    match Service::from_server(server) {
        Ok(service) if service.uses_oauth() => format!(
            "{} refused this device's sign-in. Sign in again to play.",
            service.label()
        ),
        _ => "The server refused the sign-in. Enter a new app password to play.".into(),
    }
}

/// Turn off save sync on this device: keep any game-file sign-in (#493) when the config and
/// secret can be read, delete the sync credential accounts (best effort, falling back to
/// `retain` / `remove_file` on a file store), and remove `config.json` and every per-game
/// waiting/session/pending marker. Save files are never touched.
pub fn turn_off_sync(store: &LocalStore, creds: &dyn CredentialStore) -> Result<()> {
    let mut leftover: Vec<String> = Vec::new();
    if let Ok(Some(config)) = store.load_config() {
        if let Ok(service) = Service::from_server(&config.server) {
            let secret_account = match service {
                Service::Nextcloud => creds::account(&config.server, &config.user).ok(),
                _ => service::token_account(service, &config.user).ok(),
            };
            let secret = secret_account.and_then(|account| creds.get(&account).ok().flatten());
            let client_kind = if service == Service::Gdrive {
                creds
                    .get(&service::google_client_account(&config.user))
                    .ok()
                    .flatten()
                    .map(|kind| kind.expose().to_string())
            } else {
                None
            };
            let game_account = service::game_files_account(service, &config.user).ok();
            let copied = match (&secret, &game_account) {
                (Some(secret), Some(account)) => creds.set(account, secret).is_ok(),
                _ => false,
            };
            if copied {
                // Nothing is deleted until the setup record is safely written: a copied
                // game-file credential without its record cannot be opened by downloads.
                if let Err(error) = store.save_game_files_setup(&GameFilesSetup {
                    server: config.server.clone(),
                    user: config.user.clone(),
                    client_kind,
                }) {
                    if let Some(account) = &game_account {
                        let _ = creds.delete(account);
                    }
                    return Err(error);
                }
            }
            if let Ok(accounts) = service::credential_accounts(&config) {
                let mut failed: Vec<String> = Vec::new();
                for account in &accounts {
                    if creds.delete(account).is_err() {
                        failed.push(account.clone());
                    }
                }
                if !failed.is_empty() {
                    let kept = match &game_account {
                        Some(account) => creds.retain(&[account.as_str()]),
                        None => creds.retain(&[]),
                    };
                    if kept.is_err() && creds.remove_file().is_err() {
                        leftover = failed;
                    }
                }
            }
        }
    }

    store.clear_config()?;
    store.clear_all_push_waiting()?;
    store.clear_all_mark_waiting()?;
    store.clear_all_sessions()?;
    store.clear_all_pending()?;

    if !leftover.is_empty() {
        return Err(Error::Credentials(format!(
            "save sync is off, but the {} credential store still holds: {}",
            creds.kind(),
            leftover.join(", ")
        )));
    }
    Ok(())
}

/// How [`Controller::before_play`] let the game start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Start {
    /// A pull (or upload of offline changes, or Play anyway) succeeded: save sync is on.
    Synced,
    /// Save sync is not set up or was turned off: the game starts with sync off.
    SyncOff,
}

/// The before-Play save-sync controller.
///
/// Drives the pre-launch loop over `sync::status` and `sync::pull`: a game starts only after a
/// sync succeeds (`Start::Synced`), after Play anyway resolves (`Start::Synced`), or with save
/// sync off (`Start::SyncOff`). Every screen is drawn through [`Prompt`].
pub struct Controller<'a> {
    pub game: &'a Game,
    pub store: &'a LocalStore,
    pub creds: &'a dyn CredentialStore,
    pub connector: &'a dyn Connector,
    pub prompt: &'a dyn Prompt,
    /// Clock returning Unix seconds; passed in so tests can pin timestamps.
    pub clock: Clock,
    /// One line per event, never holding a password or token.
    pub log: Box<dyn Fn(&str) + 'a>,
}

enum Opened {
    Sync {
        config: Box<Config>,
        opened: Box<service::Opened>,
        mirror: Option<(MirrorConfig, Box<service::Opened>)>,
        mirror_unauthenticated: bool,
    },
    /// Save sync is not set up (`config.json` absent).
    Off,
    /// Configured (`config.json` present) but the credential is missing or refused.
    NeedsSignIn { server: String, user: String },
}

enum Attempt {
    /// The game may start.
    Start(Start),
    /// Go round again (a retry, a conflict answer, a held answer).
    Again,
    SignIn {
        server: String,
        user: String,
    },
}

impl Controller<'_> {
    /// Returns only when the game may start: after a sync succeeded (`Start::Synced`), after Play
    /// anyway resolved a held game (`Start::Synced`), or with save sync off (`Start::SyncOff`).
    /// Every other answer returns to the prompt; a panic inside the sync loop never starts the
    /// game unsynced.
    pub fn before_play(&self) -> Start {
        loop {
            match catch_unwind(AssertUnwindSafe(|| self.sync_first())) {
                Ok(start) => return start,
                Err(_) => {
                    // Refuse until synced: a panic never starts the game. Show an error screen
                    // and go again; with no prompt to show it on, abort rather than start.
                    self.log("save sync stopped by a panic");
                    let shown = catch_unwind(AssertUnwindSafe(|| {
                        self.prompt
                            .blocked(&Blocked::Error("Save sync stopped unexpectedly.".into()))
                    }));
                    match shown {
                        Ok(BlockedAnswer::TurnOff) => {
                            // The way out of a setup that panics every time: forget it so the
                            // next round finds sync off. A panic in turning off changes nothing;
                            // the screen comes back.
                            let _ = catch_unwind(AssertUnwindSafe(|| self.turn_off()));
                        }
                        Ok(_) => {}
                        Err(_) => std::process::abort(),
                    }
                }
            }
        }
    }

    fn sync_first(&self) -> Start {
        let mut resolve: Option<Resolve> = None;
        let mut anyway = false;
        loop {
            match self.opened() {
                Err(Error::Unreachable(_)) => {
                    self.log("the server could not be reached: waiting to retry");
                    let _ = self.prompt.blocked(&Blocked::Offline);
                }
                Err(error) => {
                    let message = error.to_string();
                    self.log(&format!("save sync could not be opened: {message}"));
                    let answer = self.prompt.blocked(&Blocked::Error(message));
                    self.answered(answer);
                }
                Ok(Opened::Off) => {
                    if !self.first_start() {
                        self.log("save sync is off");
                        return Start::SyncOff;
                    }
                }
                Ok(Opened::NeedsSignIn { server, user }) => self.sign_in_again(&server, &user),
                Ok(Opened::Sync {
                    config,
                    opened,
                    mirror,
                    mirror_unauthenticated,
                }) => {
                    match self.attempt(
                        &config,
                        &opened,
                        mirror.as_ref().map(|(m, o)| (m, o.as_ref())),
                        mirror_unauthenticated,
                        &mut resolve,
                        &mut anyway,
                    ) {
                        Attempt::Start(start) => return start,
                        Attempt::Again => {}
                        Attempt::SignIn { server, user } => self.sign_in_again(&server, &user),
                    }
                }
            }
        }
    }

    fn attempt(
        &self,
        config: &Config,
        opened: &service::Opened,
        mirror: Option<(&MirrorConfig, &service::Opened)>,
        mirror_unauthenticated: bool,
        resolve: &mut Option<Resolve>,
        anyway: &mut bool,
    ) -> Attempt {
        let layout = match Layout::new(&config.root) {
            Ok(layout) => layout,
            Err(error) => {
                let message = error.to_string();
                self.log(&format!("save sync error: {message}"));
                let answer = self.prompt.blocked(&Blocked::Error(message));
                self.answered(answer);
                return Attempt::Again;
            }
        };
        let now = (self.clock)();
        let session = sync::Session {
            remote: opened.remote.as_ref(),
            layout: layout.clone(),
            device: config.device.clone(),
            now,
        };
        let result = service::storing_rotation(opened.tokens.as_ref(), config, self.creds, || {
            if let Some((mirror_cfg, sec_opened)) = mirror {
                let mirror_as_config = Config {
                    format: crate::local::FORMAT,
                    server: mirror_cfg.server.clone(),
                    user: mirror_cfg.user.clone(),
                    root: config.root.clone(),
                    device: config.device.clone(),
                };
                return service::storing_rotation(
                    sec_opened.tokens.as_ref(),
                    &mirror_as_config,
                    self.creds,
                    || {
                        let scratch = self.store.dirs().data.join("mirror-scratch");
                        std::fs::create_dir_all(&scratch)?;
                        let mut status = sync::status(&session, self.game, self.store)?;
                        if !status.reachable {
                            let sec_session = sync::Session {
                                remote: sec_opened.remote.as_ref(),
                                layout: layout.clone(),
                                device: config.device.clone(),
                                now,
                            };
                            match sync::status(&sec_session, self.game, self.store) {
                                Ok(sec_status) if sec_status.reachable => status = sec_status,
                                Ok(_) => {}
                                Err(error) if run::secondary_cred_unavailable(&error) => {}
                                Err(error) => return Err(error),
                            }
                        }
                        if status.push_waiting {
                            self.log("a previous push is waiting; pulling to sync");
                        }
                        let pair = run::Pair {
                            primary: opened.remote.as_ref(),
                            secondary: sec_opened.remote.as_ref(),
                        };
                        let ctx = run::Ctx {
                            layout: &layout,
                            device: &config.device,
                            now,
                            game: self.game,
                            store: self.store,
                            scratch: &scratch,
                        };
                        run::pull_mirrored(&pair, &ctx, *resolve, *anyway).map(|m| m.report)
                    },
                );
            }
            // Read `status`'s `push_waiting` before pulling. save-relay's `pull` already uploads
            // local changes made offline when the server has not moved, while still enforcing
            // conflict and held checks and acquiring the per-game lock (#438).
            let status = sync::status(&session, self.game, self.store)?;
            if status.push_waiting {
                self.log("a previous push is waiting; pulling to sync");
            }
            // After Play anyway a conflict can still come: its answer goes with `anyway`.
            let report = sync::pull(&session, self.game, self.store, *resolve, *anyway)?;
            if mirror_unauthenticated && report.sync.action != api::Action::Offline {
                let _ = self.store.mark_mirror_pending(&self.game.manifest.id);
            }
            Ok(report)
        });
        *resolve = None;
        match decide(&result) {
            Action::Play => {
                self.log("pulled: the game may start");
                Attempt::Start(Start::Synced)
            }
            Action::PlaySyncOff => {
                self.log("save sync is off");
                Attempt::Start(Start::SyncOff)
            }
            Action::RefuseOffline => {
                self.log("the server could not be reached: waiting to retry");
                let _ = self.prompt.blocked(&Blocked::Offline);
                Attempt::Again
            }
            Action::PickConflict(conflict) => {
                self.log("local and server saves changed: asking which to keep");
                *resolve = Some(self.prompt.conflict(&conflict));
                Attempt::Again
            }
            Action::AskHeld { device, since } => {
                self.log("another device has the game open");
                if self.prompt.held(&device, &since) == HeldAnswer::PlayAnyway {
                    *anyway = true;
                }
                Attempt::Again
            }
            Action::SignInAgain => {
                self.log("the service refused the sign-in");
                Attempt::SignIn {
                    server: config.server.clone(),
                    user: config.user.clone(),
                }
            }
            Action::ShowError(message) => {
                self.log(&format!("save sync error: {message}"));
                let answer = self.prompt.blocked(&Blocked::Error(message));
                self.answered(answer);
                Attempt::Again
            }
        }
    }

    /// First-start sign-in offer (with "Not now"). Returns `true` once the app finished sign-in
    /// so the outer loop opens the newly configured backend and pulls.
    fn first_start(&self) -> bool {
        if self.store.ask_off() {
            return false;
        }
        let form = SignInForm {
            service: None,
            server: String::new(),
            user: String::new(),
            allow_not_now: true,
            message: None,
        };
        match self.prompt.sign_in(&form) {
            SignInAnswer::NotNow => {
                if self.store.remember_not_now().is_err() {
                    self.log("Not now could not be remembered");
                }
                false
            }
            // Closed without an answer: sync stays off for this start, and next start asks again.
            SignInAnswer::Cancel => false,
            SignInAnswer::SignedIn => {
                // A new sign-in starts with a pull, whatever push an older setup left.
                let _ = self.store.clear_push_waiting(&self.game.manifest.id);
                self.log("save sync is set up");
                true
            }
        }
    }

    /// Ask the player to sign in again (configured service/server/user filled in, no "Not now").
    /// Returns when the app finished sign-in, or when the player cancels and picks Retry or
    /// Turn off save sync.
    fn sign_in_again(&self, server: &str, user: &str) {
        let form = SignInForm {
            service: Service::from_server(server).ok(),
            server: server.to_string(),
            user: user.to_string(),
            allow_not_now: false,
            message: Some(sign_in_again_message(server)),
        };
        loop {
            match self.prompt.sign_in(&form) {
                SignInAnswer::SignedIn => {
                    self.log("signed in again");
                    return;
                }
                SignInAnswer::NotNow | SignInAnswer::Cancel => {
                    match self.prompt.blocked(&Blocked::SignInCancelled) {
                        BlockedAnswer::Retry => return,
                        BlockedAnswer::SignInAgain => {}
                        BlockedAnswer::TurnOff => {
                            self.turn_off();
                            return;
                        }
                    }
                }
            }
        }
    }

    fn answered(&self, answer: BlockedAnswer) {
        if answer == BlockedAnswer::TurnOff {
            self.turn_off();
        }
    }

    /// The player turned save sync off on a blocked screen: the sync config and sync credentials
    /// go (best effort, keeping any game-file sign-in), waiting flags are cleared, and "Not now"
    /// is remembered so the first-start offer does not come straight back. The loop then finds
    /// sync off and starts.
    fn turn_off(&self) {
        match self.connector.turn_off(self.store, self.creds) {
            Ok(()) => self.log("save sync turned off on this device"),
            Err(error) => {
                self.log(&format!("save sync turned off, not cleanly: {error}"));
            }
        }
        if self.store.remember_not_now().is_err() {
            self.log("Not now could not be remembered");
        }
    }

    fn opened(&self) -> Result<Opened> {
        let Some(config) = self.store.load_config()? else {
            return Ok(Opened::Off);
        };
        match self.connector.open(&config, self.creds) {
            Ok(opened) => {
                let (mirror, mirror_unauthenticated) = match self.store.load_mirror()? {
                    None => (None, false),
                    Some(mirror_cfg) => {
                        match self.connector.open_mirror(&config, &mirror_cfg, self.creds) {
                            Ok(sec) => (Some((mirror_cfg, Box::new(sec))), false),
                            Err(error)
                                if run::secondary_cred_unavailable(&error)
                                    || matches!(error, Error::Unreachable(_)) =>
                            {
                                (None, true)
                            }
                            Err(error) => return Err(error),
                        }
                    }
                };
                Ok(Opened::Sync {
                    config: Box::new(config),
                    opened: Box::new(opened),
                    mirror,
                    mirror_unauthenticated,
                })
            }
            Err(Error::NotSetUp | Error::AuthFailed | Error::ReauthNeeded(_)) => {
                Ok(Opened::NeedsSignIn {
                    server: config.server,
                    user: config.user,
                })
            }
            Err(error) => Err(error),
        }
    }

    fn log(&self, line: &str) {
        (self.log)(&format!("session: {line}"));
    }
}
