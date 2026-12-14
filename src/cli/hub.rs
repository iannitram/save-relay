// SPDX-License-Identifier: MIT
// Adapted from iannitram/ACNH-Universal at d088071a0c69674ad3d38ca55c1cb2a9a44c6b2e
// (crates/cli/src/hub.rs, MIT; see NOTICE): the `hub publish`, `hub pair`, `hub peers` and
// `hub forget` commands over the shared hub store. Changes here: save-relay's
// `hub::publish::publish`, `hub::discover`, `hub::pair_hub` and `hub::peers` (keys in
// `CredentialStore`, names in `<hub>/<app-id>/peers.json`, remembered hub in `hub.json`), five
// sub-commands and their envelopes; no SpeedFix/config block.
//! `save-relay hub publish` (#500): offer a prepared folder from this build computer on its hub.
//! The store is `<data>/save-relay/hub/<app-id>/<os>/<build>/`; the envelope never names an
//! absolute local path. `save-relay hub find` (#509): list the hubs on the home network that
//! serve one app, over `hub::discover`. `save-relay hub peers` and `hub forget` (#516): list and
//! remove paired devices for one app (names only, never a pairing key). `save-relay hub pair`
//! (#520): pair this device with a home-network hub by six-digit numeric comparison and remember
//! the hub in `hub.json`. `save-relay hub pull` (#524): pull the published game files for this
//! device's OS from a paired home-network hub into `--dest` staged under `--state`.

use super::game_files::EXIT_CANCELLED;
use super::{outcome, Context, Outcome};
use crate::api::{
    HubFindData, HubForgetData, HubFound, HubPairData, HubPairPromptData, HubPairedData,
    HubPeerEntry, HubPeersData, HubPullData,
};
use crate::error::{Error, Result};
use crate::gamefiles::{manifest, HostOs, State};
use crate::hub::{
    discover, is_home_network, name_ok, pair_hub, peers, publish, pull_hub, FilesWire, HubPeers,
    PairWire, PullOptions, RouteWire,
};
use crate::platform::AppDirs;
use serde::Serialize;
use std::io::{Read, Write};
use std::net::SocketAddr;
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HubCommand {
    /// `hub find --app <id> [--wait-ms <n>] [--os <os>]`
    Find {
        app_id: String,
        wait_ms: u64,
        os: Option<HostOs>,
    },
    /// `hub pair --app <id> --address <ip:port> --hub <name>`
    Pair {
        app_id: String,
        address: SocketAddr,
        hub: String,
    },
    /// `hub paired --app <id> [--wait-ms <n>]`
    Paired { app_id: String, wait_ms: u64 },
    /// `hub peers --app <id>`
    Peers { app_id: String },
    /// `hub forget --app <id> <name>`
    Forget { app_id: String, name: String },
    /// `hub publish --app <id> --os <os> --from <folder> [--build-id <id>]`
    Publish {
        app_id: String,
        os: HostOs,
        from: PathBuf,
        build_id: Option<String>,
    },
    /// `hub pull --app <id> [--address <ip:port>] [--wait-ms <n>] --dest <dir> --state <dir>`
    Pull {
        app_id: String,
        address: Option<SocketAddr>,
        wait_ms: u64,
        dest: PathBuf,
        state: PathBuf,
    },
}

impl HubCommand {
    /// The envelope's command name.
    pub fn name(&self) -> &'static str {
        match self {
            HubCommand::Find { .. } => "hub-find",
            HubCommand::Pair { .. } => "hub-pair",
            HubCommand::Paired { .. } => "hub-paired",
            HubCommand::Peers { .. } => "hub-peers",
            HubCommand::Forget { .. } => "hub-forget",
            HubCommand::Publish { .. } => "hub-publish",
            HubCommand::Pull { .. } => "hub-pull",
        }
    }
}

/// The envelope name for arguments that did not parse: `hub-<sub>` when the second word is a
/// known sub-command, else `hub`.
pub(super) fn guess_name(args: &[String]) -> String {
    let mut words = args.iter().filter(|a| a.as_str() != "--json");
    words.next();
    match words.next().map(String::as_str) {
        Some("find") => "hub-find".to_string(),
        Some("pair") => "hub-pair".to_string(),
        Some("paired") => "hub-paired".to_string(),
        Some("peers") => "hub-peers".to_string(),
        Some("forget") => "hub-forget".to_string(),
        Some("publish") => "hub-publish".to_string(),
        Some("pull") => "hub-pull".to_string(),
        _ => "hub".to_string(),
    }
}

fn check_app_flag(flags: &super::Flags<'_>) -> Result<String> {
    let app_id = match flags.flag("--app") {
        Some(text) => text,
        None => return super::missing("--app"),
    };
    manifest::check_app_id(app_id).map_err(|e| Error::Usage(format!("--app: {e}")))?;
    Ok(app_id.to_string())
}

fn check_peer_name(label: &str, name: &str) -> Result<String> {
    if !name_ok(name)
        || name.contains('/')
        || name.contains('\\')
        || name.contains("..")
        || name.contains('\0')
    {
        return Err(Error::Usage(format!(
            "{label} must be 1-128 UTF-8 bytes with no control characters, '/', '\\' or '..'"
        )));
    }
    Ok(name.to_string())
}

fn check_hub_address(text: &str) -> Result<SocketAddr> {
    let address = text.parse::<SocketAddr>().map_err(|_| {
        Error::Usage(format!(
            "--address must be an <ip:port> socket address (got '{text}')"
        ))
    })?;
    if address.port() == 0 {
        return Err(Error::Usage(
            "--address port must be from 1 to 65535 (got 0)".into(),
        ));
    }
    if !is_home_network(address.ip()) {
        return Err(Error::Usage(format!(
            "--address {} is outside the home network",
            address.ip()
        )));
    }
    Ok(address)
}

/// Require non-empty, NUL-free folder flag `name` (such as `--dest` or `--state`) and return it as a `PathBuf`.
fn check_folder_flag(flags: &super::Flags<'_>, name: &str) -> Result<PathBuf> {
    match flags.flag(name) {
        None => super::missing(name),
        Some("") => Err(Error::Usage(format!("{name} must not be empty"))),
        Some(path) if path.contains('\0') => {
            Err(Error::Usage(format!("{name} must not contain NUL")))
        }
        Some(path) => Ok(PathBuf::from(path)),
    }
}

/// Parse the words after `hub`.
pub(super) fn parse(args: &[&str]) -> Result<HubCommand> {
    let Some((sub, rest)) = args.split_first() else {
        return Err(Error::Usage(
            "hub needs find, pair, paired, peers, forget, publish or pull".into(),
        ));
    };
    match *sub {
        "find" => {
            let flags = super::split(rest, &["--app", "--wait-ms", "--os"], &[])?;
            super::require(&flags.positionals, 0, &[])?;
            let app_id = check_app_flag(&flags)?;
            let wait_ms = match flags.flag("--wait-ms") {
                Some(text) => match text.parse::<u64>() {
                    Ok(number) => number,
                    Err(_) => {
                        return Err(Error::Usage(format!(
                            "--wait-ms must be a whole number of milliseconds (got '{text}')"
                        )));
                    }
                },
                None => DEFAULT_WAIT_MS,
            };
            let os = match flags.flag("--os") {
                Some(text) => Some(HostOs::from_token(text).ok_or_else(|| {
                    Error::Usage(format!(
                        "--os must be android, ios, linux, macos, windows or 3ds (got '{text}')"
                    ))
                })?),
                None => None,
            };
            Ok(HubCommand::Find {
                app_id,
                wait_ms,
                os,
            })
        }
        "pair" => {
            let flags = super::split(rest, &["--app", "--address", "--hub"], &[])?;
            super::require(&flags.positionals, 0, &[])?;
            let app_id = check_app_flag(&flags)?;
            let address = match flags.flag("--address") {
                Some(text) => check_hub_address(text)?,
                None => return super::missing("--address"),
            };
            let hub = match flags.flag("--hub") {
                Some(text) => check_peer_name("--hub", text)?,
                None => return super::missing("--hub"),
            };
            Ok(HubCommand::Pair {
                app_id,
                address,
                hub,
            })
        }
        "paired" => {
            let flags = super::split(rest, &["--app", "--wait-ms"], &[])?;
            super::require(&flags.positionals, 0, &[])?;
            let app_id = check_app_flag(&flags)?;
            let wait_ms = match flags.flag("--wait-ms") {
                Some(text) => text.parse::<u64>().map_err(|_| {
                    Error::Usage(format!(
                        "--wait-ms must be a whole number of milliseconds (got '{text}')"
                    ))
                })?,
                None => DEFAULT_WAIT_MS,
            };
            Ok(HubCommand::Paired { app_id, wait_ms })
        }
        "peers" => {
            let flags = super::split(rest, &["--app"], &[])?;
            super::require(&flags.positionals, 0, &[])?;
            let app_id = check_app_flag(&flags)?;
            Ok(HubCommand::Peers { app_id })
        }
        "forget" => {
            let flags = super::split(rest, &["--app"], &[])?;
            let app_id = check_app_flag(&flags)?;
            super::require(&flags.positionals, 1, &["<name>"])?;
            let name = check_peer_name("<name>", flags.positionals[0])?;
            Ok(HubCommand::Forget { app_id, name })
        }
        "publish" => {
            let flags = super::split(rest, &["--app", "--os", "--from", "--build-id"], &[])?;
            super::require(&flags.positionals, 0, &[])?;
            let app_id = check_app_flag(&flags)?;
            let os = match flags.flag("--os") {
                Some(text) => HostOs::from_token(text).ok_or_else(|| {
                    Error::Usage(format!(
                        "--os must be android, ios, linux, macos, windows or 3ds (got '{text}')"
                    ))
                })?,
                None => return super::missing("--os"),
            };
            let from = match flags.flag("--from") {
                None => return super::missing("--from"),
                Some("") => return Err(Error::Usage("--from must not be empty".into())),
                Some(path) if path.contains('\0') => {
                    return Err(Error::Usage("--from must not contain NUL".into()));
                }
                Some(path) => PathBuf::from(path),
            };
            let build_id = flags.flag("--build-id").map(str::to_owned);
            if let Err(Error::ManifestInvalid(msg)) = manifest::check_label("--build-id", &build_id)
            {
                return Err(Error::Usage(msg));
            }
            Ok(HubCommand::Publish {
                app_id,
                os,
                from,
                build_id,
            })
        }
        "pull" => {
            let flags = super::split(
                rest,
                &["--app", "--address", "--wait-ms", "--dest", "--state"],
                &[],
            )?;
            super::require(&flags.positionals, 0, &[])?;
            let app_id = check_app_flag(&flags)?;
            let address = match flags.flag("--address") {
                Some(text) => Some(check_hub_address(text)?),
                None => None,
            };
            let wait_ms = match flags.flag("--wait-ms") {
                Some(text) => text.parse::<u64>().map_err(|_| {
                    Error::Usage(format!(
                        "--wait-ms must be a whole number of milliseconds (got '{text}')"
                    ))
                })?,
                None => DEFAULT_WAIT_MS,
            };
            let dest = check_folder_flag(&flags, "--dest")?;
            let state = check_folder_flag(&flags, "--state")?;
            Ok(HubCommand::Pull {
                app_id,
                address,
                wait_ms,
                dest,
                state,
            })
        }
        other => Err(Error::Usage(format!(
            "unknown hub command '{other}': use find, pair, paired, peers, forget, publish or pull"
        ))),
    }
}

/// The `--wait-ms` `hub find` waits when it is not given (PM decision 2026-12-10).
const DEFAULT_WAIT_MS: u64 = 2000;

#[derive(Serialize)]
struct PublishData {
    app_id: String,
    os: String,
    build: String,
    files_total: u64,
    bytes_total: u64,
    pruned: Vec<String>,
    /// The app/OS folder relative to the hub folder, never an absolute local path.
    store: String,
}

#[derive(Serialize)]
struct PairChallengeEnvelope<'a> {
    ok: bool,
    command: &'static str,
    stage: &'static str,
    data: &'a HubPairPromptData,
}

fn app_hub_dir(cx: &Context, app_id: &str) -> PathBuf {
    AppDirs::from_vars(cx.vars).data.join("hub").join(app_id)
}

fn read_answer_line(stdin: &mut dyn Read) -> Result<Option<String>> {
    let mut bytes = Vec::with_capacity(64);
    let mut saw_any = false;
    let mut byte = [0u8; 1];
    loop {
        match stdin.read(&mut byte) {
            Ok(0) => {
                return if saw_any {
                    Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
                } else {
                    Ok(None)
                };
            }
            Ok(_) => {
                saw_any = true;
                if byte[0] == b'\n' {
                    return Ok(Some(String::from_utf8_lossy(&bytes).into_owned()));
                }
                if bytes.len() < 1024 {
                    bytes.push(byte[0]);
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => {
                return Err(Error::Io(format!("cannot read standard input: {error}")));
            }
        }
    }
}

/// Read a yes/no confirmation answer from `stdin` line by line (#520).
///
/// - Trimmed ASCII case-insensitive `"y"` or `"yes"` returns `Ok(true)`.
/// - Trimmed ASCII case-insensitive `"n"` or `"no"` returns `Ok(false)`.
/// - EOF (`0` bytes read) returns `Ok(false)` without blocking.
/// - Any other line writes a short prompt to `reprompt` (when given) and reads the next line.
pub fn ask_yes_no(stdin: &mut dyn Read, mut reprompt: Option<&mut dyn Write>) -> Result<bool> {
    while let Some(line) = read_answer_line(stdin)? {
        let trimmed = line.trim();
        if trimmed.eq_ignore_ascii_case("y") || trimmed.eq_ignore_ascii_case("yes") {
            return Ok(true);
        }
        if trimmed.eq_ignore_ascii_case("n") || trimmed.eq_ignore_ascii_case("no") {
            return Ok(false);
        }
        if let Some(out) = reprompt.as_deref_mut() {
            write!(out, "Please answer y or n: ")?;
            out.flush()?;
        }
    }
    Ok(false)
}

/// Run one `hub` command.
pub(super) fn execute(
    command: &HubCommand,
    json: bool,
    stdin: &mut dyn Read,
    stdout: &mut dyn Write,
    cx: &Context,
) -> Result<Outcome> {
    match command {
        HubCommand::Find {
            app_id,
            wait_ms,
            os,
        } => {
            let found = discover(app_id, *wait_ms)?;
            let hubs = found
                .iter()
                .filter(|hub| os.is_none_or(|os| hub.targets.contains(&os)))
                .map(|hub| HubFound {
                    hub: hub.hub.clone(),
                    addr: hub.addr.to_string(),
                    port: u64::from(hub.port),
                    targets: hub
                        .targets
                        .iter()
                        .map(|os| os.token().to_string())
                        .collect(),
                })
                .collect();
            let data = HubFindData { hubs };
            let text = if data.hubs.is_empty() {
                "no hubs found".to_string()
            } else {
                data.hubs
                    .iter()
                    .map(|hub| {
                        format!(
                            "{} {}:{} {}",
                            hub.hub,
                            hub.addr,
                            hub.port,
                            hub.targets.join(",")
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            Ok(outcome("hub-find", &data, text, 0))
        }
        HubCommand::Pair {
            app_id,
            address,
            hub,
        } => {
            let target = HostOs::current()
                .ok_or_else(|| Error::Hub("this platform cannot pair with a hub".into()))?;
            let raw_device = crate::platform::machine_name();
            let device = if name_ok(&raw_device) {
                raw_device
            } else {
                "device".to_string()
            };
            let app_dir = app_hub_dir(cx, app_id);
            let hub_peers = HubPeers {
                hub_dir: &app_dir,
                store: cx.creds,
                app: app_id,
            };
            let route_wire = RouteWire::for_app(app_id);
            let pair_wire = PairWire::for_app(app_id);
            let addr_text = address.to_string();

            pair_hub(
                *address,
                &route_wire,
                &pair_wire,
                &device,
                target,
                hub,
                &hub_peers,
                |digits| {
                    if json {
                        let prompt = HubPairPromptData {
                            app_id: app_id.clone(),
                            hub: hub.clone(),
                            address: addr_text.clone(),
                            digits: digits.to_string(),
                        };
                        let line = serde_json::to_string(&PairChallengeEnvelope {
                            ok: true,
                            command: "hub-pair",
                            stage: "confirm",
                            data: &prompt,
                        })
                        .expect("serializing hub-pair challenge envelope should not fail");
                        writeln!(stdout, "{line}")?;
                        stdout.flush()?;
                        ask_yes_no(stdin, None)
                    } else {
                        write!(
                            stdout,
                            "Check that hub '{hub}' shows code {digits}. Do the codes match? [y/n] "
                        )?;
                        stdout.flush()?;
                        ask_yes_no(stdin, Some(stdout))
                    }
                },
            )?;

            let data = HubPairData {
                app_id: app_id.clone(),
                hub: hub.clone(),
                address: addr_text.clone(),
            };
            let text = format!("{app_id}: paired with hub {hub} at {addr_text}.");
            Ok(outcome("hub-pair", &data, text, 0))
        }
        HubCommand::Paired { app_id, wait_ms } => {
            let target = HostOs::current()
                .filter(|os| *os != HostOs::Threeds)
                .ok_or_else(|| Error::Hub("this platform cannot choose a paired hub".into()))?;
            let app_dir = app_hub_dir(cx, app_id);
            let choice = peers::find_paired(&app_dir, cx.creds, app_id, target, *wait_ms)?;
            let addr_text = choice.hub_address.to_string();
            let text = format!("{app_id}: paired hub {} at {addr_text}.", choice.hub_name);
            let data = HubPairedData {
                app_id: app_id.clone(),
                hub_name: choice.hub_name,
                hub_address: addr_text,
                peers: choice.peers,
            };
            Ok(outcome("hub-paired", &data, text, 0))
        }
        HubCommand::Peers { app_id } => {
            let app_dir = app_hub_dir(cx, app_id);
            let names = peers::read_peers(&app_dir, cx.creds, app_id)?;
            let entries: Vec<HubPeerEntry> = names
                .into_iter()
                .map(|name| HubPeerEntry { name })
                .collect();
            let text = if entries.is_empty() {
                "no paired devices".to_string()
            } else {
                entries
                    .iter()
                    .map(|entry| entry.name.as_str())
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            let data = HubPeersData { peers: entries };
            Ok(outcome("hub-peers", &data, text, 0))
        }
        HubCommand::Forget { app_id, name } => {
            let app_dir = app_hub_dir(cx, app_id);
            if !peers::forget_peer(&app_dir, cx.creds, app_id, name)? {
                return Err(Error::Hub(format!("no paired device named '{name}'")));
            }
            let data = HubForgetData {
                app_id: app_id.clone(),
                forgotten: name.clone(),
            };
            let text = format!("{app_id}: forgot paired device {name}.");
            Ok(outcome("hub-forget", &data, text, 0))
        }
        HubCommand::Publish {
            app_id,
            os,
            from,
            build_id,
        } => {
            let dirs = AppDirs::from_vars(cx.vars);
            let hub_dir = dirs.data.join("hub");
            let published = publish::publish(&hub_dir, app_id, *os, from, build_id.as_deref())?;
            let store = format!("{}/{}", app_id, os.token());
            let data = PublishData {
                app_id: app_id.clone(),
                os: os.token().to_string(),
                build: published.build_name.clone(),
                files_total: published.files_total,
                bytes_total: published.bytes_total,
                pruned: published.pruned.clone(),
                store: store.clone(),
            };
            let text = format!(
                "{}: published build {} ({} files, {}) to {}.",
                app_id,
                published.build_name,
                published.files_total,
                bytes(published.bytes_total),
                store
            );
            Ok(outcome("hub-publish", &data, text, 0))
        }
        HubCommand::Pull {
            app_id,
            address,
            wait_ms,
            dest,
            state,
        } => {
            let target = HostOs::current()
                .filter(|os| *os != HostOs::Threeds)
                .ok_or_else(|| Error::Hub("this platform cannot pull from a hub".into()))?;
            let protected = super::game_files::refuse_overlaps(Some(dest), state, cx.store, cx)?;
            super::game_files::refuse_foreign_state(state)?;
            let raw_device = crate::platform::machine_name();
            let device = if name_ok(&raw_device) {
                raw_device
            } else {
                "device".to_string()
            };
            let app_dir = app_hub_dir(cx, app_id);
            let (resolved_addr, chosen_hub) = match address {
                Some(addr) => (*addr, None),
                None => {
                    let choice = peers::find_paired(&app_dir, cx.creds, app_id, target, *wait_ms)?;
                    (choice.hub_address, Some(choice.hub_name))
                }
            };
            let hub_peers = HubPeers {
                hub_dir: &app_dir,
                store: cx.creds,
                app: app_id,
            };
            let route_wire = RouteWire::for_app(app_id);
            let files_wire = FilesWire::for_app(app_id);
            let addr_text = resolved_addr.to_string();
            let interrupt = super::game_files::prepare_interrupt();
            let mut last_step: Option<u64> = None;
            let mut on_progress = |done: u64, total: u64| {
                if !json {
                    let step = done.saturating_mul(20).checked_div(total).unwrap_or(20);
                    if last_step != Some(step) || (done == total && last_step != Some(20)) {
                        last_step = Some(step);
                        let _ = writeln!(
                            std::io::stderr(),
                            "{app_id}: {} of {}",
                            bytes(done),
                            bytes(total)
                        );
                    }
                }
            };
            let mut pull_opts = PullOptions::new(interrupt, &mut on_progress);
            pull_opts.engine.protected = protected;
            let (hub_name, outcome_pull) = pull_hub(
                resolved_addr,
                &route_wire,
                &files_wire,
                &device,
                target,
                chosen_hub.as_deref(),
                &hub_peers,
                dest,
                state,
                &mut pull_opts,
            )?;
            let report = outcome_pull.into_report();
            let (state_str, text, code) = match report.progress.state {
                State::Cancelled => (
                    "cancelled",
                    format!(
                        "Stopped at {} of {} files ({} of {}). Run the same command again to continue.",
                        report.progress.files_done,
                        report.progress.files_total,
                        bytes(report.progress.bytes_done),
                        bytes(report.progress.bytes_total),
                    ),
                    EXIT_CANCELLED,
                ),
                _ => (
                    "complete",
                    format!(
                        "{app_id}: pulled {} files ({} fetched now, {} already there, {}) from hub {hub_name} at {addr_text}.",
                        report.progress.files_total,
                        report.downloaded_files,
                        report.skipped_files,
                        bytes(report.bytes_fetched),
                    ),
                    0,
                ),
            };
            let data = HubPullData {
                app_id: app_id.clone(),
                hub: hub_name,
                address: addr_text,
                state: state_str.to_string(),
                build_id: report.build_id,
                files_done: report.progress.files_done,
                files_total: report.progress.files_total,
                bytes_done: report.progress.bytes_done,
                bytes_total: report.progress.bytes_total,
                downloaded_files: report.downloaded_files,
                skipped_files: report.skipped_files,
                bytes_fetched: report.bytes_fetched,
            };
            Ok(outcome("hub-pull", &data, text, code))
        }
    }
}

/// `1.5 MiB` style, for people.
fn bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = n as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{n} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}
