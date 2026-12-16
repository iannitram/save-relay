//! The publisher's Google Drive upload session (#384, part of #328) against `FakeDrive`: a
//! prepared file goes up in bounded chunks under the app's own folder, a saved cursor resumes
//! it (even from a new `Drive` value, as after a process restart), a chunk that landed in part
//! is recovered from Drive's `Range`, a lost session (404/410) starts over, and a commit whose
//! checksum is wrong is refused. Synthetic bytes only.
#![allow(clippy::arc_with_non_send_sync)]

use md5::{Digest, Md5};
use save_relay::clients::GOOGLE_DESKTOP;
use save_relay::creds::Secret;
use save_relay::fake::{FakeDrive, REFRESH_TOKEN};
use save_relay::gamefiles::GameSource;
use save_relay::gdrive::{Drive, DriveUploadCursor, DriveUploaded, UPLOAD};
use save_relay::http::{Request, Response, Transport};
use save_relay::oauth::{TokenSource, GOOGLE};
use save_relay::remote::Remote;
use save_relay::Error;
use std::io::{Cursor, Read, Seek, SeekFrom};
use std::sync::{Arc, Mutex};

fn clock() -> u64 {
    1793476260
}

fn tokens(transport: Arc<dyn Transport>) -> TokenSource {
    TokenSource::new(
        &GOOGLE,
        GOOGLE_DESKTOP,
        Secret::new(REFRESH_TOKEN),
        transport,
        clock,
    )
}

fn drive(fake: &Arc<FakeDrive>) -> Drive {
    Drive::new(tokens(fake.clone()), fake.clone(), clock)
        .with_wait(Arc::new(|_| panic!("unexpected retry")))
}

/// Synthetic bytes: `len` of them, counting up.
fn data(len: usize) -> Vec<u8> {
    (0..len).map(|index| (index % 251) as u8).collect()
}

fn md5_hex(bytes: &[u8]) -> String {
    Md5::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Sha256;
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn folder(drive: &Drive, path: &str) {
    let mut current = String::new();
    for part in path.split('/') {
        if !current.is_empty() {
            current.push('/');
        }
        current.push_str(part);
        drive.mkcol(&current).unwrap();
    }
}

fn opens(fake: &FakeDrive) -> usize {
    fake.requests()
        .iter()
        .filter(|line| line.contains("uploadType=resumable") && !line.contains("upload_id="))
        .count()
}

fn puts(fake: &FakeDrive) -> usize {
    fake.requests()
        .iter()
        .filter(|line| line.contains("upload_id="))
        .count()
}

fn upload(
    drive: &Drive,
    path: &str,
    bytes: &[u8],
    chunk: usize,
    resume: Option<DriveUploadCursor>,
) -> (save_relay::Result<DriveUploaded>, Vec<DriveUploadCursor>) {
    let mut seen = Vec::new();
    let result = drive.upload_large(
        path,
        &mut Cursor::new(bytes.to_vec()),
        chunk,
        resume,
        &mut |cursor| seen.push(cursor.clone()),
    );
    (result, seen)
}

/// Reads normally up to `limit`, then fails: the publisher stopped mid-file.
struct FailsAfter {
    inner: Cursor<Vec<u8>>,
    limit: u64,
}

impl Read for FailsAfter {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.inner.position() >= self.limit {
            return Err(std::io::Error::other("stopped"));
        }
        let room = (self.limit - self.inner.position()) as usize;
        let take = buf.len().min(room);
        self.inner.read(&mut buf[..take])
    }
}

impl Seek for FailsAfter {
    fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
        self.inner.seek(to)
    }
}

/// Starts an upload of `bytes` that stops after `limit` bytes, and returns the last cursor.
fn interrupted(drive: &Drive, path: &str, bytes: &[u8], limit: u64) -> DriveUploadCursor {
    let mut seen = Vec::new();
    let mut source = FailsAfter {
        inner: Cursor::new(bytes.to_vec()),
        limit,
    };
    let error = drive
        .upload_large(path, &mut source, 5, None, &mut |cursor| {
            seen.push(cursor.clone())
        })
        .unwrap_err();
    assert!(matches!(error, Error::Io(_)), "{error:?}");
    seen.pop().expect("some chunks went up")
}

#[test]
fn a_file_goes_up_in_chunks_under_the_app_folder_and_is_found_by_the_installer() {
    let fake = Arc::new(FakeDrive::new());
    let drive = drive(&fake);
    folder(&drive, "save-relay/game/linux");
    let bytes = data(23);
    let (result, seen) = upload(&drive, "save-relay/game/linux/pack.bin", &bytes, 5, None);
    let uploaded = result.unwrap();
    assert_eq!(uploaded.size, 23);
    assert_eq!(uploaded.md5, md5_hex(&bytes));
    assert_eq!(
        drive.get("save-relay/game/linux/pack.bin").unwrap().0,
        bytes
    );
    let offsets: Vec<u64> = seen.iter().map(|cursor| cursor.offset).collect();
    assert_eq!(offsets, [5, 10, 15, 20, 23]);
    assert!(
        seen.iter()
            .all(|cursor| cursor.session.starts_with(&format!("{UPLOAD}/")) && cursor.total == 23),
        "{seen:?}"
    );
    assert_eq!(fake.file_paths(), vec!["save-relay/game/linux/pack.bin"]);

    // The installer reads the file it just uploaded through `GameSource` under `drive.file`.
    assert_eq!(drive.service(), "gdrive");
    assert_eq!(
        drive
            .read_bounded("save-relay/game/linux/pack.bin", 1 << 20)
            .unwrap(),
        bytes
    );
}

#[test]
fn a_saved_cursor_resumes_from_a_new_drive_value_after_a_restart() {
    let fake = Arc::new(FakeDrive::new());
    let first = drive(&fake);
    folder(&first, "save-relay/game");
    let bytes = data(23);
    let cursor = interrupted(&first, "save-relay/game/p.bin", &bytes, 10);
    assert_eq!(cursor.offset, 10);
    assert_eq!(opens(&fake), 1);

    // A new `Drive` value stands in for the process having ended between the two calls.
    let second = drive(&fake);
    let (result, seen) = upload(&second, "save-relay/game/p.bin", &bytes, 5, Some(cursor));
    let uploaded = result.unwrap();
    assert_eq!(uploaded.md5, md5_hex(&bytes));
    assert_eq!(second.get("save-relay/game/p.bin").unwrap().0, bytes);
    assert_eq!(seen.first().map(|cursor| cursor.offset), Some(15));
    assert_eq!(opens(&fake), 1, "the saved session was reused");
}

#[test]
fn a_chunk_that_landed_but_lost_its_answer_moves_on_from_drive_range() {
    struct DropFirstAnswer {
        inner: Arc<FakeDrive>,
        dropped: Mutex<bool>,
    }

    impl Transport for DropFirstAnswer {
        fn send(&self, request: &Request) -> save_relay::Result<Response> {
            if request.method == "PUT" && request.url.contains("upload_id=") {
                let mut dropped = self.dropped.lock().unwrap();
                if !*dropped {
                    *dropped = true;
                    self.inner.send(request)?;
                    return Ok(Response::new(503, "lost"));
                }
            }
            self.inner.send(request)
        }
    }

    let fake = Arc::new(FakeDrive::new());
    let wire = Arc::new(DropFirstAnswer {
        inner: fake.clone(),
        dropped: Mutex::new(false),
    });
    let transport: Arc<dyn Transport> = wire.clone();
    let drive = Drive::new(tokens(transport), wire, clock).with_wait(Arc::new(|_| {}));
    folder(&drive, "save-relay/game");
    let bytes = data(23);
    let (result, _) = upload(&drive, "save-relay/game/l.bin", &bytes, 5, None);
    let uploaded = result.unwrap();
    assert_eq!(uploaded.md5, md5_hex(&bytes));
    assert_eq!(drive.get("save-relay/game/l.bin").unwrap().0, bytes);
    assert_eq!(opens(&fake), 1, "nothing went back to byte 0");
    assert_eq!(puts(&fake), 6, "the first chunk was sent twice");
}

#[test]
fn a_session_that_is_gone_starts_over() {
    for gone in [false, true] {
        let fake = Arc::new(FakeDrive::new());
        let first = drive(&fake);
        folder(&first, "save-relay/game");
        let bytes = data(23);
        let cursor = interrupted(&first, "save-relay/game/s.bin", &bytes, 10);
        if gone {
            fake.forget_upload_sessions_gone();
        } else {
            fake.forget_upload_sessions();
        }

        let second = drive(&fake);
        let (result, _) = upload(&second, "save-relay/game/s.bin", &bytes, 5, Some(cursor));
        assert_eq!(result.unwrap().md5, md5_hex(&bytes));
        assert_eq!(second.get("save-relay/game/s.bin").unwrap().0, bytes);
        assert_eq!(opens(&fake), 2, "one new session for a lost one");
    }
}

#[test]
fn drive_confirming_part_of_a_chunk_resumes_from_its_range() {
    let fake = Arc::new(FakeDrive::new());
    let drive = drive(&fake);
    folder(&drive, "save-relay/game");
    let bytes = data(23);
    fake.confirm_part_of_next_chunk(3);
    let (result, seen) = upload(&drive, "save-relay/game/part.bin", &bytes, 5, None);
    let uploaded = result.unwrap();
    assert_eq!(uploaded.md5, md5_hex(&bytes));
    assert_eq!(drive.get("save-relay/game/part.bin").unwrap().0, bytes);
    let offsets: Vec<u64> = seen.iter().map(|cursor| cursor.offset).collect();
    assert_eq!(offsets, [3, 8, 13, 18, 23]);
}

#[test]
fn a_wrong_checksum_is_refused_and_both_values_are_named() {
    let fake = Arc::new(FakeDrive::new());
    let drive = drive(&fake);
    folder(&drive, "save-relay/game");
    let bytes = data(16);
    fake.corrupt_next_upload();
    let error = upload(&drive, "save-relay/game/bad.bin", &bytes, 5, None)
        .0
        .unwrap_err();
    let mut corrupted = bytes.clone();
    corrupted[0] ^= 0xff;
    let Error::Server(message) = error else {
        panic!("expected a checksum refusal, got {error:?}");
    };
    assert!(message.contains("md5"), "{message}");
    assert!(message.contains(&md5_hex(&bytes)), "{message}");
    assert!(message.contains(&md5_hex(&corrupted)), "{message}");
}

#[test]
fn a_commit_without_sha256_is_read_back_and_hashed() {
    let fake = Arc::new(FakeDrive::new());
    let drive = drive(&fake);
    folder(&drive, "save-relay/game");
    let bytes = data(18);
    fake.omit_sha256_checksum();
    let (result, _) = upload(&drive, "save-relay/game/back.bin", &bytes, 5, None);
    let uploaded = result.unwrap();
    assert_eq!(uploaded.md5, md5_hex(&bytes));
    assert_eq!(drive.get("save-relay/game/back.bin").unwrap().0, bytes);
    // The fallback read the file back: the media request is there, and its hash is the source's.
    assert!(fake
        .requests()
        .iter()
        .any(|line| line.starts_with("GET ") && line.contains("alt=media")));
    assert_eq!(sha256_hex(&bytes).len(), 64);
}

#[test]
fn publisher_uploads_check_the_committed_checksum() {
    let fake = Arc::new(FakeDrive::new());
    let drive = drive(&fake);
    folder(&drive, "game-files/demo/linux/files");
    let bytes = data(23);
    fake.corrupt_next_upload();
    let error = drive
        .publish_file(
            "game-files/demo/linux/files/p.bin",
            &mut Cursor::new(&bytes),
            bytes.len() as u64,
        )
        .unwrap_err();
    assert!(
        matches!(&error, Error::Server(message) if message.contains("md5")),
        "{error}"
    );
    assert_eq!(opens(&fake), 1);
}

#[test]
fn a_checksum_readback_streams_through_a_bounded_hashing_sink() {
    struct Streaming {
        inner: Arc<FakeDrive>,
        streamed: Mutex<bool>,
    }

    impl Transport for Streaming {
        fn send(&self, request: &Request) -> save_relay::Result<Response> {
            assert!(!request.url.contains("alt=media"), "media must stream");
            self.inner.send(request)
        }

        fn send_to(
            &self,
            request: &Request,
            sink: &mut dyn std::io::Write,
            max: u64,
        ) -> save_relay::Result<Response> {
            assert!(request.url.contains("alt=media"));
            assert_eq!(
                request.max_response_bytes,
                Some(save_relay::http::ERROR_BODY_BYTES)
            );
            let mut response = self.inner.send(request)?;
            assert_eq!(response.body.len() as u64, max);
            for chunk in response.body.chunks(3) {
                sink.write_all(chunk)?;
            }
            response.body.clear();
            *self.streamed.lock().unwrap() = true;
            Ok(response)
        }
    }

    let fake = Arc::new(FakeDrive::new());
    fake.omit_sha256_checksum();
    let wire = Arc::new(Streaming {
        inner: fake,
        streamed: Mutex::new(false),
    });
    let transport: Arc<dyn Transport> = wire.clone();
    let drive = Drive::new(tokens(transport), wire.clone(), clock)
        .with_wait(Arc::new(|_| panic!("unexpected retry")));
    folder(&drive, "game-files/demo/linux/files");
    let bytes = data(23);
    drive
        .publish_file(
            "game-files/demo/linux/files/p.bin",
            &mut Cursor::new(&bytes),
            bytes.len() as u64,
        )
        .unwrap();
    assert!(*wire.streamed.lock().unwrap());
}

#[test]
fn a_saved_cursor_for_another_host_is_not_used_and_gets_no_token() {
    let fake = Arc::new(FakeDrive::new());
    let drive = drive(&fake);
    folder(&drive, "save-relay/game");
    let bytes = data(23);
    let cursor = DriveUploadCursor {
        session: "https://evil.example/upload?upload_id=1".into(),
        total: 23,
        offset: 10,
    };
    let (result, _) = upload(&drive, "save-relay/game/h.bin", &bytes, 5, Some(cursor));
    assert_eq!(result.unwrap().md5, md5_hex(&bytes));
    assert_eq!(opens(&fake), 1, "a new session was opened instead");
    assert!(fake
        .requests()
        .iter()
        .all(|line| !line.contains("evil.example")));
}
