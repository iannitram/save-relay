//! Where a Steam game keeps its saves, from the ludusavi-manifest data (SPEC.md M13;
//! docs/adr/0003-baton-wrap-cards-panel.md). The data is ludusavi-manifest's
//! `data/manifest.yaml` (MIT, mtkennerly/ludusavi-manifest): downloaded over `http::Transport`
//! with its ETag, kept at `<data>/save-relay/ludusavi/manifest.yaml` with a small index
//! `steam-index.json` (app id -> game name), refreshed at most once every `REFRESH_SECS`; an old
//! copy keeps working offline. It is data, never code, and never bundled in the binary.
//!
//! An entry is translated to our own `manifest::Manifest` for one machine: its placeholders,
//! its `when` filter, only paths tagged `save`, and on Linux a Windows-only game under Proton
//! maps into the app's prefix (whether it does is the launch's to say: `Facts::proton`). One
//! clear folder or nothing: no entry, no save path for this OS, a save path that cannot be
//! resolved here (it still counts as a candidate), more than one existing folder that could be
//! it, or a Proton prefix folder and a native folder both on disk, is `Error::SaveLocationUnclear`,
//! never a guess. A lone folder that a glob names need not exist yet; a path with no glob that is
//! not on disk is never taken as a folder or as a file from its name. A manifest of the person's
//! own (`--manifest`, or one remembered for that game id) always wins over this data.
//!
//! ```yaml
//! Hades:
//!   files:
//!     <winDocuments>/Saved Games/Hades:
//!       tags: [save]
//!       when: [{os: windows}]
//!   steam: {id: 1145360}
//! ```
//!
//! YAML is read with the `serde-saphyr` crate (pure Rust, MIT or Apache-2.0), added by its
//! issue (docs/adr/0003).

use crate::error::{Error, Result};
use crate::http::{Request, Transport};
use crate::manifest::Manifest;
use crate::platform::{AppDirs, PathVars, Platform};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// The data's address.
pub const MANIFEST_URL: &str =
    "https://raw.githubusercontent.com/mtkennerly/ludusavi-manifest/master/data/manifest.yaml";

/// Download a newer copy at most this often (a week).
pub const REFRESH_SECS: u64 = 7 * 24 * 60 * 60;

/// The format of the cache files this build writes and reads (`meta.json`, `steam-index.json`).
const CACHE_FORMAT: u32 = 1;
/// The data as downloaded.
const DATA_FILE: &str = "manifest.yaml";
/// Maximum downloaded ludusavi manifest body; entries are external, community-maintained data.
pub const MAX_MANIFEST_BYTES: usize = 64 * 1024 * 1024;
/// The index (`SteamIndex`).
const INDEX_FILE: &str = "steam-index.json";
/// The ETag and check time of the copy (`Meta`); written last, so it never claims a copy that
/// is not on disk.
const META_FILE: &str = "meta.json";
/// The parser's node and event budgets for the data (the crate's defaults are far below the
/// real file's size). Depth, documents and scalar bytes keep the crate's defaults.
const MAX_NODES: usize = 20_000_000;
const MAX_EVENTS: usize = 100_000_000;

/// The placeholders an entry's paths may use; any other `<...>` makes that path unusable.
pub const PLACEHOLDERS: [&str; 11] = [
    "<home>",
    "<winAppData>",
    "<winLocalAppData>",
    "<winDocuments>",
    "<xdgData>",
    "<xdgConfig>",
    "<storeUserId>",
    "<osUserName>",
    "<base>",
    "<root>",
    "<game>",
];

/// One game in the data. Fields save-relay does not use (registry, cloud, other stores) are
/// skipped while reading.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct Entry {
    /// Path template -> its rule.
    #[serde(default)]
    pub files: BTreeMap<String, FileRule>,
    /// Install folder names (`<base>` is `<library>/steamapps/common/<one of these>`).
    #[serde(default, rename = "installDir")]
    pub install_dir: BTreeMap<String, Ignored>,
    #[serde(default)]
    pub steam: Option<SteamRef>,
}

/// A value whose content is skipped while reading (`installDir`'s `{}`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Ignored;

impl<'de> Deserialize<'de> for Ignored {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Ignored, D::Error> {
        serde::de::IgnoredAny::deserialize(d).map(|_| Ignored)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct FileRule {
    /// Only paths tagged `save` count.
    #[serde(default)]
    pub tags: Vec<String>,
    /// Empty means every OS and store; otherwise one of these must fit.
    #[serde(default)]
    pub when: Vec<When>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct When {
    /// `windows`, `linux`, `mac`, `dos`; `None` is any.
    #[serde(default)]
    pub os: Option<String>,
    /// `steam`, `gog`, ...; `None` is any.
    #[serde(default)]
    pub store: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct SteamRef {
    #[serde(default)]
    pub id: Option<u32>,
}

/// `steam-index.json` beside the cached data.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SteamIndex {
    pub format: u32,
    /// The ETag the cached copy was downloaded with.
    pub etag: Option<String>,
    /// When it was last downloaded or confirmed unchanged (304), Unix seconds.
    pub checked: u64,
    /// App id -> the game's name in the data.
    pub apps: BTreeMap<u32, String>,
}

/// Parse the whole data file into name -> entry. Not YAML, or not a map of games, is
/// `Error::StateInvalid("ludusavi data: ...")`. The file is large (about 20 MB): entries are
/// read straight into these types, unused fields skipped.
pub fn parse(text: &str) -> Result<BTreeMap<String, Entry>> {
    let mut budget = serde_saphyr::Budget::default();
    budget.max_nodes = MAX_NODES;
    budget.max_events = MAX_EVENTS;
    let mut options = serde_saphyr::Options::default();
    options.budget = Some(budget);
    serde_saphyr::from_str_with_options(text, options)
        .map_err(|error| Error::StateInvalid(format!("ludusavi data: {error}")))
}

/// App id -> name for every entry with a `steam.id`. Two names with one id: the first by name.
pub fn steam_index(games: &BTreeMap<String, Entry>) -> BTreeMap<u32, String> {
    let mut apps = BTreeMap::new();
    // `games` is sorted by name, so the first name for an id is the one kept.
    for (name, entry) in games {
        if let Some(id) = entry.steam.as_ref().and_then(|steam| steam.id) {
            apps.entry(id).or_insert_with(|| name.clone());
        }
    }
    apps
}

/// True when the cache should be downloaded again: never checked, or `checked + REFRESH_SECS <= now`.
pub fn needs_refresh(checked: Option<u64>, now: u64) -> bool {
    checked.is_none_or(|checked| checked.saturating_add(REFRESH_SECS) <= now)
}

/// What this machine knows about the wrapped game, for `translate`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Facts {
    pub platform: Platform,
    pub vars: PathVars,
    pub app_id: u32,
    /// The Steam installation root, which may differ from this game's library.
    pub steam_root: PathBuf,
    /// The Steam library that holds the app (`<root>`).
    pub library: PathBuf,
    /// `<library>/steamapps/common/<installdir>` (`<base>`), when known.
    pub install_dir: Option<PathBuf>,
    /// The Steam user id (`<storeUserId>`), when exactly one user is known.
    pub user_id: Option<String>,
    /// The userdata account ids when several remain and none could be chosen (user_id is None).
    pub ambiguous_users: Vec<String>,
    /// `<osUserName>`.
    pub os_user: String,
    /// Linux, a Windows game run through Proton, as this launch says (Steam sets
    /// `STEAM_COMPAT_DATA_PATH`), not as the prefix folder being on disk: Windows placeholders map
    /// into `steam::proton_prefix(library, app_id)/drive_c/users/steamuser/` (`AppData/Roaming`,
    /// `AppData/Local`, `Documents`), `<home>` to that user folder, `<osUserName>` to `steamuser`.
    pub proton: bool,
}

/// The save path templates of `entry` that apply on this machine: tagged `save`, a `when` that
/// fits (`facts.platform`, or `windows` under Proton; store `steam` or none), every placeholder
/// known, expanded with `facts`. `/`-separated, glob characters (`*`, `?`, `**`) kept, sorted,
/// no duplicates. A path with a `..` segment is dropped.
pub fn candidates(entry: &Entry, facts: &Facts) -> Vec<String> {
    named_candidates(entry, facts, None).0
}

// SPDX-License-Identifier: MIT
// The `C:` mapping in `named_candidates` follows Ludusavi, https://github.com/mtkennerly/ludusavi
// (src/scan.rs at c4c2ca9943e841a7c052a59e9757535e77e80e0a, `DRIVE_C` in `parse_paths`:
// "#665: Map C: to Wine drive_c").
// Changed: only a leading `C:` is mapped (Ludusavi replaces every `C:` in the path), and only for
// a Proton game on Linux, onto `steam::proton_prefix`'s `drive_c`.
//
// MIT License
//
// Copyright (c) 2020 Matthew T. Kennerly (mtkennerly)
//
// Permission is hereby granted, free of charge, to any person obtaining a copy
// of this software and associated documentation files (the "Software"), to deal
// in the Software without restriction, including without limitation the rights
// to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
// copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all
// copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
// SOFTWARE.
const DRIVE_C: &str = "C:";

/// `candidates`, and how many save templates apply here but cannot be expanded (an unknown or
/// unclosed placeholder, no single Steam user, no appmanifest, a `..` segment): those count
/// toward "exactly one" in `translate`.
fn named_candidates(entry: &Entry, facts: &Facts, name: Option<&str>) -> (Vec<String>, usize) {
    let mut dropped = 0;
    let proton = facts.platform == Platform::Linux && facts.proton;
    let os = if proton {
        "windows"
    } else {
        facts.platform.key()
    };
    let proton_drive_c = crate::steam::proton_prefix(&facts.library, facts.app_id).join("drive_c");
    let proton_home = proton_drive_c.join("users/steamuser");
    let path_text = |path: &Path| path.to_str().map(|text| text.replace('\\', "/"));
    let mut paths = Vec::new();
    for (template, rule) in &entry.files {
        if !rule.tags.iter().any(|tag| tag == "save")
            || !(rule.when.is_empty()
                || rule.when.iter().any(|when| {
                    when.os.as_deref().is_none_or(|value| value == os)
                        && when.store.as_deref().is_none_or(|value| value == "steam")
                }))
        {
            continue;
        }
        let expand = || -> Option<String> {
            let mut result = String::new();
            let mut remaining = template.as_str();
            // A literal `C:` drive is the prefix's `drive_c` (see the notice on `DRIVE_C`).
            if proton {
                if let Some(rest) = remaining.strip_prefix(DRIVE_C) {
                    if rest.is_empty() || rest.starts_with(['/', '\\']) {
                        result.push_str(&path_text(&proton_drive_c)?);
                        remaining = rest;
                    }
                }
            }
            while let Some(open) = remaining.find('<') {
                result.push_str(&remaining[..open]);
                let close = remaining[open..].find('>')? + open;
                let placeholder = &remaining[open..=close];
                if !PLACEHOLDERS.contains(&placeholder) {
                    return None;
                }
                let value = match placeholder {
                    "<home>" => path_text(if proton {
                        &proton_home
                    } else {
                        &facts.vars.home
                    }),
                    "<winAppData>" if proton => path_text(&proton_home.join("AppData/Roaming")),
                    "<winLocalAppData>" if proton => path_text(&proton_home.join("AppData/Local")),
                    "<winDocuments>" if proton => path_text(&proton_home.join("Documents")),
                    "<winAppData>" if facts.platform == Platform::Windows => {
                        path_text(&facts.vars.config)
                    }
                    "<winLocalAppData>" if facts.platform == Platform::Windows => {
                        path_text(&facts.vars.data)
                    }
                    "<winDocuments>" if facts.platform == Platform::Windows => {
                        facts.vars.documents.as_deref().and_then(path_text)
                    }
                    "<xdgData>" if facts.platform == Platform::Linux => path_text(&facts.vars.data),
                    "<xdgConfig>" if facts.platform == Platform::Linux => {
                        path_text(&facts.vars.config)
                    }
                    "<storeUserId>" => facts.user_id.clone(),
                    "<osUserName>" => {
                        Some(if proton { "steamuser" } else { &facts.os_user }.to_owned())
                    }
                    "<base>" => facts.install_dir.as_deref().and_then(path_text),
                    "<root>" => path_text(&facts.library),
                    "<game>" => name.map(str::to_owned),
                    _ => None,
                }?;
                result.push_str(&value);
                remaining = &remaining[close + 1..];
            }
            result.push_str(remaining);
            let path = result.replace('\\', "/");
            // A `..` segment would let a saves folder or pattern leave the folder it names.
            (!path.split('/').any(|segment| segment == "..")).then_some(path)
        };
        match expand() {
            Some(path) => paths.push(path),
            None => dropped += 1,
        }
    }
    paths.sort();
    paths.dedup();
    (paths, dropped)
}

/// A wrapped game as save-relay syncs it: our manifest (id `steam::game_id(app_id)`, the
/// entry's name, one include pattern per candidate under the folder) and its saves folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Located {
    pub manifest: Manifest,
    pub saves_dir: PathBuf,
    /// Whether `saves_dir` was on disk when it was located. A folder that was not is not the
    /// game's record: it is located again on the next launch.
    pub existed: bool,
}

/// Translate one entry: each candidate splits at its first segment with a glob character into
/// a folder and an include pattern (no glob: the folder is the path's parent and the pattern its
/// last segment, or `**` when `is_dir` says it is a folder). A candidate that cannot be expanded
/// here counts as well. Exactly one folder, named by a glob, and nothing dropped: `Located`, even
/// if the folder does not exist yet (`pull` makes it). Otherwise the folders that exist (`exists`)
/// are counted: exactly one, and nothing dropped, is `Located`; none, or more, is
/// `Error::SaveLocationUnclear` naming them. So is an existing folder that the rules for the other
/// way of running the game (Proton or native, on Linux) name when this launch's rules name another.
pub fn translate(
    name: &str,
    entry: &Entry,
    facts: &Facts,
    exists: &dyn Fn(&Path) -> bool,
    is_dir: &dyn Fn(&Path) -> bool,
) -> Result<Located> {
    let (candidates, dropped) = named_candidates(entry, facts, Some(name));
    let (candidates, also_tried) =
        choose_user_form(entry, facts, name, candidates, exists, is_dir)?;
    let (mut folders, guessed, any_guess) = folder_map(&candidates, exists, is_dir);
    let named = folders.keys().cloned().collect::<Vec<_>>();
    let mut tried_all = named.clone();
    for path in also_tried {
        if !tried_all.contains(&path) {
            tried_all.push(path);
        }
    }
    let tried = tried_all.join(", ");
    // A lone folder that a glob names need not exist yet: `pull` makes it when the server has
    // saves. A path with no glob that is not on disk could be a folder or a file, so it never
    // qualifies. Otherwise only the folders that exist count.
    // A folder that only such a path names is a guessed parent, so it does not count either.
    let lone_new = folders.len() == 1 && dropped == 0 && !any_guess && !named[0].is_empty();
    if !lone_new {
        folders.retain(|folder, _| exists(Path::new(folder)) && !guessed.contains(folder));
    }
    if let Some(folder) = folders
        .keys()
        .find(|folder| unsafe_save_folder(folder, facts))
    {
        return Err(Error::SaveLocationUnclear(format!(
            "{name} resolves to an overly broad saves folder {folder:?}"
        )));
    }
    if let Some(other) =
        other_way_folder(entry, facts, name, &named, exists, is_dir).filter(|_| !named.is_empty())
    {
        return Err(Error::SaveLocationUnclear(format!(
            "{name}: saves exist both under Proton and natively ({other:?} is the other way's \
             folder; this launch names {tried}); say which with your own manifest"
        )));
    }
    if dropped > 0 && !facts.ambiguous_users.is_empty() && facts.user_id.is_none() && {
        // Only when the missing user is the whole cause: with one supplied, nothing is dropped.
        let mut with_user = facts.clone();
        with_user.user_id = Some(String::new());
        named_candidates(entry, &with_user, Some(name)).1 == 0
    } {
        return Err(Error::SaveLocationUnclear(format!(
            "{name}: more than one Steam account found ({}); pass --saves-dir or write a manifest",
            facts.ambiguous_users.join(", ")
        )));
    }
    if dropped > 0 {
        return Err(Error::SaveLocationUnclear(format!(
            "{name}: {dropped} save path(s) could not be resolved here (an unknown placeholder, \
             no single Steam user, or no appmanifest); folders tried: {tried}"
        )));
    }
    if folders.len() != 1 {
        let reason = if folders.is_empty() {
            if named.is_empty() && proton_has_candidates(entry, facts, name) {
                format!(
                    "{name}: a Proton game's save folders are only known inside a Steam launch \
                     (or with STEAM_COMPAT_DATA_PATH set)"
                )
            } else {
                format!("no existing save folder for {name}; folders tried: {tried}")
            }
        } else {
            format!(
                "multiple existing save folders for {name}: {}",
                folders.keys().cloned().collect::<Vec<_>>().join(", ")
            )
        };
        return Err(Error::SaveLocationUnclear(reason));
    }
    let (folder, mut include) = folders.into_iter().next().expect("one folder");
    let existed = exists(Path::new(&folder));
    include.sort();
    include.dedup();
    // The ludusavi data is external input: refuse a pattern a Windows sync client cannot
    // create, then run the manifest's own checks (#107): `..`, absolute patterns, and more.
    if let Some(pattern) = include
        .iter()
        .find(|pattern| pattern.split('/').any(windows_reserved_name))
    {
        return Err(Error::ManifestInvalid(format!(
            "include: {pattern:?} uses a name Windows reserves"
        )));
    }
    let manifest = Manifest {
        format: crate::manifest::FORMAT,
        id: crate::steam::game_id(facts.app_id),
        name: name.to_owned(),
        saves: BTreeMap::from([(facts.platform, folder.clone())]),
        include,
        exclude: Vec::new(),
        strict_scope: false,
        saves_from: None,
    };
    manifest.validate()?;
    Ok(Located {
        saves_dir: PathBuf::from(&folder),
        manifest,
        existed,
    })
}

/// The 64-bit form of a 32-bit Steam account id (`76561197960265728` + the id), when the id is
/// all digits and the sum fits.
fn steam64(user_id: &str) -> Option<String> {
    const BASE: u64 = 76_561_197_960_265_728;
    if user_id.is_empty() || !user_id.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    user_id
        .parse::<u64>()
        .ok()?
        .checked_add(BASE)
        .map(|id| id.to_string())
}

/// Per save template that uses `<storeUserId>`: its path with the chosen (32-bit) user and with
/// the 64-bit form of that user. Empty when no user was chosen or the id has no 64-bit form.
fn user_pairs(entry: &Entry, facts: &Facts, name: &str) -> Vec<(String, String)> {
    let Some(wide) = facts.user_id.as_deref().and_then(steam64) else {
        return Vec::new();
    };
    let wide_facts = Facts {
        user_id: Some(wide),
        ..facts.clone()
    };
    let mut pairs = Vec::new();
    for (template, rule) in &entry.files {
        if !template.contains("<storeUserId>") {
            continue;
        }
        let single = Entry {
            files: BTreeMap::from([(template.clone(), rule.clone())]),
            ..Entry::default()
        };
        let (narrow, _) = named_candidates(&single, facts, Some(name));
        let (wide, _) = named_candidates(&single, &wide_facts, Some(name));
        if let ([narrow], [wide]) = (narrow.as_slice(), wide.as_slice()) {
            pairs.push((narrow.clone(), wide.clone()));
        }
    }
    pairs
}

/// The folder the id segment of a candidate path names: the path text up to and including the
/// segment equal to the Steam id. `None` when the id is not a whole segment (`<storeUserId>*`
/// makes the segment `123*`) or the prefix holds a glob character (a `*` before the id): the
/// 64-bit try does not apply to that template, and the 32-bit form stands alone (#827 review).
fn user_folder(path: &str, user_id: &str) -> Option<String> {
    let mut prefix = String::new();
    for (index, segment) in path.split('/').enumerate() {
        if index > 0 {
            prefix.push('/');
        }
        prefix.push_str(segment);
        if segment == user_id {
            return (!prefix.contains(['*', '?', '['])).then_some(prefix);
        }
    }
    None
}

/// A game that names its saves folder with the 64-bit Steam id while ludusavi's `<storeUserId>`
/// is the 32-bit one (#827). For each template with `<storeUserId>`, the probe looks at the id
/// segment's own folder, not the leaf the path may name: the 64-bit path replaces the 32-bit one
/// when only its folder exists; the 32-bit one stays when only it exists, or when neither does
/// (the names of both then go to the refusal's "folders tried"). Both existing is
/// `Error::SaveLocationUnclear` naming both. A template whose id is not a whole folder segment
/// (a glob before or joined to the id) gets no 64-bit try and keeps the 32-bit form alone.
/// Returns the candidates and those extra names.
fn choose_user_form(
    entry: &Entry,
    facts: &Facts,
    name: &str,
    mut candidates: Vec<String>,
    exists: &dyn Fn(&Path) -> bool,
    is_dir: &dyn Fn(&Path) -> bool,
) -> Result<(Vec<String>, Vec<String>)> {
    let mut also_tried = Vec::new();
    let Some(narrow_id) = facts.user_id.as_deref() else {
        return Ok((candidates, also_tried));
    };
    let Some(wide_id) = steam64(narrow_id) else {
        return Ok((candidates, also_tried));
    };
    for (narrow, wide) in user_pairs(entry, facts, name) {
        // The rule is about the id FOLDER existing, not the leaf: a file template such as
        // `<winDocuments>/Game/<storeUserId>/save.dat` is probed at its id folder, so an
        // existing 64-bit folder without that file still counts. A glob before or inside the id
        // would make both forms probe the same folder, so that pair is skipped (#827 review).
        let (Some(narrow_folder), Some(wide_folder)) = (
            user_folder(&narrow, narrow_id),
            user_folder(&wide, &wide_id),
        ) else {
            continue;
        };
        let present = |folder: &str| exists(Path::new(folder)) || is_dir(Path::new(folder));
        match (present(&narrow_folder), present(&wide_folder)) {
            (true, true) => {
                return Err(Error::SaveLocationUnclear(format!(
                    "{name}: both the folder for the 32-bit Steam id ({narrow_folder}) and the \
                     folder for the 64-bit Steam id ({wide_folder}) exist; pass --saves-dir or \
                     write a manifest"
                )));
            }
            (false, true) => {
                candidates.retain(|path| *path != narrow);
                candidates.push(wide);
            }
            (true, false) => {}
            (false, false) => {
                also_tried.push(narrow_folder);
                also_tried.push(wide_folder);
            }
        }
    }
    candidates.sort();
    candidates.dedup();
    Ok((candidates, also_tried))
}

/// The manifest for a game whose saves folder the person gave (`--saves-dir`) when `translate`
/// cannot place it: the entry's name, and one include pattern per candidate (either Steam id
/// form) that lies under `saves_dir`, relative to it (a path with no glob also as a folder:
/// `<path>/**`). With no candidate under the folder, everything in it (`**`). The folder itself
/// is not resolved or checked.
pub fn manifest_for_folder(
    name: &str,
    entry: &Entry,
    facts: &Facts,
    saves_dir: &Path,
) -> Result<Manifest> {
    let folder = saves_dir.to_string_lossy().replace('\\', "/");
    let folder = folder.trim_end_matches('/').to_owned();
    let windows = facts.platform == Platform::Windows;
    let same = |left: &str, right: &str| {
        if windows {
            left.eq_ignore_ascii_case(right)
        } else {
            left == right
        }
    };
    let (mut paths, _) = named_candidates(entry, facts, Some(name));
    paths.extend(
        user_pairs(entry, facts, name)
            .into_iter()
            .map(|(_, wide)| wide),
    );
    let mut include = Vec::new();
    for path in &paths {
        let Some(head) = path.get(..folder.len()) else {
            continue;
        };
        let rest = &path[folder.len()..];
        if !same(head, &folder) || !(rest.is_empty() || rest.starts_with('/')) {
            continue;
        }
        let rest = rest.trim_start_matches('/');
        if rest.is_empty() {
            include.push("**".to_owned());
        } else if rest.contains(['*', '?']) {
            include.push(rest.to_owned());
        } else {
            include.push(format!("{rest}/**"));
            include.push(rest.to_owned());
        }
    }
    if include.is_empty() {
        include.push("**".to_owned());
    }
    include.sort();
    include.dedup();
    if let Some(pattern) = include
        .iter()
        .find(|pattern| pattern.split('/').any(windows_reserved_name))
    {
        return Err(Error::ManifestInvalid(format!(
            "include: {pattern:?} uses a name Windows reserves"
        )));
    }
    let manifest = Manifest {
        format: crate::manifest::FORMAT,
        id: crate::steam::game_id(facts.app_id),
        name: name.to_owned(),
        saves: BTreeMap::from([(facts.platform, folder)]),
        include,
        exclude: Vec::new(),
        strict_scope: false,
        saves_from: None,
    };
    manifest.validate()?;
    Ok(manifest)
}

/// The folder an existing save of the other way of running the game would be in: on Linux, the
/// rules with `proton` flipped (the prefix against the native paths). It is named only when it is
/// on disk and this launch's rules (`named`) do not name it too.
fn other_way_folder(
    entry: &Entry,
    facts: &Facts,
    name: &str,
    named: &[String],
    exists: &dyn Fn(&Path) -> bool,
    is_dir: &dyn Fn(&Path) -> bool,
) -> Option<String> {
    if facts.platform != Platform::Linux {
        return None;
    }
    let other = Facts {
        proton: !facts.proton,
        ..facts.clone()
    };
    let (candidates, _) = named_candidates(entry, &other, Some(name));
    let (folders, guessed, _) = folder_map(&candidates, exists, is_dir);
    folders.into_keys().find(|folder| {
        !named.contains(folder) && !guessed.contains(folder) && exists(Path::new(folder))
    })
}

/// True on Linux outside a Proton launch when the game's entry has save paths under Proton.
fn proton_has_candidates(entry: &Entry, facts: &Facts, name: &str) -> bool {
    if facts.platform != Platform::Linux || facts.proton {
        return false;
    }
    let proton = Facts {
        proton: true,
        ..facts.clone()
    };
    let (candidates, dropped) = named_candidates(entry, &proton, Some(name));
    !candidates.is_empty() || dropped > 0
}

/// The candidates grouped by the folder each names, with the include pattern under it, and the
/// folders that rest on a guess. A path with a glob splits at the end of its last glob-free
/// segment; a path that `is_dir` is a folder (`**`); any other path's parent is the folder and its
/// last segment the pattern. A path of the last kind that is not on disk could as well be a
/// folder: the second set holds the folders that only such paths name, and the flag says whether
/// any candidate was one.
fn folder_map(
    candidates: &[String],
    exists: &dyn Fn(&Path) -> bool,
    is_dir: &dyn Fn(&Path) -> bool,
) -> (BTreeMap<String, Vec<String>>, BTreeSet<String>, bool) {
    let mut folders: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let (mut guessed, mut solid) = (BTreeSet::new(), BTreeSet::new());
    for candidate in candidates {
        let mut guess = false;
        let (folder, pattern) = if let Some(glob) = candidate.find(['*', '?']) {
            let split = candidate[..glob].rfind('/').map_or(0, |index| index + 1);
            (&candidate[..split], candidate[split..].to_owned())
        } else if is_dir(Path::new(candidate)) {
            (candidate.as_str(), "**".to_owned())
        } else {
            guess = !exists(Path::new(candidate));
            let split = candidate.rfind('/').map_or(0, |index| index + 1);
            (&candidate[..split], candidate[split..].to_owned())
        };
        // Keep a filesystem root's slash; other trailing slashes do not distinguish folders.
        let folder = if folder == "/" || folder.ends_with(":/") {
            folder
        } else {
            folder.trim_end_matches('/')
        };
        if guess { &mut guessed } else { &mut solid }.insert(folder.to_owned());
        // Where another path makes the folder clear, a missing one is matched as either shape.
        let shapes = if guess {
            vec![format!("{pattern}/**"), pattern]
        } else {
            vec![pattern]
        };
        folders.entry(folder.to_owned()).or_default().extend(shapes);
    }
    let any_guess = !guessed.is_empty();
    guessed.retain(|folder| !solid.contains(folder));
    (folders, guessed, any_guess)
}

/// Refuse folders that could expose a whole filesystem, user profile, platform directory, or
/// game install. A candidate that is an ancestor of one of these roots is unsafe too (for
/// example, `C:/Users` when the home folder is `C:/Users/player`).
fn unsafe_save_folder(folder: &str, facts: &Facts) -> bool {
    let path = Path::new(folder);
    let components = path.components().collect::<Vec<_>>();
    if (path.has_root()
        || components
            .iter()
            .any(|component| matches!(component, std::path::Component::Prefix(_))))
        && !path
            .components()
            .any(|component| matches!(component, std::path::Component::Normal(_)))
    {
        return true;
    }

    let proton_home = facts.proton.then(|| {
        crate::steam::proton_prefix(&facts.library, facts.app_id).join("drive_c/users/steamuser")
    });
    let protected = [
        Some(&facts.vars.home),
        Some(&facts.vars.data),
        Some(&facts.vars.config),
        facts.vars.documents.as_ref(),
        Some(&facts.steam_root),
        Some(&facts.library),
        facts.install_dir.as_ref(),
        proton_home.as_ref(),
    ];
    for root in protected.into_iter().flatten() {
        if same_or_parent_folder(folder, root, facts.platform == Platform::Windows) {
            return true;
        }
    }
    false
}

fn same_or_parent_folder(folder: &str, protected: &Path, windows: bool) -> bool {
    let normalize = |path: &str| {
        let mut normalized = PathBuf::new();
        for component in Path::new(path).components() {
            match component {
                std::path::Component::CurDir => {}
                std::path::Component::ParentDir => {
                    normalized.pop();
                }
                other => normalized.push(other.as_os_str()),
            }
        }
        let path = normalized.to_string_lossy().replace('\\', "/");
        let path = path.trim_end_matches('/');
        if windows {
            path.to_lowercase()
        } else {
            path.to_owned()
        }
    };
    let folder = normalize(folder);
    let protected = normalize(&protected.to_string_lossy());
    folder == protected
        || protected
            .strip_prefix(&folder)
            .is_some_and(|remaining| remaining.starts_with('/'))
}

/// A file or folder name Windows cannot create, with or without an extension (`con`, `nul`,
/// `com1`, `lpt9`, any case). Glob segments such as `*.sav` are never reserved.
fn windows_reserved_name(segment: &str) -> bool {
    let stem = segment.split('.').next().unwrap_or("").to_ascii_lowercase();
    matches!(stem.as_str(), "con" | "prn" | "aux" | "nul")
        || (stem.len() == 4
            && (stem.starts_with("com") || stem.starts_with("lpt"))
            && stem.as_bytes()[3].is_ascii_digit())
}

/// The cache under `<data>/save-relay/ludusavi/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cache {
    dir: PathBuf,
}

impl Cache {
    pub fn new(dirs: &AppDirs) -> Cache {
        Cache {
            dir: dirs.data.join("ludusavi"),
        }
    }

    fn path(&self, file: &str) -> PathBuf {
        self.dir.join(file)
    }

    /// The meta file, `None` when missing or unreadable (the next refresh downloads again).
    fn read_meta(&self) -> Option<Meta> {
        let text = std::fs::read_to_string(self.path(META_FILE)).ok()?;
        serde_json::from_str::<Meta>(&text)
            .ok()
            .filter(|meta| meta.format == CACHE_FORMAT)
    }

    fn read_data(&self) -> Result<String> {
        Ok(std::fs::read_to_string(self.path(DATA_FILE))?)
    }

    fn write_index(&self, index: &SteamIndex) -> Result<()> {
        let bytes = serde_json::to_vec(index).map_err(|error| Error::Io(error.to_string()))?;
        write_atomic(&self.path(INDEX_FILE), &bytes)
    }

    fn write_meta(&self, meta: &Meta) -> Result<()> {
        let bytes = serde_json::to_vec(meta).map_err(|error| Error::Io(error.to_string()))?;
        write_atomic(&self.path(META_FILE), &bytes)
    }

    /// Download the data when `needs_refresh` (or `force`), sending `If-None-Match` with the
    /// cached ETag; 304 only updates `checked`. Writes via temp file and rename, the index too.
    /// Unreachable with a cached copy: `Ok(false)` (the old copy is used); with none:
    /// `Error::Unreachable`. Returns true when a new copy was written.
    pub fn refresh(&self, transport: &dyn Transport, now: u64, force: bool) -> Result<bool> {
        let meta = self.read_meta();
        let copy = self.path(DATA_FILE).is_file() && meta.is_some();
        let index_readable = matches!(self.index(), Ok(Some(_)));
        let checked = meta.as_ref().map(|meta| meta.checked);
        if !force && copy && index_readable && !needs_refresh(checked, now) {
            return Ok(false);
        }

        let etag = meta
            .as_ref()
            .filter(|_| copy)
            .and_then(|meta| meta.etag.clone());
        let mut request = Request::new("GET", MANIFEST_URL).max_response_bytes(MAX_MANIFEST_BYTES);
        if let Some(etag) = &etag {
            request = request.header("If-None-Match", etag);
        }
        // With a copy, a refresh that fails keeps the copy and is retried on the next call.
        let response = match transport.send(&request) {
            Ok(response) => response,
            Err(Error::Unreachable(_)) if copy => return Ok(false),
            Err(error) => return Err(error),
        };
        match response.status {
            200 => {
                if response.body.len() > MAX_MANIFEST_BYTES {
                    return Err(Error::Server(format!(
                        "the ludusavi data exceeds the {}-byte size limit",
                        MAX_MANIFEST_BYTES
                    )));
                }
                let text = std::str::from_utf8(&response.body)
                    .map_err(|_| Error::Server("the ludusavi data is not UTF-8".into()))?;
                // Checked before anything is replaced: a bad download never becomes the copy.
                let games = parse(text)?;
                let new_etag = response.header_value("etag").map(str::to_owned);
                let index = SteamIndex {
                    format: CACHE_FORMAT,
                    etag: new_etag.clone(),
                    checked: now,
                    apps: steam_index(&games),
                };
                std::fs::create_dir_all(&self.dir)?;
                write_atomic(&self.path(DATA_FILE), &response.body)?;
                self.write_index(&index)?;
                self.write_meta(&Meta {
                    format: CACHE_FORMAT,
                    etag: new_etag,
                    checked: now,
                })?;
                Ok(true)
            }
            304 if copy => {
                let mut index = match self.index() {
                    Ok(Some(index)) => index,
                    _ => SteamIndex {
                        format: CACHE_FORMAT,
                        etag: etag.clone(),
                        checked: now,
                        apps: steam_index(&parse(&self.read_data()?)?),
                    },
                };
                index.checked = now;
                index.etag = etag.clone();
                self.write_index(&index)?;
                self.write_meta(&Meta {
                    format: CACHE_FORMAT,
                    etag,
                    checked: now,
                })?;
                Ok(false)
            }
            _ if copy => Ok(false),
            status => Err(Error::Server(format!(
                "HTTP {status} from the ludusavi data address"
            ))),
        }
    }

    /// The index, `None` when nothing was downloaded yet.
    pub fn index(&self) -> Result<Option<SteamIndex>> {
        let text = match std::fs::read_to_string(self.path(INDEX_FILE)) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        serde_json::from_str(&text)
            .map(Some)
            .map_err(|error| Error::StateInvalid(format!("steam-index.json: {error}")))
    }

    /// The entry for `app_id`: its name from the index, then that entry from the data. No entry
    /// is `Error::SaveLocationUnclear("no entry for Steam app <id> in the ludusavi data")`.
    pub fn lookup(&self, app_id: u32) -> Result<(String, Entry)> {
        let unclear = || {
            Error::SaveLocationUnclear(format!(
                "no entry for Steam app {app_id} in the ludusavi data"
            ))
        };
        let index = self.index()?.ok_or_else(|| {
            Error::SaveLocationUnclear("no ludusavi data is cached on this machine yet".into())
        })?;
        let name = index.apps.get(&app_id).cloned().ok_or_else(unclear)?;
        let games = parse(&self.read_data()?)?;
        let entry = games.get(&name).cloned().ok_or_else(|| {
            Error::StateInvalid(format!(
                "ludusavi data: the index names {name:?}, but the data has no such entry"
            ))
        })?;
        Ok((name, entry))
    }
}

/// `meta.json`: the ETag the data was downloaded with and when it was last confirmed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Meta {
    format: u32,
    etag: Option<String>,
    checked: u64,
}

/// Write `bytes` to `<path>.tmp`, then rename it over `path`: a crash never leaves half a file.
fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut temp = path.as_os_str().to_owned();
    temp.push(".tmp");
    let temp = PathBuf::from(temp);
    std::fs::write(&temp, bytes)?;
    crate::transfer::rename_retrying(&temp, path)?;
    Ok(())
}
