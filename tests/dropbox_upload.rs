//! The publisher's Dropbox upload session (#349, part of #328) against `FakeDropbox`: Dropbox's
//! content hash, the skip check, chunked uploads, resume from a cursor, a retried request that
//! had already landed, a lost session, conflicts on the commit, and a file that changed under
//! a resumed upload. Synthetic bytes only.

use save_relay::clients::Client;
use save_relay::creds::Secret;
use save_relay::dropbox::{content_hash, ContentHasher, Dropbox, UploadCursor, HASH_BLOCK};
use save_relay::fake::{FakeDropbox, REFRESH_TOKEN};
use save_relay::http::{Request, Response, Transport};
use save_relay::oauth::{TokenSource, DROPBOX};
use save_relay::remote::{Precondition, Remote};
use save_relay::Error;
use sha2::{Digest, Sha256};
use std::io::{Cursor, Read, Seek, SeekFrom};
use std::sync::{Arc, Mutex};

const APPEND: &str = "/2/files/upload_session/append_v2";
const FINISH: &str = "/2/files/upload_session/finish";

fn tokens(transport: Arc<dyn Transport>) -> TokenSource {
    TokenSource::new(
        &DROPBOX,
        Client {
            id: "test",
            secret: None,
        },
        Secret::new(REFRESH_TOKEN),
        transport,
        || 1000,
    )
}

fn setup() -> (Dropbox, Arc<FakeDropbox>) {
    let fake = Arc::new(FakeDropbox::new());
    // Retries never sleep in tests.
    let backend = Dropbox::with_sleep(tokens(fake.clone()), fake.clone(), |_| {});
    (backend, fake)
}

fn sha(bytes: &[u8]) -> Vec<u8> {
    Sha256::digest(bytes).to_vec()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Synthetic bytes: `len` of them, counting up.
fn data(len: usize) -> Vec<u8> {
    (0..len).map(|index| (index % 251) as u8).collect()
}

fn hash_of(bytes: &[u8]) -> String {
    content_hash(&mut &bytes[..]).unwrap().1
}

fn session_requests(fake: &FakeDropbox, endpoint: &str) -> usize {
    fake.requests()
        .iter()
        .filter(|line| line.ends_with(&format!("/files/upload_session/{endpoint}")))
        .count()
}

fn upload(
    backend: &Dropbox,
    path: &str,
    bytes: &[u8],
    pre: &Precondition,
    chunk: usize,
    resume: Option<UploadCursor>,
) -> (
    save_relay::Result<save_relay::dropbox::Uploaded>,
    Vec<UploadCursor>,
) {
    let mut seen = Vec::new();
    let result = backend.upload_large(
        path,
        &mut Cursor::new(bytes.to_vec()),
        pre,
        chunk,
        resume,
        &mut |cursor| seen.push(cursor.clone()),
    );
    (result, seen)
}

#[test]
fn content_hash_of_an_empty_file_is_the_hash_of_nothing() {
    assert_eq!(
        hash_of(b""),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
}

#[test]
fn content_hash_is_the_hash_of_the_block_hashes() {
    assert_eq!(hash_of(b"abc"), hex(&sha(&sha(b"abc"))));
    let one_block = data(HASH_BLOCK);
    assert_eq!(hash_of(&one_block), hex(&sha(&sha(&one_block))));
    let two = data(HASH_BLOCK + 1);
    let mut joined = sha(&two[..HASH_BLOCK]);
    joined.extend(sha(&two[HASH_BLOCK..]));
    assert_eq!(hash_of(&two), hex(&sha(&joined)));
}

#[test]
fn content_hash_does_not_depend_on_how_the_bytes_arrive() {
    let bytes = data(2 * HASH_BLOCK + 12345);
    let mut hasher = ContentHasher::new();
    for piece in bytes.chunks(999_983) {
        hasher.update(piece);
    }
    assert_eq!(hasher.len(), bytes.len() as u64);
    assert_eq!(hasher.finish(), hash_of(&bytes));
}

#[test]
fn a_file_goes_up_in_chunks_and_is_checked() {
    let (backend, fake) = setup();
    let bytes = data(23);
    let (result, seen) = upload(
        &backend,
        "game/linux/pack.bin",
        &bytes,
        &Precondition::Any,
        5,
        None,
    );
    let uploaded = result.unwrap();
    assert_eq!(uploaded.size, 23);
    assert_eq!(uploaded.content_hash, hash_of(&bytes));
    assert_eq!(
        backend.get("game/linux/pack.bin").unwrap(),
        (bytes, uploaded.rev.clone())
    );
    let offsets: Vec<u64> = seen.iter().map(|cursor| cursor.offset).collect();
    assert_eq!(offsets, [5, 10, 15, 20, 23]);
    assert_eq!(session_requests(&fake, "start"), 1);
    assert_eq!(session_requests(&fake, "append_v2"), 4);
    assert_eq!(session_requests(&fake, "finish"), 1);
    assert!(
        !fake
            .requests()
            .iter()
            .any(|line| line.ends_with("/files/upload")),
        "nothing goes through files/upload"
    );
}

#[test]
fn an_empty_file_goes_up_too() {
    let (backend, _fake) = setup();
    let (result, _) = upload(&backend, "g/empty.bin", b"", &Precondition::Absent, 5, None);
    let uploaded = result.unwrap();
    assert_eq!(uploaded.size, 0);
    assert_eq!(backend.get("g/empty.bin").unwrap().0, b"");
}

#[test]
fn matching_file_finds_only_the_same_bytes() {
    let (backend, _fake) = setup();
    let bytes = data(40);
    let (result, _) = upload(&backend, "g/a.bin", &bytes, &Precondition::Any, 16, None);
    let rev = result.unwrap().rev;
    let hash = hash_of(&bytes);
    assert_eq!(
        backend.matching_file("g/a.bin", 40, &hash).unwrap(),
        Some(rev)
    );
    assert!(backend
        .matching_file("g/a.bin", 40, &hash.to_uppercase())
        .unwrap()
        .is_some());
    assert_eq!(backend.matching_file("g/a.bin", 41, &hash).unwrap(), None);
    assert_eq!(
        backend
            .matching_file("g/a.bin", 40, &hash_of(b"x"))
            .unwrap(),
        None
    );
    assert_eq!(
        backend.matching_file("g/missing.bin", 40, &hash).unwrap(),
        None
    );
    assert_eq!(backend.matching_file("g", 0, &hash).unwrap(), None);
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
fn interrupted(backend: &Dropbox, path: &str, bytes: &[u8], limit: u64) -> UploadCursor {
    let mut seen = Vec::new();
    let mut source = FailsAfter {
        inner: Cursor::new(bytes.to_vec()),
        limit,
    };
    let error = backend
        .upload_large(
            path,
            &mut source,
            &Precondition::Any,
            5,
            None,
            &mut |cursor| seen.push(cursor.clone()),
        )
        .unwrap_err();
    assert!(matches!(error, Error::Io(_)), "{error:?}");
    seen.pop().expect("some chunks went up")
}

#[test]
fn a_kept_cursor_carries_on_without_sending_the_start_again() {
    let (backend, fake) = setup();
    let bytes = data(23);
    let cursor = interrupted(&backend, "g/p.bin", &bytes, 10);
    assert_eq!(cursor.offset, 10);
    assert_eq!(session_requests(&fake, "start"), 1);
    assert_eq!(session_requests(&fake, "append_v2"), 1);

    let (result, seen) = upload(
        &backend,
        "g/p.bin",
        &bytes,
        &Precondition::Any,
        5,
        Some(cursor),
    );
    let uploaded = result.unwrap();
    assert_eq!(uploaded.content_hash, hash_of(&bytes));
    assert_eq!(backend.get("g/p.bin").unwrap().0, bytes);
    assert_eq!(seen.first().map(|cursor| cursor.offset), Some(15));
    assert_eq!(
        session_requests(&fake, "start"),
        1,
        "the session was reused"
    );
    assert_eq!(session_requests(&fake, "append_v2"), 4);
}

#[test]
fn a_stale_saved_cursor_reconciles_to_the_server_offset_without_restarting() {
    for saved_offset in [0, 20] {
        let (backend, fake) = setup();
        let bytes = data(23);
        let mut cursor = interrupted(&backend, "g/stale.bin", &bytes, 10);
        cursor.offset = saved_offset;
        let (result, seen) = upload(
            &backend,
            "g/stale.bin",
            &bytes,
            &Precondition::Any,
            5,
            Some(cursor),
        );
        assert_eq!(result.unwrap().content_hash, hash_of(&bytes));
        assert_eq!(seen.first().map(|cursor| cursor.offset), Some(10));
        assert_eq!(session_requests(&fake, "start"), 1);
        assert_eq!(backend.get("g/stale.bin").unwrap().0, bytes);
    }
}

#[test]
fn publishing_a_small_file_checks_the_session_content_hash_too() {
    let (backend, fake) = setup();
    backend.mkcol("g").unwrap();
    let bytes = data(23);
    let rev = backend
        .publish_file(
            "g/prepared.bin",
            &mut Cursor::new(&bytes),
            bytes.len() as u64,
        )
        .unwrap();
    assert_eq!(session_requests(&fake, "start"), 1);
    assert_eq!(session_requests(&fake, "finish"), 1);
    assert_eq!(backend.get("g/prepared.bin").unwrap(), (bytes, rev));
}

#[test]
fn a_resumed_upload_of_a_changed_file_is_refused() {
    let (backend, _fake) = setup();
    let before = data(23);
    let cursor = interrupted(&backend, "g/c.bin", &before, 10);
    let mut after = before.clone();
    after[0] ^= 0xff;
    let (result, _) = upload(
        &backend,
        "g/c.bin",
        &after,
        &Precondition::Any,
        5,
        Some(cursor),
    );
    let error = result.unwrap_err();
    assert!(
        matches!(&error, Error::Server(message) if message.contains("content hash")),
        "{error:?}"
    );
}

#[test]
fn an_append_that_landed_but_lost_its_answer_moves_on() {
    let (backend, fake) = setup();
    let bytes = data(23);
    fake.lose_next_answer(APPEND);
    let (result, seen) = upload(&backend, "g/l.bin", &bytes, &Precondition::Any, 5, None);
    let uploaded = result.unwrap();
    assert_eq!(uploaded.content_hash, hash_of(&bytes));
    assert_eq!(backend.get("g/l.bin").unwrap().0, bytes);
    let offsets: Vec<u64> = seen.iter().map(|cursor| cursor.offset).collect();
    assert_eq!(offsets, [5, 10, 15, 20, 23]);
    assert_eq!(session_requests(&fake, "start"), 1);
    // One append was sent twice: the retry met `incorrect_offset` and moved on.
    assert_eq!(session_requests(&fake, "append_v2"), 5);
}

#[test]
fn a_finish_that_committed_but_lost_its_answer_finds_its_file() {
    let (backend, fake) = setup();
    let bytes = data(12);
    fake.lose_next_answer(FINISH);
    let (result, _) = upload(&backend, "g/f.bin", &bytes, &Precondition::Absent, 5, None);
    let uploaded = result.unwrap();
    assert_eq!(uploaded.content_hash, hash_of(&bytes));
    assert_eq!(backend.get("g/f.bin").unwrap(), (bytes, uploaded.rev));
    assert_eq!(session_requests(&fake, "finish"), 2);
    assert_eq!(
        session_requests(&fake, "start"),
        1,
        "nothing was sent again"
    );
}

#[test]
fn a_lost_session_starts_over() {
    let (backend, fake) = setup();
    let bytes = data(23);
    let cursor = interrupted(&backend, "g/s.bin", &bytes, 10);
    fake.forget_upload_sessions();
    let (result, _) = upload(
        &backend,
        "g/s.bin",
        &bytes,
        &Precondition::Any,
        5,
        Some(cursor),
    );
    assert_eq!(result.unwrap().content_hash, hash_of(&bytes));
    assert_eq!(backend.get("g/s.bin").unwrap().0, bytes);
    assert_eq!(session_requests(&fake, "start"), 2);
}

#[test]
fn a_cursor_for_an_unknown_session_starts_over() {
    let (backend, fake) = setup();
    let bytes = data(9);
    let stale = UploadCursor {
        session_id: "gone".into(),
        offset: 5,
    };
    let (result, _) = upload(
        &backend,
        "g/u.bin",
        &bytes,
        &Precondition::Any,
        5,
        Some(stale),
    );
    assert_eq!(result.unwrap().size, 9);
    assert_eq!(backend.get("g/u.bin").unwrap().0, bytes);
    assert_eq!(session_requests(&fake, "start"), 1);
}

#[test]
fn the_commit_keeps_the_put_preconditions() {
    let (backend, _fake) = setup();
    backend.mkcol("g").unwrap();
    let old = backend
        .put("g/x.bin", b"old", &Precondition::Absent)
        .unwrap();
    let bytes = data(11);

    let (result, _) = upload(&backend, "g/x.bin", &bytes, &Precondition::Absent, 4, None);
    assert_eq!(result.unwrap_err(), Error::Changed);
    let (result, _) = upload(
        &backend,
        "g/x.bin",
        &bytes,
        &Precondition::Match("0".into()),
        4,
        None,
    );
    assert_eq!(result.unwrap_err(), Error::Changed);
    assert_eq!(backend.get("g/x.bin").unwrap().0, b"old");

    let (result, _) = upload(
        &backend,
        "g/x.bin",
        &bytes,
        &Precondition::Match(old),
        4,
        None,
    );
    let rev = result.unwrap().rev;
    let more = data(13);
    let (result, _) = upload(&backend, "g/x.bin", &more, &Precondition::Any, 4, None);
    assert_ne!(result.unwrap().rev, rev);
    assert_eq!(backend.get("g/x.bin").unwrap().0, more);

    let (result, _) = upload(&backend, "g", &bytes, &Precondition::Any, 4, None);
    assert!(matches!(result.unwrap_err(), Error::Server(_)));

    let (result, _) = upload(
        &backend,
        "g/missing.bin",
        &bytes,
        &Precondition::Match("0".into()),
        4,
        None,
    );
    assert_eq!(result.unwrap_err(), Error::Changed);
    assert!(matches!(
        backend.get("g/missing.bin"),
        Err(Error::NotFound(_))
    ));
}

#[test]
fn a_bad_chunk_or_path_is_refused_before_any_request() {
    let (backend, fake) = setup();
    let (result, _) = upload(&backend, "g/z.bin", b"abc", &Precondition::Any, 0, None);
    assert!(matches!(result.unwrap_err(), Error::Usage(_)));
    let (result, _) = upload(&backend, "g/../z.bin", b"abc", &Precondition::Any, 5, None);
    assert!(matches!(result.unwrap_err(), Error::NotFound(_)));
    let (result, _) = upload(&backend, "", b"abc", &Precondition::Any, 5, None);
    assert!(matches!(result.unwrap_err(), Error::Server(_)));
    assert!(fake.requests().is_empty());
}

struct OverrideFinish {
    fake: Arc<FakeDropbox>,
    reply: Mutex<Option<Response>>,
}

impl Transport for OverrideFinish {
    fn send(&self, request: &Request) -> save_relay::Result<Response> {
        if request.url.ends_with(FINISH) {
            if let Some(reply) = self.reply.lock().unwrap().take() {
                return Ok(reply);
            }
        }
        self.fake.send(request)
    }
}

#[test]
fn session_errors_and_bad_metadata_do_not_echo_tokens() {
    let fake = Arc::new(FakeDropbox::new());
    let wire = Arc::new(OverrideFinish {
        fake: fake.clone(),
        reply: Mutex::new(None),
    });
    let backend = Dropbox::with_sleep(tokens(wire.clone()), wire.clone(), |_| {});

    *wire.reply.lock().unwrap() = Some(Response::new(
        409,
        r#"{"error_summary":"fake-access-1","error":{".tag":"other"}}"#,
    ));
    let (result, _) = upload(&backend, "g/e1.bin", b"abc", &Precondition::Any, 5, None);
    let error = result.unwrap_err();
    assert_eq!(error, Error::Server("dropbox 409".into()));
    assert!(!error.to_string().contains("fake-access"), "{error}");

    *wire.reply.lock().unwrap() = Some(Response::new(
        200,
        r#"{"rev":"000000001","size":3,"content_hash":"fake-access-1"}"#,
    ));
    let (result, _) = upload(&backend, "g/e2.bin", b"abc", &Precondition::Any, 5, None);
    let error = result.unwrap_err();
    assert!(matches!(error, Error::Server(_)), "{error:?}");
    assert!(!error.to_string().contains("fake-access"), "{error}");
}
