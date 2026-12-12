//! Building blocks that keep a secret out of freed memory (K8). A `Vec` or `String` that grows
//! moves its bytes to a bigger allocation and frees the old one unwiped, so each helper here
//! either sizes its buffer once, before the first secret byte, or wipes the old buffer itself
//! when it has to grow:
//!
//! - `to_json`: JSON written into one buffer sized by a first pass that only counts bytes;
//! - `json_str`: a JSON string's text read from a borrowed `RawValue` into a buffer of the raw
//!   length, never through serde_json's own scratch buffer (which it grows, then frees unwiped,
//!   for any string with a `\` escape);
//! - `lossy_text`: bytes as text without `String::from_utf8_lossy`'s growing copy;
//! - `line`: a secret and its `\n` in one exact allocation (`format!` grows);
//! - `read_whole`: a file's bytes in one exact allocation, wiped when dropped;
//! - `read_wiping`: a reader's bytes, every outgrown buffer wiped before it is freed.

use super::Secret;
use serde::Serialize;
use serde_json::value::RawValue;
use std::io::{self, Read, Write};
use std::path::Path;
use zeroize::{Zeroize, Zeroizing};

#[cfg(test)]
std::thread_local! {
    /// How many outgrown buffers were wiped on this thread (a test marker).
    static GROWTH_WIPES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Count one outgrown buffer wiped (tests only).
fn wiped_one() {
    #[cfg(test)]
    GROWTH_WIPES.with(|count| count.set(count.get() + 1));
}

/// Counts the bytes written to it and keeps none of them.
struct Count(usize);

impl Write for Count {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.0 += data.len();
        Ok(data.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A buffer written into within its capacity. Should a write not fit, the bytes move to a larger
/// buffer and the old one is wiped before it is freed, so no growth leaves a copy behind.
struct WipingBuf {
    buf: Zeroizing<Vec<u8>>,
    /// How many times it had to grow (the tests check `to_json` never does).
    grown: usize,
}

impl Write for WipingBuf {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let need = self.buf.len().saturating_add(data.len());
        if need > self.buf.capacity() {
            let mut bigger = Zeroizing::new(Vec::with_capacity(need.max(self.buf.capacity() * 2)));
            bigger.extend_from_slice(&self.buf);
            // Dropping the old `Zeroizing` buffer wipes its whole capacity.
            drop(std::mem::replace(&mut self.buf, bigger));
            wiped_one();
            self.grown += 1;
        }
        self.buf.extend_from_slice(data);
        Ok(data.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// `value` as compact JSON (what `serde_json::to_vec` writes) in one buffer of exactly its
/// length, wiped when dropped: a first pass counts the bytes, the second writes them.
pub(crate) fn to_json<T: Serialize + ?Sized>(value: &T) -> serde_json::Result<Zeroizing<Vec<u8>>> {
    to_json_counted(value).map(|(bytes, _)| bytes)
}

fn to_json_counted<T: Serialize + ?Sized>(
    value: &T,
) -> serde_json::Result<(Zeroizing<Vec<u8>>, usize)> {
    let mut count = Count(0);
    serde_json::to_writer(&mut count, value)?;
    let mut out = WipingBuf {
        buf: Zeroizing::new(Vec::with_capacity(count.0)),
        grown: 0,
    };
    serde_json::to_writer(&mut out, value)?;
    let grown = out.grown;
    Ok((out.buf, grown))
}

/// JSON bytes (from `to_json`) as a `Secret`, moved, not copied. `None` (the bytes wiped) when
/// they are not UTF-8, which serde_json never writes.
pub(crate) fn secret_from_json_bytes(mut bytes: Zeroizing<Vec<u8>>) -> Option<Secret> {
    match String::from_utf8(std::mem::take(&mut *bytes)) {
        Ok(text) => Some(Secret::new(text)),
        Err(error) => {
            drop(Zeroizing::new(error.into_bytes()));
            None
        }
    }
}

/// The text of the JSON string `raw` (a `&RawValue` borrowed from the input, so serde_json made
/// no copy of it), unescaped into one buffer of the raw length: unescaping never lengthens a
/// string (`\"` is 2 bytes for 1, `\uXXXX` 6 for at most 3, a surrogate pair 12 for 4), so it
/// never grows. `None` when `raw` is not a string or holds an escape JSON does not allow.
pub(crate) fn json_str(raw: &RawValue) -> Option<Zeroizing<String>> {
    fn hex4(digits: &[u8]) -> Option<u32> {
        let text = std::str::from_utf8(digits).ok()?;
        if text.len() != 4 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        u32::from_str_radix(text, 16).ok()
    }

    let inner = raw.get().strip_prefix('"')?.strip_suffix('"')?.as_bytes();
    let mut out = Zeroizing::new(Vec::with_capacity(inner.len()));
    let room = out.capacity();
    let mut i = 0;
    while i < inner.len() {
        let byte = inner[i];
        if byte != b'\\' {
            out.push(byte);
            i += 1;
            continue;
        }
        let escape = *inner.get(i + 1)?;
        i += 2;
        let plain = match escape {
            b'"' => b'"',
            b'\\' => b'\\',
            b'/' => b'/',
            b'b' => 0x08,
            b'f' => 0x0c,
            b'n' => b'\n',
            b'r' => b'\r',
            b't' => b'\t',
            b'u' => {
                let high = hex4(inner.get(i..i + 4)?)?;
                i += 4;
                let code = if (0xD800..0xDC00).contains(&high) {
                    if inner.get(i..i + 2)? != b"\\u" {
                        return None;
                    }
                    let low = hex4(inner.get(i + 2..i + 6)?)?;
                    i += 6;
                    if !(0xDC00..0xE000).contains(&low) {
                        return None;
                    }
                    0x10000 + ((high - 0xD800) << 10) + (low - 0xDC00)
                } else {
                    high
                };
                let mut utf8 = [0u8; 4];
                out.extend_from_slice(char::from_u32(code)?.encode_utf8(&mut utf8).as_bytes());
                utf8.zeroize();
                continue;
            }
            _ => return None,
        };
        out.push(plain);
    }
    debug_assert_eq!(out.capacity(), room, "never grew");
    match String::from_utf8(std::mem::take(&mut *out)) {
        Ok(text) => Some(Zeroizing::new(text)),
        Err(error) => {
            drop(Zeroizing::new(error.into_bytes()));
            None
        }
    }
}

/// `json_str` as a `Secret`, moved, not copied.
pub(crate) fn json_secret(raw: &RawValue) -> Option<Secret> {
    json_str(raw).map(|mut text| Secret::new(std::mem::take(&mut *text)))
}

/// `bytes` as text, each invalid sequence as U+FFFD (what `String::from_utf8_lossy` gives), in
/// one buffer: the exact length when the bytes are UTF-8, else room for the worst case (3 bytes
/// for each input byte), so it never grows. Wiped when dropped.
pub(crate) fn lossy_text(bytes: &[u8]) -> Zeroizing<String> {
    if let Ok(text) = std::str::from_utf8(bytes) {
        return Zeroizing::new(text.to_owned());
    }
    let mut out = Zeroizing::new(String::with_capacity(bytes.len().saturating_mul(3)));
    for chunk in bytes.utf8_chunks() {
        out.push_str(chunk.valid());
        if !chunk.invalid().is_empty() {
            out.push(char::REPLACEMENT_CHARACTER);
        }
    }
    out
}

/// `text` and a `\n` in one exact allocation, wiped when dropped (`format!("{text}\n")` starts
/// small and grows).
pub(crate) fn line(text: &str) -> Zeroizing<String> {
    let mut out = Zeroizing::new(String::with_capacity(text.len() + 1));
    out.push_str(text);
    out.push('\n');
    out
}

/// The whole file in one buffer of its size, wiped when dropped (`std::fs::read` sizes its
/// buffer from the same length but grows it should the file be longer); `None` when there is no
/// file. A file that changes length while it is read is an error.
pub(crate) fn read_whole(path: &Path) -> io::Result<Option<Zeroizing<Vec<u8>>>> {
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let length = usize::try_from(file.metadata()?.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "file is too large"))?;
    let mut bytes = Zeroizing::new(vec![0u8; length]);
    file.read_exact(&mut bytes)?;
    let mut more = Zeroizing::new([0u8; 1]);
    loop {
        match file.read(&mut more[..]) {
            Ok(0) => return Ok(Some(bytes)),
            Ok(_) => return Err(io::Error::other("file grew while it was read")),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
}

/// Every byte `reader` gives until its end, read straight into the buffer's spare room; a full
/// buffer moves to one twice its size and the old one is wiped before it is freed (`read_to_end`
/// frees it unwiped), so an answer that carries tokens leaves no copy behind. The returned buffer
/// is the caller's to wipe. On an error the bytes read so far are wiped.
#[cfg_attr(not(feature = "http"), allow(dead_code))]
pub(crate) fn read_wiping(mut reader: impl Read) -> io::Result<Vec<u8>> {
    let mut body: Vec<u8> = Vec::new();
    loop {
        if body.len() == body.capacity() {
            let mut bigger = Vec::with_capacity(body.capacity().max(4096) * 2);
            bigger.extend_from_slice(&body);
            body.zeroize();
            wiped_one();
            body = bigger;
        }
        let filled = body.len();
        // Within the capacity, so this never reallocates.
        body.resize(body.capacity(), 0);
        match reader.read(&mut body[filled..]) {
            Ok(0) => {
                body.truncate(filled);
                return Ok(body);
            }
            Ok(n) => body.truncate(filled + n),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => body.truncate(filled),
            Err(error) => {
                body.zeroize();
                return Err(error);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn raw(json: &str) -> &RawValue {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn to_json_writes_what_serde_json_writes_in_one_exact_buffer() {
        let mut logins = BTreeMap::new();
        for i in 0..40 {
            logins.insert(
                format!("user{i}@cloud.example.org"),
                format!("refresh-\"token\"\\{i}\u{1}-{}", "x".repeat(i * 13)),
            );
        }
        let (bytes, grown) = to_json_counted(&logins).unwrap();
        assert_eq!(&bytes[..], &serde_json::to_vec(&logins).unwrap()[..]);
        assert_eq!(bytes.capacity(), bytes.len(), "sized once, exactly");
        assert_eq!(grown, 0, "never grew");
    }

    #[test]
    fn json_bytes_become_a_secret_without_a_copy() {
        let bytes = to_json(&("a\"b", 7)).unwrap();
        let pointer = bytes.as_ptr();
        let secret = secret_from_json_bytes(bytes).unwrap();
        assert_eq!(secret.expose(), r#"["a\"b",7]"#);
        assert_eq!(secret.0.as_ptr(), pointer, "the same allocation, moved");
        assert_eq!(secret.0.capacity(), secret.0.len(), "exact");
    }

    #[test]
    fn a_wiping_buffer_that_must_grow_wipes_what_it_leaves() {
        GROWTH_WIPES.with(|count| count.set(0));
        // Driven past its capacity on purpose: it still ends with every byte, in order.
        let mut out = WipingBuf {
            buf: Zeroizing::new(Vec::with_capacity(2)),
            grown: 0,
        };
        for chunk in [&b"abc"[..], b"defgh", b"ijklmnopqrstuvwxyz"] {
            out.write_all(chunk).unwrap();
        }
        let before = GROWTH_WIPES.with(|count| count.get());
        assert_eq!(&out.buf[..], b"abcdefghijklmnopqrstuvwxyz");
        assert!(out.grown >= 2);
        assert_eq!(before, out.grown, "every outgrown buffer was wiped");
    }

    #[test]
    fn json_str_unescapes_in_place_of_serde_json() {
        for text in [
            "plain-token_1//0gAbc.def",
            "with \"quotes\" and \\ backslash / slash",
            "controls \u{1}\u{8}\u{c}\n\r\t",
            "unicode é ✓ 😀",
            "",
        ] {
            let json = serde_json::to_string(text).unwrap();
            let got = json_str(raw(&json)).unwrap();
            assert_eq!(got.as_str(), text);
            assert!(got.capacity() <= json.len());
        }
        // Escapes serde_json itself never writes, but a server may.
        let got = json_str(raw(r#""a\/b\u00e9\ud83d\ude00\u0041""#)).unwrap();
        assert_eq!(got.as_str(), "a/bé😀A");
        assert_eq!(got.capacity(), r#"a\/b\u00e9\ud83d\ude00\u0041"#.len());
        // Not a string, or a lone surrogate: none.
        for json in ["7", "null", "{}", r#""\ud83d""#, r#""\ude00x""#] {
            assert!(json_str(raw(json)).is_none(), "{json}");
        }
        assert_eq!(json_secret(raw(r#""t\"k""#)).unwrap().expose(), "t\"k");
    }

    #[test]
    fn lossy_text_matches_the_standard_library_without_growing() {
        for bytes in [&b"all text"[..], b"bad \xff\xfe bytes \xc3", b"\xff", b""] {
            let got = lossy_text(bytes);
            assert_eq!(got.as_str(), String::from_utf8_lossy(bytes));
            assert!(got.len() <= got.capacity());
            let room = if std::str::from_utf8(bytes).is_ok() {
                bytes.len()
            } else {
                bytes.len() * 3
            };
            assert_eq!(got.capacity(), room, "sized once");
        }
    }

    #[test]
    fn line_is_one_exact_allocation() {
        let got = line("app-password");
        assert_eq!(got.as_str(), "app-password\n");
        assert_eq!(got.capacity(), got.len());
    }

    #[test]
    fn read_whole_reads_into_one_exact_buffer() {
        struct TempFile(std::path::PathBuf);
        impl Drop for TempFile {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let file = TempFile(std::env::temp_dir().join(format!(
            "save-relay-read-whole-{}-{}.bin",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        )));
        let _ = std::fs::remove_file(&file.0);
        assert!(read_whole(&file.0).unwrap().is_none());
        let data = b"{\"k\":\"secret-value\"}";
        std::fs::write(&file.0, data).unwrap();
        let got = read_whole(&file.0).unwrap().unwrap();
        assert_eq!(&got[..], data);
        assert_eq!(got.capacity(), got.len());
    }

    #[test]
    fn read_wiping_reads_everything_and_its_errors_wipe() {
        let data: Vec<u8> = (0..50_000u32).map(|i| i as u8).collect();
        GROWTH_WIPES.with(|count| count.set(0));
        assert_eq!(read_wiping(&data[..]).unwrap(), data);
        // 0 -> 8 KiB -> 16 -> 32 -> 64: every buffer it left behind was wiped first.
        assert_eq!(GROWTH_WIPES.with(|count| count.get()), 4);
        assert_eq!(read_wiping(&data[..10]).unwrap(), &data[..10]);
        assert!(read_wiping(&b""[..]).unwrap().is_empty());
        assert_eq!(read_wiping((&data[..]).take(9000)).unwrap(), &data[..9000]);

        struct Fails(usize);
        impl Read for Fails {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if self.0 == 0 {
                    return Err(io::Error::other("gone"));
                }
                self.0 -= 1;
                buf[0] = b'x';
                Ok(1)
            }
        }
        assert!(read_wiping(Fails(3)).is_err());
    }
}
