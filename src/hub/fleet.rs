// SPDX-License-Identifier: MIT
//! Fleet reports (#530): what each paired device last told the hub about itself, and whether
//! the device that made the latest save runs another version or build than this one.
//!
//! The hub keeps one line per device in `<app hub folder>/fleet` (`0600` on Unix), written in
//! one atomic step under a lock file. A file that does not parse, or is too large, is refused
//! without echoing any of it and is left as it was. The report travels as the `Report`
//! operation of [`service`](super::service), over a sealed channel.

use super::peers::{create_private_dir, same_peer, write_private};
use super::service::name_ok;
use crate::error::{Error, Result};
use crate::gamefiles::{manifest, HostOs};
use crate::layout::{device_slug, Layout};
use crate::remote::Remote;
use crate::state::ServerState;
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;
use std::time::Duration;

/// The fleet file's name in the app's hub folder.
pub const FLEET_FILE: &str = "fleet";

/// The most devices the fleet file holds.
pub const MAX_RECORDS: usize = 64;

/// A larger fleet file is refused.
pub const MAX_FLEET_BYTES: usize = 64 * 1024;

/// A longer record line is refused (the longest fields add up to less).
pub const MAX_LINE_BYTES: usize = 512;

/// The lock file's name (`<app hub folder>/locks/fleet.lock`) and how long a writer waits.
const LOCK_NAME: &str = "fleet";
const LOCK_WAIT: Duration = Duration::from_secs(5);

/// What one device told the hub about itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceRecord {
    /// The device's paired name.
    pub device: String,
    /// The system it runs.
    pub os: HostOs,
    /// The version of the program that reports: 1 to 128 printable ASCII characters.
    pub version: String,
    /// The installed build's label, when known.
    pub build_id: Option<String>,
    /// When the device last synced, `stamp::rfc3339` form.
    pub last_sync: Option<String>,
    /// Free space on the device in bytes.
    pub free_bytes: Option<u64>,
}

fn bad_record() -> Error {
    Error::Hub("invalid device record".into())
}

impl DeviceRecord {
    fn check(&self) -> Result<()> {
        let label = |value: &Option<String>| manifest::check_label("field", value).is_ok();
        if !name_ok(&self.device)
            || self.os == HostOs::Threeds
            || !label(&Some(self.version.clone()))
            || !label(&self.build_id)
            || self
                .last_sync
                .as_deref()
                .is_some_and(|time| crate::stamp::parse_rfc3339(time).is_none())
        {
            return Err(bad_record());
        }
        Ok(())
    }

    /// The record as one tab-separated line without a newline: device, system, version, build,
    /// last sync, free bytes; an unknown value is empty. A field holding a tab, a newline or any
    /// other control character, or one that is too long, is `Error::Hub`.
    pub fn to_line(&self) -> Result<String> {
        self.check()?;
        Ok(format!(
            "{}\t{}\t{}\t{}\t{}\t{}",
            self.device,
            self.os.token(),
            self.version,
            self.build_id.as_deref().unwrap_or(""),
            self.last_sync.as_deref().unwrap_or(""),
            self.free_bytes
                .map(|bytes| bytes.to_string())
                .unwrap_or_default(),
        ))
    }

    /// Parse a line written by [`to_line`](DeviceRecord::to_line); anything else is
    /// `Error::Hub`, naming nothing of the line.
    pub fn from_line(line: &str) -> Result<DeviceRecord> {
        if line.len() > MAX_LINE_BYTES {
            return Err(bad_record());
        }
        let fields: Vec<&str> = line.split('\t').collect();
        let [device, os, version, build_id, last_sync, free_bytes] = fields[..] else {
            return Err(bad_record());
        };
        let optional = |text: &str| (!text.is_empty()).then(|| text.to_string());
        let free_bytes = match free_bytes {
            "" => None,
            text => Some(text.parse::<u64>().map_err(|_| bad_record())?),
        };
        let record = DeviceRecord {
            device: device.to_string(),
            os: HostOs::from_token(os).ok_or_else(bad_record)?,
            version: version.to_string(),
            build_id: optional(build_id),
            last_sync: optional(last_sync),
            free_bytes,
        };
        record.check()?;
        Ok(record)
    }
}

fn bad_file() -> Error {
    Error::Hub("the fleet file is not valid".into())
}

/// The records in `hub_dir`'s fleet file; no file is no records.
pub fn read_fleet(hub_dir: &Path) -> Result<Vec<DeviceRecord>> {
    let file = match File::open(hub_dir.join(FLEET_FILE)) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut bytes = Vec::new();
    file.take(MAX_FLEET_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_FLEET_BYTES {
        return Err(bad_file());
    }
    let text = std::str::from_utf8(&bytes).map_err(|_| bad_file())?;
    let records = text
        .split_terminator('\n')
        .map(DeviceRecord::from_line)
        .collect::<Result<Vec<_>>>()
        .map_err(|_| bad_file())?;
    if records.len() > MAX_RECORDS {
        return Err(bad_file());
    }
    Ok(records)
}

/// Read the fleet file, let `change` edit the records, and write them back, all under the lock.
fn update(hub_dir: &Path, change: impl FnOnce(&mut Vec<DeviceRecord>) -> Result<()>) -> Result<()> {
    create_private_dir(hub_dir)?;
    let _lock = crate::lock::acquire_with_wait(hub_dir, LOCK_NAME, LOCK_WAIT)
        .map_err(|_| Error::Hub("the fleet file is busy".into()))?;
    let mut records = read_fleet(hub_dir)?;
    change(&mut records)?;
    let mut text = String::new();
    for record in &records {
        text.push_str(&record.to_line()?);
        text.push('\n');
    }
    write_private(&hub_dir.join(FLEET_FILE), text.as_bytes(), hub_dir)
}

/// Keep `record` as its device's one line. A report without a last sync or free bytes (a
/// build-only one) keeps the values the line already had, and one without a build keeps the
/// line's build while the version is the same. A new device past [`MAX_RECORDS`] is refused.
pub fn save_record(hub_dir: &Path, record: &DeviceRecord) -> Result<()> {
    record.check()?;
    update(hub_dir, |records| {
        let mut record = record.clone();
        let full = records.len() >= MAX_RECORDS;
        match records
            .iter_mut()
            .find(|old| same_peer(&old.device, &record.device))
        {
            Some(old) => {
                record.last_sync = record.last_sync.or_else(|| old.last_sync.clone());
                record.free_bytes = record.free_bytes.or(old.free_bytes);
                if record.version == old.version {
                    record.build_id = record.build_id.or_else(|| old.build_id.clone());
                }
                *old = record;
            }
            None if full => {
                return Err(Error::Hub("the fleet file is full".into()));
            }
            None => records.push(record),
        }
        Ok(())
    })
}

/// Drop the line of `device`, if there is one.
pub fn remove_record(hub_dir: &Path, device: &str) -> Result<()> {
    if !hub_dir.join(FLEET_FILE).exists() {
        return Ok(());
    }
    update(hub_dir, |records| {
        records.retain(|record| !same_peer(&record.device, device));
        Ok(())
    })
}

/// The device that made the latest save, when it runs something else than this one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Drift {
    /// The other device, `layout::device_slug` form.
    pub device: String,
    /// The version it last reported.
    pub version: String,
    /// The build it last reported.
    pub build_id: Option<String>,
}

/// Compare `this` with the device whose save card says `latest_card_device`: that device's
/// record when its version or build differs, else `None`. Builds differ only when both are
/// known. A card holds a device slug, so a record matches by `device_slug` of its paired name;
/// no match is `None`.
pub fn drift(
    records: &[DeviceRecord],
    this: &DeviceRecord,
    latest_card_device: &str,
) -> Option<Drift> {
    if device_slug(&this.device) == latest_card_device {
        return None;
    }
    let other = records
        .iter()
        .find(|record| device_slug(&record.device) == latest_card_device)?;
    let other_build = matches!(
        (&other.build_id, &this.build_id),
        (Some(theirs), Some(ours)) if theirs != ours
    );
    (other.version != this.version || other_build).then(|| Drift {
        device: latest_card_device.to_string(),
        version: other.version.clone(),
        build_id: other.build_id.clone(),
    })
}

/// The device on the card of `game`'s current history entry, the latest save; `None` when
/// nothing was pushed or that entry has no readable card. The current entry is the one
/// `state.json` names, not the newest folder, which can be the losing side of a conflict.
pub fn latest_save_device(
    remote: &dyn Remote,
    layout: &Layout,
    game: &str,
) -> Result<Option<String>> {
    let bytes = match remote.get(&layout.state_path(game)) {
        Ok((bytes, _)) => bytes,
        Err(Error::NotFound(_)) => return Ok(None),
        Err(error) => return Err(error),
    };
    let text = std::str::from_utf8(&bytes).map_err(|e| Error::StateInvalid(e.to_string()))?;
    let state = ServerState::from_json(text)?;
    Ok(crate::transfer::read_card(remote, layout, game, &state.entry)?.map(|card| card.device))
}
