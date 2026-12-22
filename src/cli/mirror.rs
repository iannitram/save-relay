//! The `mirror` commands (X8, X12, ADR 0012, #776, #720): `save-relay mirror status` is the
//! second-cloud status display, `save-relay mirror sync` catches up a second cloud that is behind,
//! `save-relay mirror verify` checks that both clouds hold identical bytes, and `save-relay mirror
//! copy` copies missing files from one cloud to the other with optional `--dry-run` and read-back
//! verification while removing or replacing nothing. Normal sync and read commands in `cli.rs`
//! open an optional second cloud via `with_optional_mirror`.

use super::{outcome, Context, Outcome};
use crate::error::{Error, Result};
use crate::layout::Layout;
use crate::local::{Config, MirrorConfig};
use crate::manifest::Manifest;
use crate::mirror::reconcile::reconcile_game_with_store;
use crate::mirror::run::{self, Ctx, Mirrored, Pair};
use crate::mirror::tree::{copy_tree, verify_tree, CopyOptions};
use crate::mirror::{compare, Side, Verdict, Which};
use crate::platform::AppDirs;
use crate::remote::Remote;
use crate::service::{self, Service};
use crate::state::ServerState;
use crate::sync::Game;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

/// The mirror's own summary in the `pull`/`push`/`checkpoint` envelope (`data.mirror`).
#[derive(Debug, Clone, Serialize)]
pub(super) struct MirrorSummary {
    /// "primary" or "secondary": the cloud the engine ran on.
    served_by: &'static str,
    /// The reconcile verdict: `empty`, `in_sync`, `seed`, `fast_forward` or `diverged`. A pull,
    /// or a push that never reached the clouds, is `in_sync`.
    verdict: &'static str,
    /// True when a cloud is behind and `save-relay mirror sync` should catch it up.
    pending: bool,
}

impl MirrorSummary {
    /// The summary of a mirrored command.
    pub(super) fn new(mirrored: &Mirrored) -> MirrorSummary {
        let served_by = match mirrored.served_by {
            Which::Primary => "primary",
            Which::Secondary => "secondary",
        };
        let verdict = match &mirrored.mirror {
            Some(report) => verdict_name(report.verdict),
            None => "in_sync",
        };
        MirrorSummary {
            served_by,
            verdict,
            pending: !mirrored.pending.is_empty(),
        }
    }

    /// Summary when `mirror.json` exists without a usable secondary credential (#776): the primary
    /// served the operation and the second cloud is behind until signed in and synced.
    pub(super) fn primary_pending() -> MirrorSummary {
        MirrorSummary {
            served_by: "primary",
            verdict: "in_sync",
            pending: true,
        }
    }

    /// The `Mirror:` line a mirrored `pull`/`push`/`checkpoint` prints, given the two clouds'
    /// display names.
    pub(super) fn line(&self, primary: &str, secondary: &str) -> String {
        if self.pending {
            // When the primary was unreachable the operation was served by the secondary, so it
            // is the primary that is behind, not the cloud that succeeded.
            let behind = if self.served_by == "secondary" {
                primary
            } else {
                secondary
            };
            format!("Mirror: {behind} is behind; run save-relay mirror sync.")
        } else {
            format!("Mirror: {primary} and {secondary} in sync.")
        }
    }
}

/// `data` of `pull`, `push` and `checkpoint`: the engine's `SyncReport`, flattened, plus `mirror`
/// when a second cloud is set up (the key is absent otherwise, so single-cloud output is
/// unchanged).
#[derive(Serialize)]
pub(super) struct MirroredSync<'a> {
    #[serde(flatten)]
    report: &'a crate::api::SyncReport,
    #[serde(skip_serializing_if = "Option::is_none")]
    mirror: Option<MirrorSummary>,
}

impl<'a> MirroredSync<'a> {
    /// The envelope data of a mirrored (or single-cloud) `pull`/`push`/`checkpoint`.
    pub(super) fn new(
        report: &'a crate::api::SyncReport,
        mirror: Option<MirrorSummary>,
    ) -> MirroredSync<'a> {
        MirroredSync { report, mirror }
    }
}

/// Envelope with a `data` payload and explicit top-level `ok`, used by `mirror verify` and `mirror
/// copy` when reporting mismatches (exit 1, `"ok": false` with structured `data`).
fn data_outcome<T: Serialize>(
    ok: bool,
    command: &str,
    data: &T,
    text: String,
    code: i32,
) -> Outcome {
    #[derive(Serialize)]
    struct DataEnvelope<'a, T> {
        ok: bool,
        command: &'a str,
        data: &'a T,
    }

    Outcome {
        json: serde_json::to_string(&DataEnvelope { ok, command, data })
            .expect("serializing mirror data envelope should not fail"),
        text,
        code,
    }
}

/// The `--json` name of a compare verdict (`mirror::Verdict`).
fn verdict_name(verdict: Verdict) -> &'static str {
    match verdict {
        Verdict::Empty => "empty",
        Verdict::InSync => "in_sync",
        Verdict::Seed { .. } => "seed",
        Verdict::FastForward { .. } => "fast_forward",
        Verdict::Diverged { .. } => "diverged",
    }
}

/// True when opening or using the second cloud failed due to missing or invalid credentials.
pub(super) fn secondary_cred_unavailable(error: &Error) -> bool {
    run::secondary_cred_unavailable(error)
}

/// The primary's config and the second cloud, or `Error::Usage` when no second cloud is set up.
fn mirror_configs(cx: &Context) -> Result<(Config, MirrorConfig)> {
    let config = cx.store.load_config()?.ok_or(Error::NotSetUp)?;
    let mirror = cx.store.load_mirror()?.ok_or_else(|| {
        Error::Usage(
            "no second cloud is set up: save-relay setup --service <gdrive|dropbox> --mirror"
                .to_string(),
        )
    })?;
    Ok((config, mirror))
}

/// The remote roots `mirror verify` and `mirror copy` inspect: the single `--root` when given, or
/// both the configured save root (`config.root`) and `"game-files"`.
fn roots_for(config: &Config, explicit: Option<&str>) -> Result<Vec<String>> {
    if let Some(root) = explicit {
        return Ok(vec![Layout::new(root)?.root().to_string()]);
    }
    let save_root = Layout::new(&config.root)?.root().to_string();
    if save_root == "game-files" {
        Ok(vec![save_root])
    } else {
        Ok(vec![save_root, "game-files".to_string()])
    }
}

/// Open both clouds and run `body` with them, each inside `storing_rotation` so a rotated refresh
/// token is stored at once (K8): the primary with `service::open_with`, the second with
/// `service::open_mirror`. Explicit `save-relay mirror` commands call this so missing secondary
/// credentials surface directly.
pub(super) fn with_mirror<T>(
    cx: &Context,
    config: &Config,
    mirror: &MirrorConfig,
    body: impl FnOnce(&dyn Remote, &dyn Remote) -> Result<T>,
) -> Result<T> {
    let primary = service::open_with(
        config,
        cx.creds,
        cx.net.transport.clone(),
        cx.net.clock,
        &cx.net.clients,
    )?;
    service::storing_rotation(primary.tokens.as_ref(), config, cx.creds, || {
        let secondary = service::open_mirror(
            config,
            mirror,
            cx.creds,
            cx.net.transport.clone(),
            cx.net.clock,
            &cx.net.clients,
        )?;
        let mirror_config = Config {
            format: crate::local::FORMAT,
            server: mirror.server.clone(),
            user: mirror.user.clone(),
            root: config.root.clone(),
            device: config.device.clone(),
        };
        service::storing_rotation(secondary.tokens.as_ref(), &mirror_config, cx.creds, || {
            body(&*primary.remote, &*secondary.remote)
        })
    })
}

/// Open the primary cloud (via `super::with_remote`) and, when `mirror` is `Some`, try to open the
/// second cloud inside its own `storing_rotation` (K8). If the second cloud has no usable stored
/// credential (`secondary_cred_unavailable`), degrades gracefully to `body(primary, None)` (#776).
pub(super) fn with_optional_mirror<T>(
    cx: &Context,
    config: &Config,
    mirror: Option<&MirrorConfig>,
    body: impl FnOnce(&dyn Remote, Option<&dyn Remote>) -> Result<T>,
) -> Result<T> {
    super::with_remote(config, cx, |primary| {
        let Some(mirror) = mirror else {
            return body(primary, None);
        };
        let secondary = match service::open_mirror(
            config,
            mirror,
            cx.creds,
            cx.net.transport.clone(),
            cx.net.clock,
            &cx.net.clients,
        ) {
            Ok(opened) => opened,
            Err(error) if secondary_cred_unavailable(&error) => return body(primary, None),
            Err(error) => return Err(error),
        };
        let mirror_config = Config {
            format: crate::local::FORMAT,
            server: mirror.server.clone(),
            user: mirror.user.clone(),
            root: config.root.clone(),
            device: config.device.clone(),
        };
        service::storing_rotation(secondary.tokens.as_ref(), &mirror_config, cx.creds, || {
            body(primary, Some(&*secondary.remote))
        })
    })
}

/// Read one cloud's `Side` for `game`: its `state.json` (`NotFound` means none) and the entry
/// names under `history/`. Read-only; nothing is written.
fn read_side(remote: &dyn Remote, layout: &Layout, game: &str) -> Result<Side> {
    let state = match remote.get(&layout.state_path(game)) {
        Ok((bytes, _)) => {
            let text = std::str::from_utf8(&bytes)
                .map_err(|error| Error::StateInvalid(error.to_string()))?;
            Some(ServerState::from_json(text)?)
        }
        Err(Error::NotFound(_)) => None,
        Err(error) => return Err(error),
    };
    let entries = match remote.list(&layout.history_dir(game)) {
        Ok(entries) => entries
            .into_iter()
            .filter(|entry| entry.is_dir)
            .map(|entry| entry.name)
            .collect::<BTreeSet<_>>(),
        Err(Error::NotFound(_)) => BTreeSet::new(),
        Err(error) => return Err(error),
    };
    Ok(Side { state, entries })
}

/// `read_side` with the cloud's name in an unreachable error.
fn read_cloud(remote: &dyn Remote, layout: &Layout, game: &str, which: &str) -> Result<Side> {
    read_side(remote, layout, game).map_err(|error| match error {
        Error::Unreachable(message) => Error::Unreachable(format!("{which}: {message}")),
        other => other,
    })
}

/// One game's verdict in `mirror status`.
#[derive(Serialize)]
struct GameVerdict {
    game: String,
    verdict: &'static str,
}

/// `data` of `mirror status`.
#[derive(Serialize)]
struct StatusData {
    primary: String,
    secondary: String,
    games: Vec<GameVerdict>,
    pending: Vec<String>,
    secondary_unreachable: bool,
}

/// `data` of `mirror sync`.
#[derive(Serialize)]
struct SyncData {
    synced: Vec<String>,
    pending: Vec<String>,
    /// Games that could not be reconciled; absent when there are none (#861).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    failed: Vec<FailedGame>,
}

/// One game `mirror sync` could not reconcile.
#[derive(Serialize)]
struct FailedGame {
    game: String,
    code: &'static str,
    message: String,
}

/// `data` of `mirror verify` (X12, #720).
#[derive(Serialize)]
struct VerifyData {
    ok: bool,
    files: u64,
    bytes: u64,
    only_primary: Vec<String>,
    only_secondary: Vec<String>,
    differ: Vec<String>,
}

/// `data` of `mirror copy` (X12, #720).
#[derive(Serialize)]
struct CopyData {
    planned: Vec<String>,
    copied: Vec<String>,
    same: Vec<String>,
    kept_different: Vec<String>,
    bytes: u64,
    verified: bool,
}

/// `save-relay mirror status`: for each game this machine knows, what the two clouds hold and the
/// verdict `mirror::compare` gives, plus the games whose second cloud is behind. Read-only.
pub(super) fn status(cx: &Context) -> Result<Outcome> {
    let (config, mirror) = mirror_configs(cx)?;
    let primary = Service::from_server(&config.server)?;
    let secondary = Service::from_server(&mirror.server)?;
    let layout = Layout::new(&config.root)?;
    let pending = cx.store.mirror_pending()?;
    let games = cx.store.list_games()?;
    let mut rows = Vec::new();
    let mut secondary_unreachable = false;
    with_mirror(cx, &config, &mirror, |primary_remote, secondary_remote| {
        for game in &games {
            let primary_side = read_cloud(primary_remote, &layout, game, "primary")?;
            // A second cloud that cannot be reached is the state `mirror sync` repairs, not a
            // hard failure of the display: leave that game out of `games` and let `pending` name
            // it. The primary is the one that must be reachable.
            let secondary_side = match read_cloud(secondary_remote, &layout, game, "secondary") {
                Ok(side) => side,
                Err(Error::Unreachable(_)) => {
                    secondary_unreachable = true;
                    continue;
                }
                Err(error) => return Err(error),
            };
            rows.push(GameVerdict {
                game: game.clone(),
                verdict: verdict_name(compare(&primary_side, &secondary_side)),
            });
        }
        Ok(())
    })?;
    let data = StatusData {
        primary: primary.key().to_string(),
        secondary: secondary.key().to_string(),
        games: rows,
        pending,
        secondary_unreachable,
    };
    let text = status_text(&data);
    Ok(outcome("mirror", &data, text, 0))
}

/// `save-relay mirror sync [<game>]`: retry the games known to be behind, then reconcile the named
/// game, or every game this machine knows. `synced` names the games that were left level. A game
/// that fails does not stop the others: it stays pending, and the command answers `ok: false`
/// with the first failure's code and exit code, every failure in the message and in `failed`
/// (#861). A credential error is the cloud's, not the game's, and ends the run.
pub(super) fn sync(game: Option<String>, cx: &Context) -> Result<Outcome> {
    let (config, mirror) = mirror_configs(cx)?;
    let layout = Layout::new(&config.root)?;
    let scratch = scratch_dir(cx);
    std::fs::create_dir_all(&scratch)?;
    let mut synced = Vec::new();
    let mut failed: Vec<(String, Error)> = Vec::new();
    with_mirror(cx, &config, &mirror, |primary, secondary| {
        let pair = Pair { primary, secondary };
        let placeholder = placeholder_game();
        let mark_ctx = Ctx {
            layout: &layout,
            device: &config.device,
            now: cx.now,
            game: &placeholder,
            store: cx.store,
            scratch: &scratch,
        };
        let was_pending = cx.store.mirror_pending()?;
        let mut targets = was_pending.clone();
        let requested = match &game {
            Some(id) => vec![id.clone()],
            None => cx.store.list_games()?,
        };
        for id in requested {
            if !targets.contains(&id) {
                targets.push(id);
            }
        }
        for id in targets {
            match reconcile_game_with_store(
                primary,
                secondary,
                &layout,
                &id,
                &scratch,
                Some(cx.store),
            ) {
                Ok(report) => {
                    cx.store.clear_mirror_pending(&id)?;
                    run::remove_stale_mark_both(&pair, &mark_ctx, &id);
                    if was_pending.contains(&id)
                        || !report.state_written.is_empty()
                        || !report.copied_entries.is_empty()
                    {
                        synced.push(id);
                    }
                }
                Err(Error::Unreachable(_)) => {
                    cx.store.mark_mirror_pending(&id)?;
                }
                Err(error) if secondary_cred_unavailable(&error) => return Err(error),
                Err(error) => {
                    cx.store.mark_mirror_pending(&id)?;
                    failed.push((id, error));
                }
            }
        }
        Ok(())
    })?;
    let pending = cx.store.mirror_pending()?;
    let data = SyncData {
        synced,
        pending,
        failed: failed
            .iter()
            .map(|(game, error)| FailedGame {
                game: game.clone(),
                code: error.code(),
                message: error.to_string(),
            })
            .collect(),
    };
    let text = sync_text(&data);
    Ok(match failed.first() {
        None => outcome("mirror", &data, text, 0),
        Some((_, first)) => failed_sync(&data, first, text),
    })
}

/// The `mirror sync` answer when a game failed: the data of the games that were tried, and the
/// `error` every `ok: false` envelope carries.
fn failed_sync(data: &SyncData, first: &Error, text: String) -> Outcome {
    let message = data
        .failed
        .iter()
        .map(|f| format!("Could not sync {}: {}.", f.game, f.message))
        .collect::<Vec<_>>()
        .join(" ");
    let json = serde_json::json!({
        "ok": false,
        "command": "mirror",
        "data": data,
        "error": { "code": first.code(), "message": message },
    });
    Outcome {
        json: json.to_string(),
        text: format!("{text} {message}").trim_start().to_string(),
        code: crate::api::exit_code(first),
    }
}

/// `save-relay mirror verify [--root <folder>]`: compare every file under `--root` (or both the
/// configured save root and `"game-files"`) across both clouds byte for byte (X12, #720).
pub(super) fn verify(explicit_root: Option<&str>, cx: &Context) -> Result<Outcome> {
    let (config, mirror) = mirror_configs(cx)?;
    let roots = roots_for(&config, explicit_root)?;
    let mut files = 0u64;
    let mut bytes = 0u64;
    let mut only_primary = Vec::new();
    let mut only_secondary = Vec::new();
    let mut differ = Vec::new();
    with_mirror(cx, &config, &mirror, |primary, secondary| {
        for root in &roots {
            let part = verify_tree(primary, secondary, root)?;
            files += part.files;
            bytes += part.bytes;
            only_primary.extend(part.only_primary);
            only_secondary.extend(part.only_secondary);
            differ.extend(part.differ);
        }
        Ok(())
    })?;
    only_primary.sort();
    only_secondary.sort();
    differ.sort();
    let ok = only_primary.is_empty() && only_secondary.is_empty() && differ.is_empty();
    let data = VerifyData {
        ok,
        files,
        bytes,
        only_primary,
        only_secondary,
        differ,
    };
    let text = verify_text(&data);
    let code = if ok { 0 } else { 1 };
    Ok(data_outcome(ok, "mirror", &data, text, code))
}

/// `save-relay mirror copy [--from primary|secondary] [--root <folder>] [--dry-run]`: copy files
/// absent on the target cloud, keeping any differing existing files untouched and verifying every
/// copied file by read-back SHA-256 (X12, #720).
pub(super) fn copy(
    from: Which,
    explicit_root: Option<&str>,
    dry_run: bool,
    cx: &Context,
) -> Result<Outcome> {
    let (config, mirror) = mirror_configs(cx)?;
    let roots = roots_for(&config, explicit_root)?;
    let scratch = scratch_dir(cx);
    if !dry_run {
        std::fs::create_dir_all(&scratch)?;
    }
    let opts = CopyOptions { dry_run };
    let mut planned = Vec::new();
    let mut copied = Vec::new();
    let mut same = Vec::new();
    let mut kept_different = Vec::new();
    let mut bytes = 0u64;
    let mut verified = !dry_run;
    with_mirror(cx, &config, &mirror, |primary, secondary| {
        let (from_remote, to_remote) = match from {
            Which::Primary => (primary, secondary),
            Which::Secondary => (secondary, primary),
        };
        let mut noop_progress = |_: &str| {};
        for root in &roots {
            let part = copy_tree(
                from_remote,
                to_remote,
                root,
                &opts,
                &scratch,
                &mut noop_progress,
            )?;
            planned.extend(part.planned);
            copied.extend(part.copied);
            same.extend(part.same);
            kept_different.extend(part.kept_different);
            bytes += part.bytes;
            verified = verified && part.verified;
        }
        Ok(())
    })?;
    planned.sort();
    copied.sort();
    same.sort();
    kept_different.sort();
    let data = CopyData {
        planned,
        copied,
        same,
        kept_different,
        bytes,
        verified,
    };
    let ok = if dry_run {
        true
    } else {
        data.verified && data.kept_different.is_empty()
    };
    let text = copy_text(&data, dry_run);
    let code = if ok { 0 } else { 1 };
    Ok(data_outcome(ok, "mirror", &data, text, code))
}

/// The folder the mirror stages files in while it copies an entry: `<data>/mirror-scratch`.
pub(super) fn scratch_dir(cx: &Context) -> PathBuf {
    AppDirs::from_vars(cx.vars).data.join("mirror-scratch")
}

/// A stand-in `Game` for `retry_pending`, which does not read `Ctx::game`.
fn placeholder_game() -> Game {
    Game {
        manifest: Manifest {
            format: 1,
            id: "mirror".to_string(),
            name: "mirror".to_string(),
            saves: BTreeMap::new(),
            saves_from: Some(crate::manifest::SAVES_FROM_LAUNCHER.to_string()),
            include: Vec::new(),
            exclude: Vec::new(),
            strict_scope: false,
        },
        saves_dir: PathBuf::new(),
    }
}

/// The few lines `mirror status` prints.
fn status_text(data: &StatusData) -> String {
    let mut lines = vec![
        format!("Primary: {}", data.primary),
        format!("Second: {}", data.secondary),
    ];
    if data.games.is_empty() {
        if data.secondary_unreachable {
            lines.push(format!(
                "The second cloud ({}) could not be reached.",
                data.secondary
            ));
        } else {
            lines.push("No games on this machine yet.".to_string());
        }
    } else {
        for row in &data.games {
            lines.push(format!("{}: {}", row.game, row.verdict.replace('_', " ")));
        }
    }
    if data.pending.is_empty() {
        lines.push("Both clouds are in step.".to_string());
    } else {
        lines.push(format!(
            "Still behind: {}. Run `save-relay mirror sync`.",
            data.pending.join(", ")
        ));
    }
    lines.join("\n")
}

/// The one line `mirror sync` prints.
fn sync_text(data: &SyncData) -> String {
    let mut line = if data.synced.is_empty() {
        if data.pending.is_empty() {
            "The two clouds were already in step.".to_string()
        } else {
            // Nothing was caught up and something is still behind (a cloud was unreachable):
            // do not claim the clouds were in step.
            String::new()
        }
    } else {
        format!("Caught up {}.", data.synced.join(", "))
    };
    if !data.pending.is_empty() {
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(&format!(
            "Still behind: {}. Run `save-relay mirror sync` again.",
            data.pending.join(", ")
        ));
    }
    line
}

/// Text form of `mirror verify`.
fn verify_text(data: &VerifyData) -> String {
    if data.ok {
        return format!(
            "Verified {} file(s) ({} bytes): both clouds hold the same bytes.",
            data.files, data.bytes
        );
    }
    let mut lines = Vec::new();
    for path in &data.only_primary {
        lines.push(format!("only on primary: {path}"));
    }
    for path in &data.only_secondary {
        lines.push(format!("only on second: {path}"));
    }
    for path in &data.differ {
        lines.push(format!("differ: {path}"));
    }
    lines.push(format!(
        "Mismatch: {} matching file(s) ({} bytes), {} only on primary, {} only on second, {} different.",
        data.files,
        data.bytes,
        data.only_primary.len(),
        data.only_secondary.len(),
        data.differ.len()
    ));
    lines.join("\n")
}

/// Text form of `mirror copy`: one line per file, then a summary.
fn copy_text(data: &CopyData, dry_run: bool) -> String {
    let mut lines = Vec::new();
    if dry_run {
        for path in &data.planned {
            lines.push(format!("plan: {path}"));
        }
    } else {
        for path in &data.copied {
            lines.push(format!("copied: {path}"));
        }
    }
    for path in &data.kept_different {
        lines.push(format!("kept different: {path}"));
    }
    if dry_run {
        lines.push(format!(
            "Dry run: {} to copy, {} already identical, {} kept different.",
            data.planned.len(),
            data.same.len(),
            data.kept_different.len()
        ));
    } else {
        lines.push(format!(
            "Copied {} file(s) ({} bytes), {} already identical, {} kept different; verified: {}.",
            data.copied.len(),
            data.bytes,
            data.same.len(),
            data.kept_different.len(),
            if data.verified { "yes" } else { "no" }
        ));
    }
    lines.join("\n")
}
