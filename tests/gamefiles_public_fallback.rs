//! The public mirror types for the Hangar download: `MirrorSource` and `MirrorSources` ask the
//! second source whenever the first cannot answer, and a revoked or private share (`AuthFailed`,
//! `ReauthNeeded`) is one of those answers, not an error. Scripted in-memory sources, invented
//! bytes only.
use save_relay::gamefiles::mirror::{MirrorSource, MirrorSources};
use save_relay::gamefiles::{GameSource, RangeAnswer};
use save_relay::{Error, Result};
use std::sync::Mutex;

type ErrorMaker = fn() -> Error;

/// What a scripted source answers to every request.
#[derive(Clone)]
enum Script {
    Serves,
    Fails(fn() -> Error),
}

struct Scripted {
    script: Script,
    identity: &'static str,
    total: u64,
    expected_seen: Mutex<Vec<Option<String>>>,
}

impl Scripted {
    fn new(script: Script, identity: &'static str) -> Scripted {
        Scripted {
            script,
            identity,
            total: 100,
            expected_seen: Mutex::new(Vec::new()),
        }
    }
    fn serves(identity: &'static str) -> Scripted {
        Scripted::new(Script::Serves, identity)
    }
    fn fails(error: fn() -> Error) -> Scripted {
        Scripted::new(Script::Fails(error), "unused")
    }
}

impl GameSource for Scripted {
    fn service(&self) -> &'static str {
        "scripted"
    }
    fn read_bounded(&self, _path: &str, _max: usize) -> Result<Vec<u8>> {
        match &self.script {
            Script::Serves => Ok(self.identity.as_bytes().to_vec()),
            Script::Fails(error) => Err(error()),
        }
    }
    fn fetch(&self, _path: &str, start: u64, len: u64) -> Result<RangeAnswer> {
        match &self.script {
            Script::Fails(error) => Err(error()),
            Script::Serves => Ok(RangeAnswer {
                status: 206,
                content_range: Some(format!(
                    "bytes {}-{}/{}",
                    start,
                    start + len - 1,
                    self.total
                )),
                content_encoding: None,
                content_type: None,
                identity: Some(self.identity.to_string()),
                body: vec![7; len as usize],
            }),
        }
    }
    fn fetch_matching(
        &self,
        path: &str,
        start: u64,
        len: u64,
        expected: Option<&str>,
    ) -> Result<RangeAnswer> {
        self.expected_seen
            .lock()
            .unwrap()
            .push(expected.map(str::to_string));
        self.fetch(path, start, len)
    }
}

fn unreachable_error() -> Error {
    Error::Unreachable("down".into())
}
fn auth_failed() -> Error {
    Error::AuthFailed
}
fn reauth_needed() -> Error {
    Error::ReauthNeeded("sign in again".into())
}
fn not_found() -> Error {
    Error::NotFound("gone".into())
}
fn server_error() -> Error {
    Error::Server("500".into())
}
fn rate_limited() -> Error {
    Error::RateLimited {
        message: "busy".into(),
        retry_after_secs: None,
    }
}

#[test]
fn a_first_source_that_is_unreachable_is_skipped() {
    let first = Scripted::fails(unreachable_error);
    let second = Scripted::serves("second-rev");
    let mirror = MirrorSource::new(&first, &second);
    let answer = mirror.fetch("big.bin", 0, 10).unwrap();
    assert_eq!(answer.body.len(), 10);
    assert_eq!(answer.identity.as_deref(), Some("mirror:100"));
}

#[test]
fn a_revoked_first_source_falls_through_to_the_second() {
    let cases: [(&str, ErrorMaker); 5] = [
        ("AuthFailed", auth_failed),
        ("ReauthNeeded", reauth_needed),
        ("NotFound", not_found),
        ("Server", server_error),
        ("RateLimited", rate_limited),
    ];
    for (name, error) in cases {
        let first = Scripted::fails(error);
        let second = Scripted::serves("second-rev");
        let mirror = MirrorSource::new(&first, &second);
        let answer = mirror
            .fetch("big.bin", 5, 10)
            .unwrap_or_else(|e| panic!("{name} surfaced as an error: {e:?}"));
        assert_eq!(answer.identity.as_deref(), Some("mirror:100"), "{name}");
        assert_eq!(
            mirror.read_bounded("manifest.json", 1024).unwrap(),
            b"second-rev".to_vec(),
            "{name}: the manifest read is the second's"
        );
    }
}

#[test]
fn when_both_fail_the_second_error_is_returned() {
    let first = Scripted::fails(auth_failed);
    let second = Scripted::fails(auth_failed);
    let both = MirrorSource::new(&first, &second);
    assert!(matches!(
        both.fetch("big.bin", 0, 10),
        Err(Error::AuthFailed)
    ));

    let first = Scripted::fails(not_found);
    let second = Scripted::fails(server_error);
    let mixed = MirrorSource::new(&first, &second);
    assert!(matches!(
        mixed.fetch("big.bin", 0, 10),
        Err(Error::Server(_))
    ));
}

#[test]
fn a_chain_of_three_works_by_nesting() {
    let a = Scripted::fails(auth_failed);
    let b = Scripted::fails(unreachable_error);
    let c = Scripted::serves("c-rev");
    let inner = MirrorSource::new(&b, &c);
    let chain = MirrorSource::new(&a, &inner);
    let first = chain.fetch("big.bin", 0, 10).unwrap();
    assert_eq!(first.identity.as_deref(), Some("mirror:100"));
    assert_eq!(first.body.len(), 10);

    // A resumed read that starts on a different link of the chain (b now answers) carries the
    // same identity, so the engine does not abandon the half-finished file.
    let b_up = Scripted::serves("b-rev");
    let c_other = Scripted::serves("c-other-rev");
    let inner = MirrorSource::new(&b_up, &c_other);
    let chain = MirrorSource::new(&a, &inner);
    let resumed = chain.fetch("big.bin", 10, 10).unwrap();
    assert_eq!(resumed.identity, first.identity);
}

#[test]
fn fetch_matching_does_not_forward_the_expected_tag() {
    let first = Scripted::serves("first-rev");
    let second = Scripted::serves("second-rev");
    let mirror = MirrorSource::new(&first, &second);
    mirror
        .fetch_matching("big.bin", 10, 10, Some("mirror:100"))
        .unwrap();
    // Known limit: the mirror's own identity is not either cloud's, so `If-Match` is lost
    // through a mirror; the engine's final size and SHA-256 check is the guard.
    assert_eq!(
        *first.expected_seen.lock().unwrap(),
        Vec::<Option<String>>::new()
    );
}

#[test]
fn the_owning_type_is_public_and_gives_the_same_answers() {
    let owned = MirrorSources::new(
        Box::new(Scripted::fails(auth_failed)),
        Box::new(Scripted::serves("second-rev")),
    );
    assert_eq!(owned.service(), "mirror");
    let answer = owned.fetch("big.bin", 0, 10).unwrap();
    assert_eq!(answer.identity.as_deref(), Some("mirror:100"));
}
