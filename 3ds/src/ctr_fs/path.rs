//! Target-independent path validation and helpers for [`super::ctr_fs`].
//!
//! Kept outside the `#[cfg(target_os = "horizon")]` gate so host tests check path validation,
//! directory-prefix construction, and extdata ID bounds without devkitPro.

use std::io::{Error, ErrorKind, Result};

/// Checks a single path component: must not be empty, `.`, `..`, non-ASCII, or contain a
/// separator or NUL.
pub(crate) fn check_segment(s: &str) -> Result<()> {
    if s.is_empty() || s == "." || s == ".." || !s.is_ascii() || s.contains(['/', '\\', '\0']) {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            format!("unsafe save path part: {s:?}"),
        ));
    }
    Ok(())
}

/// Checks an already-rooted archive path (`/` or `/a/b`): must be ASCII and contain no NUL.
pub(crate) fn validate_inner(inner: &str) -> Result<()> {
    if !inner.is_ascii() {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "save paths must be ASCII",
        ));
    }
    if inner.contains('\0') {
        return Err(Error::new(ErrorKind::InvalidInput, "a NUL in a save path"));
    }
    Ok(())
}

/// Converts a save-relay relative path (`a/b.bin`) to a validated archive path (`/a/b.bin`).
pub(crate) fn relative_to_inner(rel: &str) -> Result<String> {
    rel.split('/').try_for_each(check_segment)?;
    let inner = format!("/{rel}");
    validate_inner(&inner)?;
    Ok(inner)
}

/// Joins a directory path (`/` or `/sub`, never with a trailing slash for non-root dirs)
/// with a validated child entry name, returning the child path without a trailing slash.
pub(crate) fn join_dir_entry(dir: &str, name: &str) -> Result<String> {
    check_segment(name)?;
    let full = if dir == "/" {
        format!("/{name}")
    } else {
        format!("{dir}/{name}")
    };
    validate_inner(&full)?;
    Ok(full)
}

/// Returns each ancestor directory of an archive file path (`/a/b/save.bin` -> `["/a", "/a/b"]`),
/// without trailing slashes, as required by 3DS `FS_USER` `OpenDirectory` / `CreateDirectory`.
pub(crate) fn parent_dirs(inner: &str) -> Vec<&str> {
    inner
        .char_indices()
        .skip(1)
        .filter_map(|(i, c)| (c == '/').then_some(&inner[..i]))
        .collect()
}

/// Checks that an SD extdata ID fits in the low 32-bit word (`FS_Path` high word is 0).
pub(crate) fn extdata_low_id(extdata_id: u64) -> Result<u32> {
    u32::try_from(extdata_id).map_err(|_| {
        Error::new(
            ErrorKind::InvalidInput,
            format!("extdata_id {extdata_id:#x} exceeds 32 bits"),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_paths_are_validated_and_rooted() {
        assert_eq!(relative_to_inner("save.bin").unwrap(), "/save.bin");
        assert_eq!(relative_to_inner("a/b/save.bin").unwrap(), "/a/b/save.bin");
    }

    #[test]
    fn unsafe_relative_paths_are_rejected() {
        for bad in [
            "",
            "/",
            "/save.bin",
            "a/",
            "a//b",
            ".",
            "..",
            "a/./b",
            "a/../b",
            "a\\b",
            "a\0b",
            "caf\u{00e9}.bin",
        ] {
            assert!(
                relative_to_inner(bad).is_err(),
                "expected {bad:?} to be rejected"
            );
        }
    }

    #[test]
    fn parent_dirs_never_have_trailing_slashes() {
        assert_eq!(parent_dirs("/save.bin"), Vec::<&str>::new());
        assert_eq!(parent_dirs("/a/save.bin"), vec!["/a"]);
        assert_eq!(parent_dirs("/a/b/c/save.bin"), vec!["/a", "/a/b", "/a/b/c"]);
    }

    #[test]
    fn join_dir_entry_avoids_double_and_trailing_slashes() {
        assert_eq!(join_dir_entry("/", "save.bin").unwrap(), "/save.bin");
        assert_eq!(join_dir_entry("/", "sub").unwrap(), "/sub");
        assert_eq!(
            join_dir_entry("/sub", "slot1.dat").unwrap(),
            "/sub/slot1.dat"
        );
        assert_eq!(join_dir_entry("/sub", "nested").unwrap(), "/sub/nested");
        assert!(join_dir_entry("/", "..").is_err());
        assert!(join_dir_entry("/sub", "a/b").is_err());
    }

    #[test]
    fn extdata_low_id_rejects_high_bits() {
        assert_eq!(extdata_low_id(0x0000_17E1).unwrap(), 0x0000_17E1);
        assert_eq!(extdata_low_id(u32::MAX as u64).unwrap(), u32::MAX);
        assert!(extdata_low_id(1u64 << 32).is_err());
    }
}
