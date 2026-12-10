//! Titles whose saves must not be synced.
//!
//! The list is from dwalker109/cloudpoint (MIT, Copyright (c) 2026 dwalker109),
//! `cloudpoint_app/Cargo.toml` `[package.metadata.cargo-3ds] skip`, at commit
//! 51a71d61b107fa92ed014f0b05f8a7c006f7f851, with Cloudpoint's reasons kept.

/// A title that must not be synced, and why, in words the console app can show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Skipped {
    pub title_id: u64,
    pub reason: &'static str,
}

const NETPASS: &str = "it keeps its downloads in extdata for SpotPass";
const SMM: &str = "its saves are locked to the console that made them";

/// The titles never synced.
pub const SKIPPED: &[Skipped] = &[
    // NetPass: uses extdata for SpotPass download.
    Skipped {
        title_id: 0x0004_0000_0F65_7400,
        reason: NETPASS,
    },
    // SMM (Cloudpoint's name): locks saves to the originating movable.sed.
    Skipped {
        title_id: 0x0004_0000_001A_0300,
        reason: SMM,
    },
    Skipped {
        title_id: 0x0004_0000_001A_0400,
        reason: SMM,
    },
    Skipped {
        title_id: 0x0004_0000_001A_0500,
        reason: SMM,
    },
    Skipped {
        title_id: 0x0004_0000_001B_B800,
        reason: SMM,
    },
];

/// Why `title_id` is never synced, or `None` when it may be.
pub fn skipped(title_id: u64) -> Option<&'static Skipped> {
    SKIPPED.iter().find(|s| s.title_id == title_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listed_titles_are_skipped_with_a_reason() {
        let s = skipped(0x0004_0000_001A_0300).expect("listed");
        assert_eq!(s.reason, SMM);
        assert!(skipped(0x0004_0000_0F65_7400).is_some());
    }

    #[test]
    fn other_titles_are_not() {
        assert!(skipped(0x0004_0000_0017_E100).is_none());
        assert!(skipped(0).is_none());
    }
}
