//! Reading the title id out of the start of a CIA, so the console target can refuse a CIA that is
//! not the title `install.json` named before anything reaches the install service.
//!
//! Kept outside the `#[cfg(target_os = "horizon")]` gate so host tests check it without
//! devkitPro. A CIA is: a header (size at offset 0), the certificate chain, the ticket, the TMD,
//! then the content, each part padded to 64 bytes. The TMD starts with a signature whose size
//! depends on its type, then a header holding the title id (big endian) at offset 0x4C.

/// How many bytes of the CIA's start are enough for any signature type (header, certificates,
/// ticket, then the TMD's title id), and the most this module ever asks to be held.
pub(crate) const MAX_PREFIX: usize = 64 * 1024;

/// The answer for the bytes seen so far.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Prefix {
    /// Not enough bytes yet: hold the data and ask again with at least this many.
    Need(usize),
    /// The CIA's own title id.
    TitleId(u64),
    /// Not a CIA this module can read.
    Unreadable,
}

fn align64(n: u64) -> Option<u64> {
    n.checked_add(63).map(|v| v & !63)
}

fn le32(bytes: &[u8], at: usize) -> Option<u64> {
    let raw: [u8; 4] = bytes.get(at..at + 4)?.try_into().ok()?;
    Some(u64::from(u32::from_le_bytes(raw)))
}

/// The TMD's signature block size (the signature plus its padding) for a signature type.
fn signature_block(sig_type: u32) -> Option<u64> {
    match sig_type {
        0x0001_0000 | 0x0001_0003 => Some(0x200 + 0x3C),
        0x0001_0001 | 0x0001_0004 => Some(0x100 + 0x3C),
        0x0001_0002 | 0x0001_0005 => Some(0x3C + 0x40),
        _ => None,
    }
}

/// Read the title id from the start of a CIA.
pub(crate) fn title_id(prefix: &[u8]) -> Prefix {
    // The header's own size, certificate chain size, ticket size are at 0, 8 and 0xC.
    let (Some(header), Some(certs), Some(ticket)) =
        (le32(prefix, 0), le32(prefix, 8), le32(prefix, 0xC))
    else {
        return Prefix::Need(0x10);
    };
    // The header is at least its own fixed fields long.
    if header < 0x20 {
        return Prefix::Unreadable;
    }
    let tmd_start = (|| {
        align64(header)?
            .checked_add(align64(certs)?)?
            .checked_add(align64(ticket)?)
    })();
    let Some(tmd_start) = tmd_start else {
        return Prefix::Unreadable;
    };
    // A real CIA's start is a few KiB; a size claiming more is not worth holding.
    if tmd_start > (MAX_PREFIX - 0x600) as u64 {
        return Prefix::Unreadable;
    }
    let tmd_start = tmd_start as usize;
    let Some(sig_raw) = prefix.get(tmd_start..tmd_start + 4) else {
        return Prefix::Need(tmd_start + 4);
    };
    let sig_type = u32::from_be_bytes([sig_raw[0], sig_raw[1], sig_raw[2], sig_raw[3]]);
    let Some(block) = signature_block(sig_type) else {
        return Prefix::Unreadable;
    };
    let id_at = tmd_start + 4 + block as usize + 0x4C;
    let Some(id_raw) = prefix.get(id_at..id_at + 8) else {
        return Prefix::Need(id_at + 8);
    };
    let mut id = [0u8; 8];
    id.copy_from_slice(id_raw);
    Prefix::TitleId(u64::from_be_bytes(id))
}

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
