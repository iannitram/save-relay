//! What is published for one operating system (#733): the call an install screen lists from.
//! An app counts when `game-files/<app-id>/<os>/manifest.json` exists on a cloud. The flat
//! layout of 1.0.0-rc.3 (`game-files/<app-id>/manifest.json`) names no operating system, so it
//! is not listed, although the engine still reads it for a host that knows the app id. Only
//! names are read: no manifest is fetched, nothing is cached and nothing is written.

use crate::error::{Class, Error, Result};
use crate::gamefiles::{manifest, remote_root, HostOs};
use crate::remote::{Remote, RemoteEntry};
use serde::Serialize;
use std::collections::BTreeMap;

/// One published app and the clouds it is on, in the order the clouds were given.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PublishedGame {
    pub app_id: String,
    pub clouds: Vec<String>,
}

/// The sorted union of every cloud that answered, and the clouds that did not, by reason.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Published {
    pub games: Vec<PublishedGame>,
    /// Clouds that do not answer for now (`Class::Retryable`: offline, rate limited, a 5xx).
    pub unreachable: Vec<String>,
    /// Clouds that refused the sign-in (`Class::ReauthNeeded`).
    pub reauth_needed: Vec<String>,
}

/// The apps published for `os` on `clouds`, each given with the name to report it by. As an
/// install does (`gamefiles::mirror`), the list goes on without a cloud that is down or wants a
/// new sign-in; that cloud is named in the answer. When no cloud answers it is an error: the
/// rejected sign-in if there is one, since only the player can mend that, else the first
/// failure. Any other failure is returned as it is.
pub fn published(clouds: &[(&str, &dyn Remote)], os: HostOs) -> Result<Published> {
    let mut games: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let (mut unreachable, mut reauth_needed) = (Vec::new(), Vec::new());
    let (mut first_down, mut first_rejected) = (None, None);
    for (name, remote) in clouds {
        match apps_on(*remote, os) {
            Ok(apps) => {
                for app in apps {
                    games.entry(app).or_default().push((*name).to_string());
                }
            }
            Err(error) => match error.class() {
                Class::Retryable => {
                    unreachable.push((*name).to_string());
                    first_down.get_or_insert(error);
                }
                Class::ReauthNeeded => {
                    reauth_needed.push((*name).to_string());
                    first_rejected.get_or_insert(error);
                }
                _ => return Err(error),
            },
        }
    }
    match first_rejected.or(first_down) {
        Some(error) if unreachable.len() + reauth_needed.len() == clouds.len() => Err(error),
        _ => Ok(Published {
            games: games
                .into_iter()
                .map(|(app_id, clouds)| PublishedGame { app_id, clouds })
                .collect(),
            unreachable,
            reauth_needed,
        }),
    }
}

/// A folder's entries; a folder that is not there has none.
fn entries(remote: &dyn Remote, dir: &str) -> Result<Vec<RemoteEntry>> {
    match remote.list(dir) {
        Err(Error::NotFound(_)) => Ok(Vec::new()),
        other => other,
    }
}

fn apps_on(remote: &dyn Remote, os: HostOs) -> Result<Vec<String>> {
    let mut apps = Vec::new();
    for app in entries(remote, "game-files")? {
        if !app.is_dir || manifest::check_app_id(&app.name).is_err() {
            continue;
        }
        if entries(remote, &remote_root(&app.name, os))?
            .iter()
            .any(|entry| !entry.is_dir && entry.name == "manifest.json")
        {
            apps.push(app.name);
        }
    }
    Ok(apps)
}
