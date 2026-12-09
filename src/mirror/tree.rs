//! Comparing and copying whole folders between the two clouds (X11, ADR 0012): `verify_tree`
//! says whether two clouds hold the same bytes under a folder, and `copy_tree` copies a folder
//! from one cloud to the other without ever deleting or overwriting a different file, with a dry
//! run and a read-back check. Every file is hashed as it streams through `Remote::get_to`, never
//! held whole. There is no delete in this module (`Remote::delete` is never called).

use crate::error::{Error, Result};
use crate::remote::{ensure_dir, Precondition, Remote};
use crate::scan::{hash_bytes, HashingWriter};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;

/// What `verify_tree` found under one folder.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct VerifyReport {
    pub files: u64,
    pub bytes: u64,
    pub only_primary: Vec<String>,
    pub only_secondary: Vec<String>,
    pub differ: Vec<String>,
}

impl VerifyReport {
    /// All three lists empty.
    pub fn ok(&self) -> bool {
        self.only_primary.is_empty() && self.only_secondary.is_empty() && self.differ.is_empty()
    }
}

/// Compare every file under `root` on both clouds: present on both, same size, same SHA-256
/// (each hashed as it streams through `Remote::get_to`, never held whole). A folder missing on
/// both is an empty, ok report. Paths are full remote paths, sorted. `files` and `bytes` count the
/// matching files.
pub fn verify_tree(
    primary: &dyn Remote,
    secondary: &dyn Remote,
    root: &str,
) -> Result<VerifyReport> {
    let primary_files = walk(primary, root)?;
    let secondary_files = walk(secondary, root)?;
    let mut report = VerifyReport::default();
    for (path, primary_size) in &primary_files {
        match secondary_files.get(path) {
            None => report.only_primary.push(path.clone()),
            Some(secondary_size) => {
                if primary_size == secondary_size {
                    let primary_hash = hash(primary, path, *primary_size)?;
                    let secondary_hash = hash(secondary, path, *secondary_size)?;
                    if primary_hash.is_some() && primary_hash == secondary_hash {
                        report.files += 1;
                        report.bytes += *primary_size;
                    } else {
                        report.differ.push(path.clone());
                    }
                } else {
                    report.differ.push(path.clone());
                }
            }
        }
    }
    for path in secondary_files.keys() {
        if !primary_files.contains_key(path) {
            report.only_secondary.push(path.clone());
        }
    }
    Ok(report)
}

/// How `copy_tree` runs.
#[derive(Debug, Clone, Copy)]
pub struct CopyOptions {
    pub dry_run: bool,
}

/// What `copy_tree` did.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CopyTreeReport {
    pub planned: Vec<String>,
    pub copied: Vec<String>,
    pub same: Vec<String>,
    pub kept_different: Vec<String>,
    pub bytes: u64,
    pub verified: bool,
}

/// Copy every file under `root` from `from` to `to`.
///
/// A file absent on `to` is planned; one present with the same size and SHA-256 is `same`; one
/// present and different is `kept_different` and is never written. With `dry_run` nothing is
/// written anywhere. Otherwise each planned file is streamed into `scratch`, its parent folders
/// are made with `mkcol`, and it is uploaded with `Precondition::Absent`; after the copy every
/// copied file is read back and re-hashed, and `verified` is true only when all match. There is
/// no delete here, and an unreachable cloud is `Err(Error::Unreachable)`.
pub fn copy_tree(
    from: &dyn Remote,
    to: &dyn Remote,
    root: &str,
    opts: &CopyOptions,
    scratch: &Path,
    progress: &mut dyn FnMut(&str),
) -> Result<CopyTreeReport> {
    let from_files = walk(from, root)?;
    let to_files = walk(to, root)?;
    let mut report = CopyTreeReport::default();
    let mut planned: Vec<(String, u64)> = Vec::new();
    for (path, from_size) in &from_files {
        match to_files.get(path) {
            None => {
                report.planned.push(path.clone());
                planned.push((path.clone(), *from_size));
            }
            Some(to_size) => {
                if from_size == to_size {
                    let from_hash = hash(from, path, *from_size)?;
                    let to_hash = hash(to, path, *to_size)?;
                    if from_hash.is_some() && from_hash == to_hash {
                        report.same.push(path.clone());
                    } else {
                        report.kept_different.push(path.clone());
                    }
                } else {
                    report.kept_different.push(path.clone());
                }
            }
        }
    }
    if opts.dry_run {
        return Ok(report);
    }
    let mut verified = true;
    for (path, size) in &planned {
        progress(path.as_str());
        let scratch_path = scratch.join(hash_bytes(path.as_bytes()));
        let handle = File::create(&scratch_path)?;
        let mut writer = HashingWriter::new(BufWriter::new(handle));
        from.get_to(path, &mut writer, *size)?;
        let (mut buffered, from_hash) = writer.finish();
        buffered.flush()?;
        if let Some(parent) = parent_of(path) {
            ensure_dir(to, parent)?;
        }
        let mut file = File::open(&scratch_path)?;
        to.put_file(path, &mut file, *size, &Precondition::Absent)?;
        report.copied.push(path.clone());
        report.bytes += *size;
        let mut sink = HashingWriter::new(std::io::sink());
        match to.get_to(path, &mut sink, *size) {
            Ok(_) => {
                if sink.finish().1 != from_hash {
                    verified = false;
                }
            }
            Err(Error::TooLarge(_)) => verified = false,
            Err(error) => return Err(error),
        }
    }
    report.verified = verified;
    Ok(report)
}

/// Every file under `root`, as a full remote path to its size. A folder missing on the cloud
/// (`Error::NotFound`) is empty; any other listing error propagates. Sorted by path.
fn walk(remote: &dyn Remote, root: &str) -> Result<BTreeMap<String, u64>> {
    let mut files = BTreeMap::new();
    let mut stack = vec![root.to_string()];
    while let Some(dir) = stack.pop() {
        let entries = match remote.list(&dir) {
            Ok(entries) => entries,
            Err(Error::NotFound(_)) => continue,
            Err(error) => return Err(error),
        };
        for entry in entries {
            let path = join(&dir, &entry.name);
            if entry.is_dir {
                stack.push(path);
            } else {
                files.insert(path, entry.size);
            }
        }
    }
    Ok(files)
}

/// SHA-256 of a remote file, streamed through `Remote::get_to` and bounded by `size`; `None`
/// when the cloud answers with more bytes than `size` (a size mismatch).
fn hash(remote: &dyn Remote, path: &str, size: u64) -> Result<Option<String>> {
    let mut sink = HashingWriter::new(std::io::sink());
    match remote.get_to(path, &mut sink, size) {
        Ok(_) => Ok(Some(sink.finish().1)),
        Err(Error::TooLarge(_)) => Ok(None),
        Err(error) => Err(error),
    }
}

fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_string()
    } else {
        format!("{dir}/{name}")
    }
}

fn parent_of(path: &str) -> Option<&str> {
    path.rsplit_once('/').map(|(parent, _)| parent)
}
