mod support_gamefiles;

use save_relay::gamefiles::engine::{self, Options};
use save_relay::gamefiles::Progress;
use save_relay::{Error, Result};
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use support_gamefiles::{folder, MemorySource};

const APP: &str = "retry-test";

fn run(
    source: &dyn save_relay::gamefiles::GameSource,
    dest: &Path,
    state: &Path,
    opts: &Options,
) -> Result<Progress> {
    engine::run(
        source,
        APP,
        dest,
        state,
        opts,
        &AtomicBool::new(false),
        &mut |_| {},
    )
}

#[test]
fn callback_reports_each_retry_before_the_wait() {
    let bytes = b"payload";
    let source = MemorySource::new(APP, &[("game.bin", bytes)]);
    *source.fail_next.lock().unwrap() = 3;
    let notes = Arc::new(Mutex::new(Vec::new()));
    let captured = notes.clone();
    let opts = Options {
        chunk: 32,
        retries: 3,
        sleep: Arc::new(|_| {}),
        retry_notice: Some(Arc::new(move |n, limit, wait, error| {
            captured
                .lock()
                .unwrap()
                .push((n, limit, wait, error.to_string()));
        })),
        ..Options::default()
    };
    let root = folder("retry-callback");
    run(&*source, &root.join("game"), &root.join("state"), &opts).unwrap();
    let notes = notes.lock().unwrap();
    assert_eq!(notes.len(), 3);
    for (index, note) in notes.iter().enumerate() {
        assert_eq!(note.0, index as u32 + 1);
        assert_eq!(note.1, 3);
        assert_eq!(note.3, "the server is unreachable: down");
        assert!(!note.3.contains("Authorization"));
        assert_eq!(note.2, Duration::from_secs(1u64 << index));
    }
}

#[test]
fn exhausted_retries_return_the_original_unreachable_error() {
    let bytes = b"payload";
    let source = MemorySource::new(APP, &[("game.bin", bytes)]);
    *source.fail_next.lock().unwrap() = 20;
    let opts = Options {
        chunk: 32,
        retries: 2,
        sleep: Arc::new(|_| {}),
        ..Options::default()
    };
    let root = folder("retry-exhausted");
    let error = run(&*source, &root.join("game"), &root.join("state"), &opts).unwrap_err();
    assert!(matches!(error, Error::Unreachable(_)), "{error:?}");
    assert_eq!(source.fetches().len(), 3);
}
