//! `wrap` and termination signals (F80, audit S3), Unix. A real signal goes to a real `wrap`
//! host process: this test binary run again as `signal_host`, which calls `wrap::run` with a
//! wrapped game that is this binary run again as `signal_game` (a sleep the signal must stop).
//! The engine is scripted: its exit push removes a `mark` file, as a push clears this device's
//! `playing.json`. Two signals: the first stops the wait and runs the exit push; a second one
//! during that push exits at once and leaves the mark.
#![cfg(unix)]

use save_relay::api::SyncReport;
use save_relay::error::Error;
use save_relay::local::LocalStore;
use save_relay::platform::{AppDirs, PathVars};
use save_relay::sync::Resolve;
use save_relay::wrap::{self, Engine, STOP_WAIT_SECS};
use std::fs;
use std::io::Write;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus};
use std::sync::atomic::{AtomicI32, Ordering};
use std::thread;
use std::time::{Duration, Instant};

const HOST_GATE: &str = "SAVE_RELAY_SIGNAL_HOST";
const GAME_GATE: &str = "SAVE_RELAY_SIGNAL_GAME";
const DIR: &str = "SAVE_RELAY_SIGNAL_DIR";
const SLOW_PUSH: &str = "SAVE_RELAY_SIGNAL_SLOW_PUSH";
const IGNORE_STOP: &str = "SAVE_RELAY_SIGNAL_IGNORE_STOP";
const RECORD_STOP: &str = "SAVE_RELAY_SIGNAL_RECORD_STOP";
const SIGHUP: i32 = 1;
const SIGINT: i32 = 2;
const SIGTERM: i32 = 15;

extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
    fn signal(sig: i32, handler: usize) -> usize;
}

fn send(pid: u32, sig: i32) {
    assert_eq!(
        unsafe { kill(pid as i32, sig) },
        0,
        "kill({pid}, {sig}) failed"
    );
}

fn send_group(pgid: u32, sig: i32) {
    assert_eq!(
        unsafe { kill(-(pgid as i32), sig) },
        0,
        "kill(-{pgid}, {sig}) failed"
    );
}

fn clock() -> u64 {
    1_793_476_260
}

fn no_wait(_: u64) {}

fn exe() -> String {
    std::env::current_exe()
        .expect("the test binary's path")
        .to_string_lossy()
        .into_owned()
}

fn touch(path: &Path) {
    fs::write(path, "").expect("write a marker");
}

/// The scripted engine: `pull` fails (no server, so the game starts at once); the exit `push`
/// writes `pushing`, optionally waits, then removes `mark` and writes `pushed`.
struct Scripted {
    dir: PathBuf,
    slow: bool,
}

impl Engine for Scripted {
    fn game(&self) -> &str {
        "signal-game"
    }
    fn pull(&self, _resolve: Option<Resolve>, _anyway: bool) -> Result<SyncReport, Error> {
        Err(Error::Io("no server in this test".into()))
    }
    fn push(&self, _resolve: Option<Resolve>) -> Result<SyncReport, Error> {
        touch(&self.dir.join("pushing"));
        let mut pushes = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.dir.join("pushes"))
            .expect("record the push");
        writeln!(pushes, "push").expect("record the push");
        if self.slow {
            thread::sleep(Duration::from_secs(60));
        }
        let _ = fs::remove_file(self.dir.join("mark"));
        touch(&self.dir.join("pushed"));
        Err(Error::Io("no server in this test".into()))
    }
}

// The helper processes. Each is ignored, so only the tests below run them, and each does
// nothing unless its environment gate is set.

#[test]
#[ignore = "run as the wrap host by the tests in this file"]
fn signal_host() {
    if std::env::var_os(HOST_GATE).is_none() {
        return;
    }
    let dir = PathBuf::from(std::env::var_os(DIR).expect("the scratch folder"));
    let vars = PathVars {
        home: dir.join("home"),
        data: dir.join("data"),
        config: dir.join("config"),
        documents: None,
    };
    let store = LocalStore::new(AppDirs::from_vars(&vars));
    touch(&dir.join("mark"));
    std::env::set_var(GAME_GATE, "1");
    let command = vec![
        exe(),
        "--exact".into(),
        "signal_game".into(),
        "--ignored".into(),
    ];
    let engine = Scripted {
        slow: std::env::var_os(SLOW_PUSH).is_some(),
        dir,
    };
    let code = wrap::run(&engine, &store, &command, clock, &no_wait);
    std::process::exit(code);
}

static GAME_SIGNAL: AtomicI32 = AtomicI32::new(0);

extern "C" fn record_signal(sig: i32) {
    GAME_SIGNAL.store(sig, Ordering::SeqCst);
}

#[test]
#[ignore = "run as the wrapped game by the wrap host"]
fn signal_game() {
    if std::env::var_os(GAME_GATE).is_none() {
        return;
    }
    let dir = PathBuf::from(std::env::var_os(DIR).expect("the scratch folder"));
    if std::env::var_os(IGNORE_STOP).is_some() {
        // SIG_IGN (1): the stop is ignored, so only `wrap`'s bounded wait can end this game.
        // SAFETY: `signal` only sets the disposition of these signals.
        unsafe {
            signal(SIGINT, 1);
            signal(SIGTERM, 1);
            signal(SIGHUP, 1);
        }
    }
    if std::env::var_os(RECORD_STOP).is_some() {
        // Record the signal and exit from the main loop, so the test can see what arrived.
        let handler = record_signal as extern "C" fn(i32) as usize;
        // SAFETY: `record_signal` only stores an atomic.
        unsafe {
            signal(SIGINT, handler);
            signal(SIGTERM, handler);
            signal(SIGHUP, handler);
        }
    }
    // The game's pid, written whole before `started` (no /proc on macOS to find it by).
    fs::write(dir.join("game.tmp"), std::process::id().to_string()).expect("write the pid");
    fs::rename(dir.join("game.tmp"), dir.join("game.pid")).expect("publish the pid");
    touch(&dir.join("started"));
    // Bounded, so a game the signal never reached does not outlive the test.
    let until = Instant::now() + Duration::from_secs(60);
    while Instant::now() < until {
        let sig = GAME_SIGNAL.load(Ordering::SeqCst);
        if sig != 0 {
            fs::write(dir.join("received.tmp"), sig.to_string()).expect("write the signal");
            fs::rename(dir.join("received.tmp"), dir.join("received")).expect("publish the signal");
            // Die by the signal, as a game with a terminal Ctrl-C trap does.
            // SAFETY: restore the default disposition and send the signal to ourselves.
            unsafe {
                signal(sig, 0);
                kill(std::process::id() as i32, sig);
            }
            thread::sleep(Duration::from_secs(1));
            std::process::exit(128 + sig);
        }
        thread::sleep(Duration::from_millis(50));
    }
}

// The tests.

struct Scratch(PathBuf);

impl std::ops::Deref for Scratch {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.0
    }
}

impl AsRef<Path> for Scratch {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn scratch(name: &str) -> Scratch {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "save-relay-signal-{name}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("the scratch folder");
    Scratch(dir)
}

fn spawn_host(dir: &Path, slow: bool) -> Child {
    spawn_host_with(dir, slow, false)
}

fn spawn_host_with(dir: &Path, slow: bool, ignore_stop: bool) -> Child {
    spawn_host_env(dir, slow, ignore_stop, false, false)
}

fn spawn_host_env(
    dir: &Path,
    slow: bool,
    ignore_stop: bool,
    record_stop: bool,
    own_group: bool,
) -> Child {
    let mut host = Command::new(exe());
    host.args(["--exact", "signal_host", "--ignored"])
        .env(HOST_GATE, "1")
        .env(DIR, dir);
    if slow {
        host.env(SLOW_PUSH, "1");
    }
    if ignore_stop {
        host.env(IGNORE_STOP, "1");
    }
    if record_stop {
        host.env(RECORD_STOP, "1");
    }
    if own_group {
        host.process_group(0);
    }
    host.spawn().expect("start the wrap host")
}

/// Wait until `path` exists, for at most `secs`.
fn wait_for(path: &Path, secs: u64) -> bool {
    let until = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < until {
        if path.exists() {
            return true;
        }
        thread::sleep(Duration::from_millis(20));
    }
    path.exists()
}

/// The host's exit status; a host still running after `secs` is killed and the test fails.
fn wait_exit(host: &mut Child, secs: u64) -> ExitStatus {
    let until = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < until {
        if let Some(status) = host.try_wait().expect("poll the host") {
            return status;
        }
        thread::sleep(Duration::from_millis(20));
    }
    let _ = host.kill();
    panic!("the wrap host did not exit within {secs} s");
}

/// True once the process is gone (`kill(pid, 0)` fails) or, where `/proc` exists, only a zombie.
fn process_gone(pid: u32) -> bool {
    if unsafe { kill(pid as i32, 0) } != 0 {
        return true;
    }
    fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
        stat.rsplit(')')
            .next()
            .and_then(|rest| rest.trim_start().chars().next())
            == Some('Z')
    })
}

#[test]
fn a_termination_signal_stops_the_game_runs_the_exit_push_and_clears_the_mark() {
    let dir = scratch("term");
    let mut host = spawn_host(&dir, false);
    assert!(wait_for(&dir.join("started"), 20), "the game did not start");
    send(host.id(), SIGTERM);
    let status = wait_exit(&mut host, 20);
    assert_eq!(
        status.code(),
        Some(128 + SIGTERM),
        "the exit code after SIGTERM"
    );
    assert!(dir.join("pushed").exists(), "the exit push did not run");
    assert!(!dir.join("mark").exists(), "playing.json mark is still set");
}

#[test]
fn sighup_is_handled_the_same_way() {
    let dir = scratch("hup");
    let mut host = spawn_host(&dir, false);
    assert!(wait_for(&dir.join("started"), 20), "the game did not start");
    send(host.id(), SIGHUP);
    let status = wait_exit(&mut host, 20);
    assert_eq!(
        status.code(),
        Some(128 + SIGHUP),
        "the exit code after SIGHUP"
    );
    assert!(dir.join("pushed").exists(), "the exit push did not run");
    assert!(!dir.join("mark").exists(), "playing.json mark is still set");
}

#[test]
fn the_first_signal_reaches_the_game() {
    let dir = scratch("forward");
    let mut host = spawn_host(&dir, false);
    assert!(wait_for(&dir.join("started"), 20), "the game did not start");
    let pid: u32 = fs::read_to_string(dir.join("game.pid"))
        .expect("the game's pid")
        .parse()
        .expect("a pid");
    send(host.id(), SIGTERM);
    let _ = wait_exit(&mut host, 20);
    let until = Instant::now() + Duration::from_secs(10);
    while !process_gone(pid) && Instant::now() < until {
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        process_gone(pid),
        "the game {pid} is still running after the signal"
    );
}

#[test]
fn a_game_that_ignores_the_stop_is_ended_after_the_bounded_wait_before_the_push() {
    let dir = scratch("ignore");
    let mut host = spawn_host_with(&dir, false, true);
    assert!(wait_for(&dir.join("started"), 20), "the game did not start");
    let pid: u32 = fs::read_to_string(dir.join("game.pid"))
        .expect("the game's pid")
        .parse()
        .expect("a pid");
    let asked = Instant::now();
    send(host.id(), SIGTERM);
    let status = wait_exit(&mut host, STOP_WAIT_SECS + 20);
    assert_eq!(
        status.code(),
        Some(128 + SIGTERM),
        "the exit code after SIGTERM"
    );
    assert!(
        asked.elapsed() >= Duration::from_secs(STOP_WAIT_SECS),
        "the game was ended before the bounded wait"
    );
    assert!(dir.join("pushed").exists(), "the exit push did not run");
    assert!(!dir.join("mark").exists(), "playing.json mark is still set");
    assert!(
        process_gone(pid),
        "the game {pid} still runs after the exit push"
    );
}

#[test]
fn a_second_signal_during_the_exit_push_exits_at_once_and_leaves_the_mark() {
    let dir = scratch("second");
    let mut host = spawn_host(&dir, true);
    assert!(wait_for(&dir.join("started"), 20), "the game did not start");
    send(host.id(), SIGTERM);
    assert!(
        wait_for(&dir.join("pushing"), 20),
        "the exit push did not start"
    );
    send(host.id(), SIGTERM);
    let status = wait_exit(&mut host, 5);
    assert_eq!(
        status.code(),
        Some(128 + SIGTERM),
        "the exit code after two signals"
    );
    assert!(
        !dir.join("pushed").exists(),
        "the push finished after the second signal"
    );
    assert!(
        dir.join("mark").exists(),
        "the mark must stay for the next launch"
    );
}

#[test]
fn sigint_is_forwarded_and_the_exit_push_runs() {
    let dir = scratch("int-forward");
    let mut host = spawn_host_env(&dir, false, false, true, false);
    assert!(wait_for(&dir.join("started"), 20), "the game did not start");
    let pid: u32 = fs::read_to_string(dir.join("game.pid"))
        .expect("the game's pid")
        .parse()
        .expect("a pid");
    send(host.id(), SIGINT);
    let status = wait_exit(&mut host, 20);
    assert_eq!(
        status.code(),
        Some(128 + SIGINT),
        "the exit code after SIGINT"
    );
    assert!(dir.join("pushed").exists(), "the exit push did not run");
    assert!(
        wait_for(&dir.join("received"), 10),
        "the game did not receive SIGINT"
    );
    assert_eq!(
        fs::read_to_string(dir.join("received")).unwrap(),
        SIGINT.to_string(),
        "the signal the game received"
    );
    let until = Instant::now() + Duration::from_secs(10);
    while !process_gone(pid) && Instant::now() < until {
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        process_gone(pid),
        "the game {pid} is still running after SIGINT"
    );
}

#[test]
fn sigint_clears_the_open_elsewhere_mark() {
    let dir = scratch("int-mark");
    let mut host = spawn_host(&dir, false);
    assert!(wait_for(&dir.join("started"), 20), "the game did not start");
    send(host.id(), SIGINT);
    let status = wait_exit(&mut host, 20);
    assert_eq!(
        status.code(),
        Some(128 + SIGINT),
        "the exit code after SIGINT"
    );
    assert!(dir.join("pushed").exists(), "the exit push did not run");
    assert!(!dir.join("mark").exists(), "playing.json mark is still set");
}

#[test]
fn a_second_sigint_ends_wrap_at_once_and_leaves_the_mark() {
    let dir = scratch("int-second");
    let mut host = spawn_host(&dir, true);
    assert!(wait_for(&dir.join("started"), 20), "the game did not start");
    send(host.id(), SIGINT);
    assert!(
        wait_for(&dir.join("pushing"), 20),
        "the exit push did not start"
    );
    send(host.id(), SIGINT);
    let status = wait_exit(&mut host, 5);
    assert_eq!(
        status.code(),
        Some(128 + SIGINT),
        "the exit code after two SIGINTs"
    );
    assert!(
        !dir.join("pushed").exists(),
        "the push finished after the second signal"
    );
    assert!(
        dir.join("mark").exists(),
        "the mark must stay for the next launch"
    );
}

#[test]
fn sigint_to_the_whole_process_group_behaves_like_a_terminal_ctrl_c() {
    let dir = scratch("int-group");
    let mut host = spawn_host_env(&dir, false, false, true, true);
    assert!(wait_for(&dir.join("started"), 20), "the game did not start");
    send_group(host.id(), SIGINT);
    let status = wait_exit(&mut host, 20);
    assert_eq!(
        status.code(),
        Some(128 + SIGINT),
        "the exit code after Ctrl-C"
    );
    assert!(
        wait_for(&dir.join("received"), 10),
        "the game did not receive SIGINT"
    );
    assert_eq!(
        fs::read_to_string(dir.join("received")).unwrap(),
        SIGINT.to_string(),
        "the signal the game received"
    );
    let pushes = fs::read_to_string(dir.join("pushes")).unwrap_or_default();
    assert_eq!(
        pushes.lines().count(),
        1,
        "the exit push must run exactly once"
    );
    assert!(dir.join("pushed").exists(), "the exit push did not run");
    assert!(!dir.join("mark").exists(), "playing.json mark is still set");
}

#[test]
fn the_game_that_ignores_sigint_is_killed_after_three_seconds() {
    let dir = scratch("int-ignore");
    let mut host = spawn_host_with(&dir, false, true);
    assert!(wait_for(&dir.join("started"), 20), "the game did not start");
    let pid: u32 = fs::read_to_string(dir.join("game.pid"))
        .expect("the game's pid")
        .parse()
        .expect("a pid");
    let asked = Instant::now();
    send(host.id(), SIGINT);
    let status = wait_exit(&mut host, STOP_WAIT_SECS + 20);
    assert_eq!(
        status.code(),
        Some(128 + SIGINT),
        "the exit code after SIGINT"
    );
    assert!(
        asked.elapsed() >= Duration::from_secs(STOP_WAIT_SECS),
        "the game was ended before the bounded wait"
    );
    assert!(dir.join("pushed").exists(), "the exit push did not run");
    assert!(!dir.join("mark").exists(), "playing.json mark is still set");
    assert!(
        process_gone(pid),
        "the game {pid} still runs after the exit push"
    );
}
