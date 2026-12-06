//! A blocked content host is told apart from being offline (#420): the content host failed
//! three requests in a row while the service's API host answers.

mod support_gamefiles;

use save_relay::error::Class;
use save_relay::gamefiles::engine::{self, Options};
use save_relay::Error;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use support_gamefiles::*;

const APP: &str = "game-one";
const HOST: &str = "content.example.test";

struct Setup {
    source: Arc<MemorySource>,
    dest: PathBuf,
    state: PathBuf,
    options: Options,
}

fn setup(name: &str, api_up: bool) -> Setup {
    let big = body(1, 4500);
    let source = MemorySource::new(APP, &[("big.bin", &big)]);
    *source.content_host.lock().unwrap() = Some(HOST);
    *source.api_up.lock().unwrap() = api_up;
    let root = folder(name);
    Setup {
        source,
        dest: root.join("game"),
        state: root.join("state"),
        options: Options {
            chunk: 1000,
            retries: 5,
            sleep: Arc::new(|_| {}),
            ..Options::default()
        },
    }
}

impl Setup {
    fn run(&self) -> save_relay::Result<save_relay::gamefiles::Progress> {
        engine::run(
            &*self.source,
            APP,
            &self.dest,
            &self.state,
            &self.options,
            &AtomicBool::new(false),
            &mut |_| {},
        )
    }
    fn probes(&self) -> u32 {
        *self.source.probes.lock().unwrap()
    }
}

#[test]
fn three_content_failures_while_the_api_answers_is_download_host_blocked() {
    let s = setup("blocked", true);
    *s.source.fail_next.lock().unwrap() = 99;
    let error = s.run().unwrap_err();
    assert_eq!(error, Error::DownloadHostBlocked(HOST.into()));
    assert_eq!(error.code(), "download_host_blocked");
    assert_eq!(error.class(), Class::Fatal);
    // The message names the host and nothing else: no scheme, path, query or token.
    let text = error.to_string();
    assert!(
        text.contains(HOST) && text.ends_with(HOST) && !text.contains("://") && !text.contains('?'),
        "{text}"
    );
    // Exactly three content requests were made, and the API was probed once, after the third.
    assert_eq!(s.source.fetches().len(), 3);
    assert_eq!(s.probes(), 1);
}

#[test]
fn offline_stays_retryable() {
    let s = setup("offline", false);
    *s.source.fail_next.lock().unwrap() = 99;
    let error = s.run().unwrap_err();
    assert!(matches!(error, Error::Unreachable(_)), "{error:?}");
    assert_eq!(error.class(), Class::Retryable);
    // The retries still ran (1 first try + 5 retries), and the probe ran from the third failure.
    assert_eq!(s.source.fetches().len(), 6);
    assert_eq!(s.probes(), 4);
}

#[test]
fn a_single_blip_raises_nothing_and_never_probes() {
    let s = setup("blip", true);
    *s.source.fail_next.lock().unwrap() = 1;
    s.run().unwrap();
    assert_eq!(s.probes(), 0);
}

#[test]
fn two_failures_then_success_raises_nothing() {
    let s = setup("two", true);
    *s.source.fail_next.lock().unwrap() = 2;
    s.run().unwrap();
    assert_eq!(s.probes(), 0);
}

#[test]
fn a_success_resets_the_count() {
    // Two failures before every chunk, for five chunks: six failures in all, never three in a
    // row, so no error and no probe.
    let s = setup("reset", true);
    let calls = Arc::new(std::sync::Mutex::new(0u32));
    let counter = calls.clone();
    s.source.set_hook(move |_, _, _, answer| {
        let mut n = counter.lock().unwrap();
        *n += 1;
        if !n.is_multiple_of(3) {
            return Err(Error::Unreachable("drop".into()));
        }
        Ok(answer)
    });
    s.run().unwrap();
    assert_eq!(s.probes(), 0);
}

#[test]
fn an_http_error_answer_is_not_a_blocked_host() {
    // The host answers (503): never counted, never probed.
    let s = setup("http", true);
    s.source
        .set_hook(|_, _, _, _| Err(Error::Server("dropbox 503".into())));
    let error = s.run().unwrap_err();
    assert!(matches!(error, Error::Server(_)), "{error:?}");
    assert_eq!(s.probes(), 0);
}

#[test]
fn an_http_error_answer_resets_the_consecutive_count() {
    // Two drops, then a 503 (the content host answered), then two more drops, then success:
    // four drops in all, never three consecutive drops, so no block and no probe.
    let s = setup("http-reset", true);
    let calls = Arc::new(std::sync::Mutex::new(0u32));
    let counter = calls.clone();
    s.source.set_hook(move |_, _, _, answer| {
        let mut n = counter.lock().unwrap();
        *n += 1;
        match *n {
            1 | 2 | 4 | 5 => Err(Error::Unreachable("drop".into())),
            3 => Err(Error::Server("dropbox 503".into())),
            _ => Ok(answer),
        }
    });
    s.run().unwrap();
    assert_eq!(s.probes(), 0);
}

#[test]
fn a_source_with_one_host_never_reports_a_block() {
    let s = setup("one-host", true);
    *s.source.content_host.lock().unwrap() = None;
    *s.source.fail_next.lock().unwrap() = 99;
    let error = s.run().unwrap_err();
    assert!(matches!(error, Error::Unreachable(_)), "{error:?}");
    assert_eq!(s.probes(), 0);
}

#[test]
fn a_blocked_run_keeps_its_checkpoint_and_resumes_on_a_good_network() {
    let s = setup("resume", true);
    // The first two chunks arrive, then the host stops answering.
    let calls = Arc::new(std::sync::Mutex::new(0u32));
    let counter = calls.clone();
    s.source.set_hook(move |_, _, _, answer| {
        let mut n = counter.lock().unwrap();
        *n += 1;
        if *n > 2 {
            return Err(Error::Unreachable("blocked".into()));
        }
        Ok(answer)
    });
    let error = s.run().unwrap_err();
    assert_eq!(error, Error::DownloadHostBlocked(HOST.into()));
    s.source.clear_hook();
    s.run().unwrap();
    assert!(s.dest.join("big.bin").exists());
}
