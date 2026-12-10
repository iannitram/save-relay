// SPDX-License-Identifier: MIT
// Adapted from iannitram/ACNH-Universal at d088071a0c69674ad3d38ca55c1cb2a9a44c6b2e
// (crates/cli/src/hub.rs, MIT; see NOTICE): the `hub publish` command over the shared hub store.
// Changes here: save-relay's `hub::publish::publish` and `hub::discover`, two sub-commands and
// their envelopes; no SpeedFix/config block.
//! `save-relay hub publish` (#500): offer a prepared folder from this build computer on its hub.
//! The store is `<data>/save-relay/hub/<app-id>/<os>/<build>/`; the envelope never names an
//! absolute local path. `save-relay hub find` (#509): list the hubs on the home network that
//! serve one app, over `hub::discover`.

use super::{outcome, Context, Outcome};
use crate::api::{HubFindData, HubFound};
use crate::error::{Error, Result};
use crate::gamefiles::{manifest, HostOs};
use crate::hub::{discover, publish};
use crate::platform::AppDirs;
use serde::Serialize;
use std::io::Write;
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HubCommand {
    /// `hub find --app <id> [--wait-ms <n>] [--os <os>]`
    Find {
        app_id: String,
        wait_ms: u64,
        os: Option<HostOs>,
    },
    /// `hub publish --app <id> --os <os> --from <folder> [--build-id <id>]`
    Publish {
        app_id: String,
        os: HostOs,
        from: PathBuf,
        build_id: Option<String>,
    },
}

impl HubCommand {
    /// The envelope's command name.
    pub fn name(&self) -> &'static str {
        match self {
            HubCommand::Find { .. } => "hub-find",
            HubCommand::Publish { .. } => "hub-publish",
        }
    }
}

/// The envelope name for arguments that did not parse: `hub-find` when the second word is
/// `find`, `hub-publish` when it is `publish`, else `hub`.
pub(super) fn guess_name(args: &[String]) -> String {
    let mut words = args.iter().filter(|a| a.as_str() != "--json");
    words.next();
    match words.next().map(String::as_str) {
        Some("find") => "hub-find".to_string(),
        Some("publish") => "hub-publish".to_string(),
        _ => "hub".to_string(),
    }
}

/// Parse the words after `hub`.
pub(super) fn parse(args: &[&str]) -> Result<HubCommand> {
    let Some((sub, rest)) = args.split_first() else {
        return Err(Error::Usage("hub needs find or publish".into()));
    };
    match *sub {
        "find" => {
            let flags = super::split(rest, &["--app", "--wait-ms", "--os"], &[])?;
            super::require(&flags.positionals, 0, &[])?;
            let app_id = match flags.flag("--app") {
                Some(text) => text,
                None => return super::missing("--app"),
            };
            manifest::check_app_id(app_id).map_err(|e| Error::Usage(format!("--app: {e}")))?;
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
                app_id: app_id.to_string(),
                wait_ms,
                os,
            })
        }
        "publish" => {
            let flags = super::split(rest, &["--app", "--os", "--from", "--build-id"], &[])?;
            super::require(&flags.positionals, 0, &[])?;
            let app_id = match flags.flag("--app") {
                Some(text) => text,
                None => return super::missing("--app"),
            };
            manifest::check_app_id(app_id).map_err(|e| Error::Usage(format!("--app: {e}")))?;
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
                app_id: app_id.to_string(),
                os,
                from,
                build_id,
            })
        }
        other => Err(Error::Usage(format!(
            "unknown hub command '{other}': use find or publish"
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

/// Run one `hub` command.
pub(super) fn execute(
    command: &HubCommand,
    _json: bool,
    _stdout: &mut dyn Write,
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
