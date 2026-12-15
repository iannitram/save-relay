// SPDX-License-Identifier: MIT
// Adapted from iannitram/ACNH-Universal at d088071a0c69674ad3d38ca55c1cb2a9a44c6b2e
// (crates/cli/tests/hub_serve.rs lines 100-234, MIT; see NOTICE): `hub publish`, `hub serve`,
// `hub pair`, and `hub pull` end-to-end over loopback TCP with y/n pairing prompts, closed-stdin
// EOF rejection, rotating `hub.log`, zero pairing digits in `hub.log`, and non-fatal tailnet bind
// fallback. Synthetic test files only — zero game data.
#![cfg(feature = "hub")]

use save_relay::cli::{answer_waiting, request_interrupt, run_with_net, Net};
use save_relay::clients::ClientSet;
use save_relay::creds::MemoryStore;
use save_relay::gamefiles::HostOs;
use save_relay::http::{Request, Response, Transport};
use save_relay::hub::host::{
    append_line_rotating, bind_listeners, rotating_log_hook, HUB_LOG_KEEP,
};
use save_relay::hub::{HostConfig, HubHost, RequestRecord, WaitingDevice};
use save_relay::local::LocalStore;
use save_relay::platform::{AppDirs, PathVars, Platform};
use save_relay::remote::MemoryRemote;
use save_relay::{Error, Result};
use serde_json::Value;
use std::fs;
use std::io::{BufRead, BufReader, Cursor, Write};
use std::net::{IpAddr, SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Monotonic counter keeping scratch directory names distinct within a test binary run.
static NEXT: AtomicUsize = AtomicUsize::new(0);

/// RAII temporary directory under `std::env::temp_dir()` removed on normal exit or panic.
struct TempDir(PathBuf);

impl TempDir {
    /// Allocate a fresh empty scratch folder tagged with `label`.
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "save-relay-cli-hub-serve-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    /// Return the scratch folder path.
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    /// Remove the scratch folder and everything created inside it.
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// RAII wrapper around a spawned `save-relay hub serve` child process ensuring cleanup on drop.
struct ServeChild {
    child: Option<Child>,
}

impl ServeChild {
    /// Wrap a newly spawned `hub serve` child process.
    fn new(child: Child) -> Self {
        Self { child: Some(child) }
    }

    /// Ask the child `hub serve` process to stop cleanly (via `SIGTERM` on Unix, `kill` elsewhere)
    /// and return its exit status.
    fn stop_cleanly(&mut self) -> std::process::ExitStatus {
        let mut child = self.child.take().expect("hub serve child already stopped");
        #[cfg(unix)]
        {
            extern "C" {
                fn kill(pid: i32, sig: i32) -> i32;
            }
            const SIGTERM: i32 = 15;
            // SAFETY: sends SIGTERM to our live child process id.
            let sent = unsafe { kill(child.id() as i32, SIGTERM) };
            assert_eq!(sent, 0, "SIGTERM to hub serve failed");
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            loop {
                if let Some(status) = child.try_wait().unwrap() {
                    return status;
                }
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    return child.wait().unwrap();
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        #[cfg(not(unix))]
        {
            let _ = child.kill();
            child.wait().unwrap()
        }
    }
}

impl Drop for ServeChild {
    /// Kill and reap the child process if the test exits early or panics.
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Offline HTTP transport for in-process `run_with_net` tests.
struct NoNetwork;

impl Transport for NoNetwork {
    /// Refuse every HTTP request in offline hub tests.
    fn send(&self, _: &Request) -> Result<Response> {
        Err(Error::Unreachable("no network in this test".into()))
    }
}

/// Browser opener stub for in-process `run_with_net` tests.
fn no_browser(_: &str) -> Result<()> {
    Err(Error::SignInFailed("no browser in this test".into()))
}

/// Resolve `AppDirs` for an isolated test `home` folder using the same variables `base_command` sets.
fn dirs_for(home: &Path) -> AppDirs {
    let vars = PathVars::from_env(Platform::current(), &|key| match key {
        "HOME" | "USERPROFILE" => Some(home.display().to_string()),
        "LOCALAPPDATA" | "XDG_DATA_HOME" => Some(home.join("data").display().to_string()),
        "APPDATA" | "XDG_CONFIG_HOME" => Some(home.join("config").display().to_string()),
        _ => None,
    })
    .unwrap();
    AppDirs::from_vars(&vars)
}

/// Build an isolated `save-relay` subprocess `Command` rooted at `home` with deterministic
/// machine name `machine` and isolated file-backed debug credentials.
fn base_command(home: &Path, machine: &str, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_save-relay"));
    command
        .args(args)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("LOCALAPPDATA", home.join("data"))
        .env("APPDATA", home.join("config"))
        .env("XDG_DATA_HOME", home.join("data"))
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("HOSTNAME", machine)
        .env("COMPUTERNAME", machine)
        .env("SAVE_RELAY_TEST_CREDS_FILE", home.join("test-creds.json"));
    command
}

/// Run a `save-relay` subprocess to completion with optional `input` written to its stdin.
fn run_cli(home: &Path, machine: &str, args: &[&str], input: Option<&str>) -> Output {
    let mut child = base_command(home, machine, args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    if let Some(input) = input {
        stdin.write_all(input.as_bytes()).unwrap();
    }
    drop(stdin);
    child.wait_with_output().unwrap()
}

/// Keeps port selection and the bind that follows it from overlapping across parallel tests.
static PORT_LOCK: Mutex<()> = Mutex::new(());

/// Return a `127.0.0.1:<port>` address from a listener bound to port 0.
fn ephemeral_loopback_address() -> String {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .to_string()
}

/// True when `message` reports a port taken between selecting it and binding it.
fn is_port_in_use(message: &str) -> bool {
    message.contains("Address already in use")
        || message.contains("Only one usage of each socket address")
        || message.contains("(os error 48)")
        || message.contains("(os error 98)")
        || message.contains("(os error 10048)")
}

/// A spawned `hub serve` child whose startup lines through `pairing armed` were already read.
struct ServingHub {
    address: String,
    guard: ServeChild,
    stdin: Option<std::process::ChildStdin>,
    stdout: BufReader<std::process::ChildStdout>,
    prefix: Vec<String>,
}

/// Start `hub serve --pair` on a fresh ephemeral loopback address, retrying if a parallel test
/// claims the port before the child binds it.
fn start_hub_serve(
    home: &Path,
    machine: &str,
    pipe_stdin: bool,
    tailnet_addr: Option<&str>,
) -> ServingHub {
    let _lock = PORT_LOCK.lock().unwrap();
    loop {
        let address = ephemeral_loopback_address();
        let mut command = base_command(
            home,
            machine,
            &[
                "hub",
                "serve",
                "--app",
                "demo-game",
                "--name",
                "hub",
                "--address",
                &address,
                "--pair",
            ],
        );
        if let Some(tailnet_addr) = tailnet_addr {
            command.env("SAVE_RELAY_TEST_TAILNET_ADDR", tailnet_addr);
        }
        let mut raw_child = command
            .stdin(if pipe_stdin {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stdin = if pipe_stdin {
            Some(raw_child.stdin.take().unwrap())
        } else {
            None
        };
        let stdout = raw_child.stdout.take().unwrap();
        let guard = ServeChild::new(raw_child);
        let mut reader = BufReader::new(stdout);
        let mut prefix = Vec::new();
        let mut retry = false;
        loop {
            let mut line = String::new();
            let n = reader.read_line(&mut line).unwrap();
            if n == 0 {
                break;
            }
            let trimmed = line.trim_end_matches(&['\r', '\n'][..]).to_owned();
            if is_port_in_use(&trimmed) {
                retry = true;
            }
            if trimmed.contains("pairing armed") {
                return ServingHub {
                    address,
                    guard,
                    stdin,
                    stdout: reader,
                    prefix,
                };
            }
            prefix.push(trimmed);
        }
        if !retry {
            panic!("hub serve exited before pairing armed; saw {prefix:?}");
        }
        drop(guard);
    }
}

/// Bind `bind_listeners` on a fresh ephemeral loopback primary, retrying on a port collision.
fn bind_listeners_retrying(tailnet: IpAddr) -> (SocketAddr, Vec<TcpListener>) {
    let _lock = PORT_LOCK.lock().unwrap();
    loop {
        let address: SocketAddr = ephemeral_loopback_address().parse().unwrap();
        match bind_listeners(address, Some(tailnet)) {
            Ok(listeners) => return (address, listeners),
            Err(error) if is_port_in_use(&error.to_string()) => continue,
            Err(error) => panic!("bind_listeners failed: {error}"),
        }
    }
}

/// Check that `line` strictly matches `hub: <addr> <device> <op> sent <n> bytes in <s> s: ok|failed (...)`.
fn is_valid_hub_request_line(line: &str) -> bool {
    let Some(rest) = line.strip_prefix("hub: ") else {
        return false;
    };
    let mut parts = rest.splitn(4, ' ');
    let (Some(addr), Some(device), Some(op), Some(tail)) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    if addr.is_empty() || device.is_empty() || !matches!(op, "pair" | "files" | "?") {
        return false;
    }
    let Some(after_sent) = tail.strip_prefix("sent ") else {
        return false;
    };
    let Some((bytes_str, after_bytes)) = after_sent.split_once(" bytes in ") else {
        return false;
    };
    if bytes_str.parse::<u64>().is_err() {
        return false;
    }
    let Some((secs_str, outcome)) = after_bytes.split_once(" s: ") else {
        return false;
    };
    if secs_str.parse::<u64>().is_err() {
        return false;
    }
    outcome == "ok" || (outcome.starts_with("failed (") && outcome.ends_with(')'))
}

/// End-to-end test: publish synthetic files, run `hub serve --pair`, pair a `hub pair` process
/// answering `y\n` on both sides, serve `hub pull`, verify stdout & `hub.log` format, and ensure
/// pairing digits never appear in `hub.log`.
#[test]
fn publish_then_serve_pairs_on_y_serves_pull_and_logs_without_pairing_digits() {
    let Some(os) = HostOs::current().filter(|os| *os != HostOs::Threeds) else {
        return;
    };
    let root = TempDir::new("e2e");
    let source = root.path().join("prepared");
    fs::create_dir_all(source.join("data")).unwrap();
    fs::write(source.join("player"), b"synthetic player binary").unwrap();
    fs::write(source.join("data/config.bin"), vec![0x5Au8; 512]).unwrap();

    let server_home = root.path().join("server");
    let published = run_cli(
        &server_home,
        "server",
        &[
            "hub",
            "publish",
            "--app",
            "demo-game",
            "--os",
            os.token(),
            "--from",
            source.to_str().unwrap(),
            "--build-id",
            "build-528",
        ],
        None,
    );
    assert!(
        published.status.success(),
        "{}",
        String::from_utf8_lossy(&published.stderr)
    );

    let started = start_hub_serve(&server_home, "server", true, None);
    let address = started.address;
    let mut guard = started.guard;
    let mut hub_stdin = started.stdin.expect("hub serve stdin must be piped");
    let mut reader = started.stdout;
    let mut stdout_lines = started.prefix;
    let mut next_line = |lines: &mut Vec<String>| -> String {
        let mut line = String::new();
        let n = reader.read_line(&mut line).unwrap();
        assert!(n > 0, "hub serve exited unexpectedly; saw {lines:?}");
        let trimmed = line.trim_end_matches(&['\r', '\n'][..]).to_owned();
        lines.push(trimmed.clone());
        trimmed
    };

    assert!(
        stdout_lines
            .iter()
            .any(|l| l == &format!("Hub listening on {address}")),
        "{stdout_lines:?}"
    );

    // 1. Pair `client` answering `y\n` on both sides.
    let client_home = root.path().join("client");
    let (paired, digits) = std::thread::scope(|scope| {
        let device = scope.spawn(|| {
            run_cli(
                &client_home,
                "client",
                &[
                    "hub",
                    "pair",
                    "--app",
                    "demo-game",
                    "--address",
                    &address,
                    "--hub",
                    "hub",
                ],
                Some("y\n"),
            )
        });
        let digits = loop {
            let line = next_line(&mut stdout_lines);
            if let Some(digits) = line.strip_prefix("client wants to pair: ") {
                break digits.to_owned();
            }
        };
        hub_stdin.write_all(b"y\n").unwrap();
        hub_stdin.flush().unwrap();
        (device.join().unwrap(), digits)
    });

    assert_eq!(digits.len(), 6, "{digits}");
    assert!(digits.bytes().all(|b| b.is_ascii_digit()), "{digits}");
    assert!(
        paired.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&paired.stdout),
        String::from_utf8_lossy(&paired.stderr)
    );
    let client_pair_stdout = String::from_utf8_lossy(&paired.stdout);
    assert!(
        client_pair_stdout.contains(&format!("Check that hub 'hub' shows code {digits}")),
        "{client_pair_stdout}"
    );

    // 2. Pull the published synthetic build into `dest` staged under `state`.
    let dest = client_home.join("dest");
    let state = client_home.join("state");
    let pulled = run_cli(
        &client_home,
        "client",
        &[
            "hub",
            "pull",
            "--app",
            "demo-game",
            "--address",
            &address,
            "--dest",
            dest.to_str().unwrap(),
            "--state",
            state.to_str().unwrap(),
        ],
        None,
    );
    assert!(
        pulled.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&pulled.stdout),
        String::from_utf8_lossy(&pulled.stderr)
    );
    assert_eq!(
        fs::read(dest.join("player")).unwrap(),
        b"synthetic player binary"
    );
    assert_eq!(
        fs::read(dest.join("data/config.bin")).unwrap(),
        vec![0x5Au8; 512]
    );

    // 3. Send an unpaired `Files` TCP request to the hub so the hub rejects it and logs `failed (...)`.
    {
        use save_relay::hub::{connect, Operation, RouteWire};
        let mut stream = connect(
            address.parse().unwrap(),
            &RouteWire::for_app("demo-game"),
            Operation::Files,
            "intruder",
            os,
        )
        .unwrap();
        let mut buf = [0u8; 16];
        let _ = std::io::Read::read(&mut stream, &mut buf);
    }

    // Read until all three request lines (`client pair`, `client files`, `unpaired files`) appear on stdout.
    while stdout_lines
        .iter()
        .filter(|line| line.starts_with("hub: "))
        .count()
        < 3
    {
        let _ = next_line(&mut stdout_lines);
    }

    drop(hub_stdin);
    let exit_status = guard.stop_cleanly();
    #[cfg(unix)]
    assert!(
        exit_status.success(),
        "expected clean exit 0 on SIGTERM, got {exit_status}"
    );
    #[cfg(not(unix))]
    let _ = exit_status;

    for rem in reader.lines() {
        let Ok(line) = rem else { break };
        stdout_lines.push(line);
    }

    let stdout_req_lines: Vec<&String> = stdout_lines
        .iter()
        .filter(|line| line.starts_with("hub: "))
        .collect();
    assert_eq!(stdout_req_lines.len(), 3, "{stdout_lines:?}");
    for line in &stdout_req_lines {
        assert!(
            is_valid_hub_request_line(line),
            "invalid stdout request line: {line}"
        );
        assert!(
            !line.contains(&digits),
            "pairing digits leaked on stdout log line: {line}"
        );
    }

    let log_path = dirs_for(&server_home).data.join("hub.log");
    let log_text = fs::read_to_string(&log_path).unwrap();
    assert!(
        !log_text.contains(&digits),
        "six pairing digits {digits} must NEVER appear in hub.log:\n{log_text}"
    );
    let log_lines: Vec<&str> = log_text.lines().collect();
    assert_eq!(log_lines.len(), 3, "{log_text}");
    for line in &log_lines {
        assert!(
            is_valid_hub_request_line(line),
            "invalid hub.log line: {line}"
        );
    }
    assert!(
        log_lines
            .iter()
            .any(|l| l.contains(" client pair sent ") && l.ends_with(" s: ok")),
        "{log_text}"
    );
    assert!(
        log_lines
            .iter()
            .any(|l| l.contains(" client files sent ") && l.ends_with(" s: ok")),
        "{log_text}"
    );
    assert!(
        log_lines
            .iter()
            .any(|l| l.contains(" unpaired files sent ") && l.contains(" s: failed (")),
        "{log_text}"
    );
}

/// Closed stdin (EOF) on `hub serve --pair` automatically answers `No`, logs no pairing digits,
/// does not hang or panic, and leaves both sides unpaired.
#[test]
fn closed_stdin_on_hub_serve_answers_no_automatically_and_device_is_not_paired() {
    if HostOs::current()
        .filter(|os| *os != HostOs::Threeds)
        .is_none()
    {
        return;
    }
    let root = TempDir::new("eof");
    let server_home = root.path().join("server");
    let client_home = root.path().join("client");

    let started = start_hub_serve(&server_home, "server", false, None);
    let address = started.address;
    let mut guard = started.guard;
    let mut reader = started.stdout;
    let mut seen = started.prefix;
    let mut next_line = |lines: &mut Vec<String>| -> String {
        let mut line = String::new();
        let n = reader.read_line(&mut line).unwrap();
        assert!(n > 0, "hub serve exited unexpectedly; saw {lines:?}");
        let trimmed = line.trim_end_matches(&['\r', '\n'][..]).to_owned();
        lines.push(trimmed.clone());
        trimmed
    };

    let paired = run_cli(
        &client_home,
        "client",
        &[
            "hub",
            "pair",
            "--app",
            "demo-game",
            "--address",
            &address,
            "--hub",
            "hub",
        ],
        Some("y\n"),
    );
    assert!(
        !paired.status.success(),
        "EOF on hub serve must refuse pairing; stdout={}",
        String::from_utf8_lossy(&paired.stdout)
    );

    while !seen.iter().any(|line| line.starts_with("hub: ")) {
        let _ = next_line(&mut seen);
    }

    let prompt_line = seen
        .iter()
        .find_map(|line| line.strip_prefix("client wants to pair: "))
        .expect("expected waiting device prompt on stdout")
        .to_owned();
    assert_eq!(prompt_line.len(), 6);
    assert!(seen.iter().any(|line| line == "Refused client"), "{seen:?}");

    let _ = guard.stop_cleanly();

    let log_path = dirs_for(&server_home).data.join("hub.log");
    let log_text = fs::read_to_string(&log_path).unwrap();
    assert!(
        !log_text.contains(&prompt_line),
        "six digits leaked into hub.log on refused pairing: {log_text}"
    );
    assert!(
        log_text
            .lines()
            .all(|line| is_valid_hub_request_line(line) && line.contains(" s: failed (")),
        "{log_text}"
    );

    // Neither side recorded a paired peer.
    for (home, label) in [(&server_home, "server"), (&client_home, "client")] {
        let peers_out = run_cli(
            home,
            label,
            &["hub", "peers", "--app", "demo-game", "--json"],
            None,
        );
        assert!(peers_out.status.success());
        let env: Value = serde_json::from_slice(&peers_out.stdout).unwrap();
        assert_eq!(
            env["data"]["peers"],
            serde_json::json!([]),
            "{label}: {env}"
        );
    }
}

/// `hub.log` rotates at the byte limit and keeps five files (`hub.log` .. `hub.4.log`), both
/// sequentially and under parallel multi-threaded request writers.
#[test]
fn hub_log_rotates_at_the_byte_limit_and_keeps_five_files_with_parallel_writers() {
    let root = TempDir::new("rotate");

    // 1. Deterministic ordering check with a small 20-byte limit.
    let seq_dir = root.path().join("seq");
    let seq_log = seq_dir.join("hub.log");
    for i in 0..100usize {
        append_line_rotating(&seq_log, &format!("{i:04}"), 20, HUB_LOG_KEEP).unwrap();
    }
    let expected_names = [
        "hub.log",
        "hub.1.log",
        "hub.2.log",
        "hub.3.log",
        "hub.4.log",
    ];
    for name in expected_names {
        assert!(seq_dir.join(name).is_file(), "{name} missing");
    }
    assert!(!seq_dir.join("hub.5.log").exists());

    // 2. Parallel request writers sharing one `rotating_log_hook` Mutex lock with a small limit.
    let par_dir = root.path().join("par");
    let par_log = par_dir.join("hub.log");
    let captured_stdout = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink_clone = Arc::clone(&captured_stdout);
    let hook = rotating_log_hook(
        par_log,
        220,
        HUB_LOG_KEEP,
        Some(Arc::new(move |line: &str| {
            sink_clone.lock().unwrap().push(line.to_owned());
        })),
    );
    let addr: SocketAddr = "127.0.0.1:50123".parse().unwrap();

    std::thread::scope(|scope| {
        for t in 0..8u64 {
            let hook = Arc::clone(&hook);
            scope.spawn(move || {
                for n in 0..30u64 {
                    let result = if (t + n) % 5 == 0 {
                        Err("hub: refused".to_owned())
                    } else {
                        Ok(())
                    };
                    hook(&RequestRecord {
                        addr: Some(addr),
                        device: Some(format!("worker-{t}")),
                        op: Some("files"),
                        bytes_sent: t * 1000 + n,
                        elapsed: Duration::from_secs(2),
                        result,
                    });
                }
            });
        }
    });

    assert_eq!(captured_stdout.lock().unwrap().len(), 8 * 30);
    for name in expected_names {
        let text = fs::read_to_string(par_dir.join(name)).unwrap();
        assert!(!text.is_empty(), "{name} must have content");
        for line in text.lines() {
            assert!(
                is_valid_hub_request_line(line),
                "torn or malformed line in {name}: {line}"
            );
        }
    }
    assert!(!par_dir.join("hub.5.log").exists());
    assert_eq!(fs::read_dir(&par_dir).unwrap().count(), HUB_LOG_KEEP);
}

/// If the second/tailnet bind fails (tested with an unbindable `100.64.255.254` tailnet address),
/// both `bind_listeners` and `save-relay hub serve` still serve the primary home address.
#[test]
fn failed_tailnet_bind_is_non_fatal_and_hub_still_serves_primary_home_address() {
    let Some(os) = HostOs::current().filter(|os| *os != HostOs::Threeds) else {
        return;
    };
    let root = TempDir::new("tailnet-fallback");
    let unbindable_tailnet: IpAddr = "100.64.255.254".parse().unwrap();

    // 1. Library seam (`bind_listeners` + `HubHost::start`): unbindable second address falls back
    //    cleanly to the primary home address.
    let (lib_primary, listeners) = bind_listeners_retrying(unbindable_tailnet);
    assert_eq!(listeners.len(), 1);
    let host = HubHost::start(
        listeners,
        HostConfig {
            app_id: "demo-game".into(),
            name: "hub".into(),
            targets: vec![os],
            hub_dir: root.path().join("lib-hub"),
            store: Arc::new(MemoryStore::new()),
            files: None,
            pair: false,
            announce: false,
            on_request: None,
        },
    )
    .unwrap();
    assert_eq!(host.addresses(), vec![lib_primary]);
    host.stop();

    // 2. Subprocess CLI test (`save-relay hub serve` with `SAVE_RELAY_TEST_TAILNET_ADDR=100.64.255.254`):
    //    the hub still starts, pairs, and serves `hub pull` on the primary home address.
    let source = root.path().join("prepared");
    fs::create_dir_all(&source).unwrap();
    fs::write(source.join("boot.bin"), b"primary-still-serves").unwrap();

    let server_home = root.path().join("server");
    let pub_out = run_cli(
        &server_home,
        "server",
        &[
            "hub",
            "publish",
            "--app",
            "demo-game",
            "--os",
            os.token(),
            "--from",
            source.to_str().unwrap(),
        ],
        None,
    );
    assert!(pub_out.status.success());

    let started = start_hub_serve(&server_home, "server", true, Some("100.64.255.254"));
    let address = started.address;
    let mut guard = started.guard;
    let mut hub_stdin = started.stdin.expect("hub serve stdin must be piped");
    let listening_lines: Vec<String> = started
        .prefix
        .iter()
        .filter(|line| line.starts_with("Hub listening on "))
        .cloned()
        .collect();
    let mut lines = started.stdout.lines();
    let mut next_line = || lines.next().expect("hub serve exited early").unwrap();

    assert_eq!(
        listening_lines,
        vec![format!("Hub listening on {address}")],
        "only primary address should be bound when tailnet bind fails"
    );

    let client_home = root.path().join("client");
    let paired = std::thread::scope(|scope| {
        let device = scope.spawn(|| {
            run_cli(
                &client_home,
                "client",
                &[
                    "hub",
                    "pair",
                    "--app",
                    "demo-game",
                    "--address",
                    &address,
                    "--hub",
                    "hub",
                ],
                Some("y\n"),
            )
        });
        loop {
            if next_line().starts_with("client wants to pair: ") {
                break;
            }
        }
        hub_stdin.write_all(b"y\n").unwrap();
        hub_stdin.flush().unwrap();
        device.join().unwrap()
    });
    assert!(paired.status.success());

    let dest = client_home.join("dest");
    let state = client_home.join("state");
    let pulled = run_cli(
        &client_home,
        "client",
        &[
            "hub",
            "pull",
            "--app",
            "demo-game",
            "--address",
            &address,
            "--dest",
            dest.to_str().unwrap(),
            "--state",
            state.to_str().unwrap(),
        ],
        None,
    );
    assert!(pulled.status.success());
    assert_eq!(
        fs::read(dest.join("boot.bin")).unwrap(),
        b"primary-still-serves"
    );

    drop(hub_stdin);
    let _ = guard.stop_cleanly();
}

/// Verify `save-relay hub --help` documents every subcommand and `hub serve` flags, `--json` on
/// `hub serve` is refused cleanly with `Error::Usage`, `answer_waiting` handles reprompt/EOF, and
/// in-process `run_with_net` stops cleanly on `request_interrupt()`.
#[test]
fn hub_help_lists_all_subcommands_and_serve_validates_flags_json_and_in_process_stop() {
    let root = TempDir::new("cli-checks");
    let home = root.path().join("home");

    // 1. `save-relay hub --help` documents all 8 subcommands and `serve`'s flags.
    let help_out = run_cli(&home, "host", &["hub", "--help"], None);
    assert!(help_out.status.success());
    let help_text = String::from_utf8_lossy(&help_out.stdout);
    for expected in [
        "hub publish",
        "hub serve --app <id> --name <name> --address <ip:port> [--pair]",
        "hub find",
        "hub pair",
        "hub paired",
        "hub peers",
        "hub forget",
        "hub pull",
    ] {
        assert!(
            help_text.contains(expected),
            "missing `{expected}` in `hub --help`:\n{help_text}"
        );
    }

    // 2. `--json` and invalid/missing flags on `hub serve` return exit code 2 with `command: "hub-serve"`.
    for bad in [
        &[
            "hub",
            "serve",
            "--app",
            "demo-game",
            "--name",
            "hub",
            "--address",
            "127.0.0.1:8420",
            "--json",
        ][..],
        &["hub", "serve", "--json"][..],
        &["hub", "serve", "--app", "demo-game", "--json"][..],
        &[
            "hub",
            "serve",
            "--app",
            "demo-game",
            "--name",
            "hub",
            "--json",
        ][..],
        &[
            "hub",
            "serve",
            "--app",
            "demo-game",
            "--name",
            "hub",
            "--address",
            "8.8.8.8:8420",
            "--json",
        ][..],
        &[
            "hub",
            "serve",
            "--app",
            "demo-game",
            "--name",
            "hub",
            "--address",
            "127.0.0.1:0",
            "--json",
        ][..],
    ] {
        let out = run_cli(&home, "host", bad, None);
        assert_eq!(out.status.code(), Some(2), "{bad:?}");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert_eq!(stdout.trim_end().lines().count(), 1, "{stdout}");
        let env: Value = serde_json::from_str(stdout.trim_end()).unwrap();
        assert_eq!(env["ok"], false);
        assert_eq!(env["command"], "hub-serve");
        assert_eq!(env["error"]["code"], "usage");
    }

    // 3. `answer_waiting` unit coverage for `y`, reprompt + `n`, EOF, and stopped-waiting peer.
    let waiting = WaitingDevice {
        id: 7,
        device: "handheld".into(),
        digits: "482910".into(),
    };
    let mut out = Vec::new();
    assert!(
        answer_waiting(&waiting, &mut Cursor::new(b"y\n"), &mut out, &|id, yes| {
            id == 7 && yes
        })
        .unwrap()
    );
    let out_str = String::from_utf8(out).unwrap();
    assert!(out_str.contains("handheld wants to pair: 482910"));
    assert!(out_str.contains("Paired with handheld once it confirms too"));

    let mut eof_out = Vec::new();
    assert!(!answer_waiting(&waiting, &mut Cursor::new(b""), &mut eof_out, &|_, _| true).unwrap());
    assert!(String::from_utf8(eof_out)
        .unwrap()
        .contains("Refused handheld"));

    let mut gone_out = Vec::new();
    assert!(!answer_waiting(
        &waiting,
        &mut Cursor::new(b"maybe\nn\n"),
        &mut gone_out,
        &|_, _| false
    )
    .unwrap());
    let gone_str = String::from_utf8(gone_out).unwrap();
    assert!(gone_str.contains("Please answer y or n: "));
    assert!(gone_str.contains("handheld stopped waiting"));

    // 4. In-process `run_with_net` clean shutdown via `request_interrupt()`.
    let vars = PathVars {
        home: root.path().join("inproc-home"),
        data: root.path().join("inproc-data"),
        config: root.path().join("inproc-config"),
        documents: None,
    };
    let store = LocalStore::new(AppDirs::from_vars(&vars));
    let creds = MemoryStore::new();
    let (code, captured) = {
        let _lock = PORT_LOCK.lock().unwrap();
        loop {
            let address = ephemeral_loopback_address();
            let args: Vec<String> = [
                "hub",
                "serve",
                "--app",
                "demo-game",
                "--name",
                "hub",
                "--address",
                &address,
            ]
            .into_iter()
            .map(String::from)
            .collect();

            let (code, captured) = std::thread::scope(|scope| {
                let stopper = scope.spawn(|| {
                    std::thread::sleep(Duration::from_millis(120));
                    request_interrupt();
                });
                let net = Net {
                    transport: Arc::new(NoNetwork),
                    open_browser: &no_browser,
                    clients: ClientSet::shipped(),
                    game_mode: false,
                    clock: || 1_793_476_260,
                };
                let mut captured = Vec::new();
                let code = run_with_net(
                    &args,
                    &mut std::io::empty(),
                    &mut captured,
                    &MemoryRemote::new(),
                    &creds,
                    &store,
                    &vars,
                    1_793_476_260,
                    &net,
                );
                stopper.join().unwrap();
                (code, captured)
            });
            if code != 0 && is_port_in_use(&String::from_utf8_lossy(&captured)) {
                continue;
            }
            break (code, captured);
        }
    };
    assert_eq!(code, 0);
    let text = String::from_utf8(captured).unwrap();
    assert!(text.contains("Hub listening; pairing off"), "{text}");
}
