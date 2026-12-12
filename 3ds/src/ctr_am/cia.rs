//! Reading the title id out of the start of a CIA, so the console target can refuse a CIA that is
//! not the title `install.json` named before anything reaches the install service.
//!
//! Shared from [`save_relay::threeds::cia`] (#778) and kept outside the
//! `#[cfg(target_os = "horizon")]` gate so host tests in `3ds/` check the re-export without
//! devkitPro.

#[cfg_attr(not(target_os = "horizon"), allow(unused_imports))]
pub(crate) use save_relay::threeds::cia::{title_id, Prefix, MAX_PREFIX};

#[cfg(test)]
mod tests {
    use super::*;

    fn tmd_start(certs: u32, ticket: u32) -> usize {
        let align = |n: usize| (n + 63) & !63;
        align(0x2020) + align(certs as usize) + align(ticket as usize)
    }

    /// A CIA start with a 0x2020 header, then `certs` and `ticket` bytes, then a TMD whose
    /// signature is `sig_type` with `block` bytes, then the header up to and including the id.
    fn cia(sig_type: u32, block: usize, id: u64, certs: u32, ticket: u32) -> Vec<u8> {
        let mut out = vec![0u8; tmd_start(certs, ticket)];
        out[0..4].copy_from_slice(&0x2020u32.to_le_bytes());
        out[8..12].copy_from_slice(&certs.to_le_bytes());
        out[12..16].copy_from_slice(&ticket.to_le_bytes());
        out.extend_from_slice(&sig_type.to_be_bytes());
        out.resize(out.len() + block, 0);
        out.resize(out.len() + 0x4C, 0);
        out.extend_from_slice(&id.to_be_bytes());
        out
    }

    #[test]
    fn the_title_id_is_read_for_each_signature_type() {
        for (sig, block) in [
            (0x0001_0000, 0x23C),
            (0x0001_0001, 0x13C),
            (0x0001_0002, 0x7C),
            (0x0001_0003, 0x23C),
            (0x0001_0004, 0x13C),
            (0x0001_0005, 0x7C),
        ] {
            let bytes = cia(sig, block, 0x0004_0000_e123_4000, 0xA00, 0x350);
            assert_eq!(
                title_id(&bytes),
                Prefix::TitleId(0x0004_0000_e123_4000),
                "{sig:#x}"
            );
        }
    }

    #[test]
    fn a_short_prefix_asks_for_more_and_never_guesses() {
        let bytes = cia(0x0001_0004, 0x13C, 0x0004_0000_e123_4000, 0xA00, 0x350);
        assert_eq!(title_id(&bytes[..8]), Prefix::Need(0x10));
        let Prefix::Need(n) = title_id(&bytes[..0x2040]) else {
            panic!("expected Need");
        };
        assert!(n > 0x2040 && n <= bytes.len());
        assert_eq!(
            title_id(&bytes[..bytes.len() - 1]),
            Prefix::Need(bytes.len())
        );
    }

    #[test]
    fn nonsense_is_unreadable() {
        let mut bytes = cia(0x0001_0004, 0x13C, 1, 0xA00, 0x350);
        let tmd = tmd_start(0xA00, 0x350);
        bytes[tmd..tmd + 4].copy_from_slice(&0xDEAD_BEEFu32.to_be_bytes());
        assert_eq!(title_id(&bytes), Prefix::Unreadable);
        let mut small = vec![0u8; 0x20];
        small[0..4].copy_from_slice(&0x10u32.to_le_bytes());
        assert_eq!(title_id(&small), Prefix::Unreadable);
        let mut huge = vec![0u8; 0x20];
        huge[0..4].copy_from_slice(&u32::MAX.to_le_bytes());
        huge[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
        huge[12..16].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(title_id(&huge), Prefix::Unreadable);
    }
}
