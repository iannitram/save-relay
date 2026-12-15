//! Host integration tests for the 3DS TLS proof (#623): generates an ephemeral CA plus valid,
//! wrong-host, expired, and untrusted leaf certificates with `openssl`, serves them over local
//! Python 3 `ssl` sockets on `localhost`, and exercises [`CurlTransport::with_ca_bundle`] and
//! [`save_relay_3ds::tls_proof::run_proof`].

use save_relay::http::Request;
use save_relay_3ds::http::{is_tls_refusal, CurlTransport, TlsProbe};
use save_relay_3ds::tls_proof::{
    contains_secret_marker, run_proof, write_report_file, CheckOutcome, TlsProofReport,
    TlsProofTargets,
};
use std::fs;
use std::io::{BufRead, BufReader};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

/// RAII temporary scratch directory that removes all generated keys, certificates, and report
/// files on normal exit or panic (#768).
struct TempDir(PathBuf);

impl TempDir {
    /// Allocate a fresh per-test scratch directory under `std::env::temp_dir()`.
    fn new(label: &str) -> Self {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let seq = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "save-relay-3ds-tls-proof-{label}-{}-{stamp}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }

    /// Path to the scratch directory.
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    /// Remove the scratch directory and all generated certificate files.
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Generated ephemeral test CA and leaf certificate/key pairs.
struct TestPki {
    ca_pem: PathBuf,
    good_cert: PathBuf,
    good_key: PathBuf,
    wrong_cert: PathBuf,
    wrong_key: PathBuf,
    expired_cert: PathBuf,
    expired_key: PathBuf,
    untrusted_cert: PathBuf,
    untrusted_key: PathBuf,
}

/// Run `openssl` inside `workdir` and panic with stdout/stderr if it fails.
fn run_openssl(workdir: &Path, args: &[&str]) {
    let output = Command::new("openssl")
        .current_dir(workdir)
        .args(args)
        .output()
        .expect("spawn openssl");
    assert!(
        output.status.success(),
        "openssl {:?} failed ({}):\nstdout: {}\nstderr: {}",
        args,
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

/// Generate an ephemeral CA (`ca.pem`) and leaf certificates (`good` for `localhost`, `wrong` for
/// `wrong.example.test`, `expired` for `localhost` in 2020, plus an `untrusted` self-signed cert)
/// using portable `openssl req` + `openssl ca` flags supported on both OpenSSL (Linux) and
/// LibreSSL (macOS).
fn build_test_pki(dir: &Path) -> TestPki {
    fs::create_dir_all(dir.join("newcerts")).unwrap();
    fs::write(dir.join("index.txt"), b"").unwrap();
    fs::write(dir.join("serial"), b"1000\n").unwrap();
    fs::write(
        dir.join("ca.cnf"),
        "\
[ ca ]
default_ca = CA_default

[ CA_default ]
dir = .
database = ./index.txt
new_certs_dir = ./newcerts
certificate = ./ca.pem
serial = ./serial
private_key = ./ca.key
default_md = sha256
policy = policy_any
unique_subject = no
copy_extensions = none

[ policy_any ]
commonName = supplied

[ req ]
distinguished_name = req_dn
prompt = no
x509_extensions = v3_ca

[ req_dn ]
CN = save-relay-3ds-test-ca

[ v3_ca ]
basicConstraints = critical, CA:TRUE
keyUsage = critical, keyCertSign, cRLSign
subjectKeyIdentifier = hash

[ v3_localhost ]
basicConstraints = critical, CA:FALSE
keyUsage = critical, digitalSignature, keyEncipherment
extendedKeyUsage = serverAuth
subjectAltName = DNS:localhost, IP:127.0.0.1

[ v3_wrong ]
basicConstraints = critical, CA:FALSE
keyUsage = critical, digitalSignature, keyEncipherment
extendedKeyUsage = serverAuth
subjectAltName = DNS:wrong.example.test
",
    )
    .unwrap();

    run_openssl(
        dir,
        &[
            "req",
            "-x509",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-keyout",
            "ca.key",
            "-out",
            "ca.pem",
            "-days",
            "3650",
            "-config",
            "ca.cnf",
            "-extensions",
            "v3_ca",
        ],
    );

    for (name, cn, ext, start, end) in [
        (
            "good",
            "localhost",
            "v3_localhost",
            "20250101000000Z",
            "20350101000000Z",
        ),
        (
            "wrong",
            "wrong.example.test",
            "v3_wrong",
            "20250101000000Z",
            "20350101000000Z",
        ),
        (
            "expired",
            "localhost",
            "v3_localhost",
            "20200101000000Z",
            "20200102000000Z",
        ),
    ] {
        let req_cnf = format!("{name}_req.cnf");
        fs::write(
            dir.join(&req_cnf),
            format!("[ req ]\ndistinguished_name = dn\nprompt = no\n[ dn ]\nCN = {cn}\n"),
        )
        .unwrap();
        let key = format!("{name}.key");
        let csr = format!("{name}.csr");
        let pem = format!("{name}.pem");
        run_openssl(
            dir,
            &[
                "req", "-new", "-newkey", "rsa:2048", "-nodes", "-keyout", &key, "-out", &csr,
                "-config", &req_cnf,
            ],
        );
        run_openssl(
            dir,
            &[
                "ca",
                "-batch",
                "-notext",
                "-config",
                "ca.cnf",
                "-extensions",
                ext,
                "-startdate",
                start,
                "-enddate",
                end,
                "-in",
                &csr,
                "-out",
                &pem,
            ],
        );
    }

    // Separate self-signed CA + leaf for `localhost` that is NOT in `ca.pem`.
    fs::write(
        dir.join("untrusted.cnf"),
        "\
[ req ]
distinguished_name = dn
prompt = no
x509_extensions = v3_leaf

[ dn ]
CN = localhost

[ v3_leaf ]
basicConstraints = critical, CA:FALSE
keyUsage = critical, digitalSignature, keyEncipherment
extendedKeyUsage = serverAuth
subjectAltName = DNS:localhost, IP:127.0.0.1
",
    )
    .unwrap();
    run_openssl(
        dir,
        &[
            "req",
            "-x509",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-keyout",
            "untrusted.key",
            "-out",
            "untrusted.pem",
            "-days",
            "365",
            "-config",
            "untrusted.cnf",
            "-extensions",
            "v3_leaf",
        ],
    );

    TestPki {
        ca_pem: dir.join("ca.pem"),
        good_cert: dir.join("good.pem"),
        good_key: dir.join("good.key"),
        wrong_cert: dir.join("wrong.pem"),
        wrong_key: dir.join("wrong.key"),
        expired_cert: dir.join("expired.pem"),
        expired_key: dir.join("expired.key"),
        untrusted_cert: dir.join("untrusted.pem"),
        untrusted_key: dir.join("untrusted.key"),
    }
}

/// Background Python 3 local HTTPS server serving one or more TLS connections on `localhost:<port>`.
struct LocalTlsServer {
    port: u16,
    child: Child,
}

impl LocalTlsServer {
    /// Start a local TLS server presenting `cert_pem` + `key_pem` and answering HTTP requests with
    /// `status_line` and fixed JSON `{"error":"unauthenticated"}`.
    fn spawn(cert_pem: &Path, key_pem: &Path, status_line: &str) -> Self {
        let script = r#"
import select, socket, ssl, sys

cert_path, key_path, status_line = sys.argv[1], sys.argv[2], sys.argv[3]
ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
ctx.minimum_version = ssl.TLSVersion.TLSv1_2
ctx.load_cert_chain(certfile=cert_path, keyfile=key_path)

s4 = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
s4.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
s4.bind(("127.0.0.1", 0))
port = s4.getsockname()[1]
s4.listen(8)
listeners = [s4]

try:
    s6 = socket.socket(socket.AF_INET6, socket.SOCK_STREAM)
    s6.setsockopt(socket.IPPROTO_IPV6, socket.IPV6_V6ONLY, 1)
    s6.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    s6.bind(("::1", port))
    s6.listen(8)
    listeners.append(s6)
except OSError:
    pass

print(port, flush=True)

body = b'{"error":"unauthenticated"}'
reply = (
    f"HTTP/1.1 {status_line}\r\n"
    f"Content-Type: application/json\r\n"
    f"Content-Length: {len(body)}\r\n"
    f"Connection: close\r\n\r\n"
).encode("ascii") + body

for _ in range(4):
    ready, _, _ = select.select(listeners, [], [], 15.0)
    if not ready:
        break
    conn, _ = ready[0].accept()
    conn.settimeout(5.0)
    try:
        tls_conn = ctx.wrap_socket(conn, server_side=True)
        try:
            buf = b""
            while b"\r\n\r\n" not in buf and len(buf) < 16384:
                chunk = tls_conn.recv(4096)
                if not chunk:
                    break
                buf += chunk
            tls_conn.sendall(reply)
            tls_conn.unwrap()
        except (ssl.SSLError, OSError):
            pass
        finally:
            tls_conn.close()
    except (ssl.SSLError, OSError):
        conn.close()

for s in listeners:
    s.close()
"#;

        let mut child = Command::new("python3")
            .arg("-u")
            .arg("-c")
            .arg(script)
            .arg(cert_pem)
            .arg(key_pem)
            .arg(status_line)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn python3 TLS server");

        let stdout = child.stdout.take().expect("python3 stdout");
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        reader
            .read_line(&mut line)
            .expect("read bound port from python3 TLS server");
        let port: u16 = match line.trim().parse() {
            Ok(p) => p,
            Err(e) => {
                let output = child.wait_with_output().unwrap();
                panic!(
                    "failed to parse TLS server port from {:?} ({e}); stderr:\n{}",
                    line,
                    String::from_utf8_lossy(&output.stderr)
                );
            }
        };
        Self { port, child }
    }

    /// URL on `localhost` pointing at `path` on this server.
    fn url(&self, path: &str) -> String {
        format!("https://localhost:{}{path}", self.port)
    }
}

impl Drop for LocalTlsServer {
    /// Terminate and reap the background Python 3 server subprocess.
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Verify `CurlTransport` and `run_proof` pass a valid localhost cert and refuse wrong-host and expired certs.
#[test]
fn tls_proof_local_server_passes_good_cert_and_refuses_wrong_host_and_expired_certs() {
    let dir = TempDir::new("e2e");
    let pki = build_test_pki(dir.path());

    let good_srv = LocalTlsServer::spawn(&pki.good_cert, &pki.good_key, "400 Bad Request");
    let wrong_srv = LocalTlsServer::spawn(&pki.wrong_cert, &pki.wrong_key, "200 OK");
    let expired_srv = LocalTlsServer::spawn(&pki.expired_cert, &pki.expired_key, "200 OK");

    let transport =
        CurlTransport::with_ca_bundle("save-relay-tls-proof-test/0.1.0", &pki.ca_pem).unwrap();

    // Direct `probe_tls` assertions on each of the three certificates.
    let good_probe = transport
        .probe_tls(&Request::new("POST", &good_srv.url("/2/check/user")).body(b"{}".to_vec()))
        .expect("good localhost certificate must pass TLS verification");
    assert_eq!(good_probe.status, 400);
    assert!(
        good_probe.tls_version == "TLSv1.2" || good_probe.tls_version == "TLSv1.3",
        "unexpected TLS version: {:?}",
        good_probe.tls_version
    );
    assert!(
        good_probe.cert_subject.contains("localhost"),
        "expected certificate subject to mention localhost, got {:?}",
        good_probe.cert_subject
    );

    let wrong_err = transport
        .probe_tls(&Request::new("GET", &wrong_srv.url("/")))
        .expect_err("wrong-host certificate must be refused");
    assert!(
        is_tls_refusal(&wrong_err),
        "wrong-host failure must be a TLS verification refusal: {wrong_err:?}"
    );

    let expired_err = transport
        .probe_tls(&Request::new("GET", &expired_srv.url("/")))
        .expect_err("expired certificate must be refused");
    assert!(
        is_tls_refusal(&expired_err),
        "expired-cert failure must be a TLS verification refusal: {expired_err:?}"
    );

    // Full `run_proof` + `write_report_file` pipeline over the three local TLS servers.
    let targets = TlsProofTargets {
        dropbox_api_url: good_srv.url("/2/check/user"),
        wrong_host_url: wrong_srv.url("/"),
        expired_cert_url: expired_srv.url("/"),
    };
    let report = run_proof(&transport, &targets);
    assert!(report.dropbox_api_passed(), "{report:?}");
    assert!(report.wrong_host_passed(), "{report:?}");
    assert!(report.expired_cert_passed(), "{report:?}");
    assert!(report.passed(), "{report:?}");

    let out_file = dir.path().join("save-relay-tls-proof.txt");
    write_report_file(&out_file, &report).expect("write proof report");
    let written = fs::read_to_string(&out_file).expect("read written proof report");
    assert_eq!(written, report.to_text());
    assert!(!contains_secret_marker(&written), "{written}");

    let lines: Vec<&str> = written.lines().collect();
    assert_eq!(lines.len(), 5, "{lines:?}");
    assert_eq!(lines[0], "save-relay 3DS TLS proof (#623)");
    assert!(
        lines[1].starts_with("dropbox-api: PASS (TLSv1."),
        "{lines:?}"
    );
    assert!(lines[1].contains("subject:"), "{lines:?}");
    assert!(lines[1].contains("localhost"), "{lines:?}");
    assert!(lines[1].ends_with("HTTP 400)"), "{lines:?}");
    assert!(
        lines[2].starts_with("wrong-host: PASS (refused: "),
        "{lines:?}"
    );
    assert!(
        lines[3].starts_with("expired-cert: PASS (refused: "),
        "{lines:?}"
    );
    assert_eq!(lines[4], "RESULT: PASS");
}

/// Verify an untrusted CA is refused and a closed TCP port does not falsely pass a negative TLS check.
#[test]
fn tls_proof_untrusted_ca_is_refused_and_closed_port_does_not_count_as_negative_pass() {
    let dir = TempDir::new("untrusted");
    let pki = build_test_pki(dir.path());

    let good_srv = LocalTlsServer::spawn(&pki.good_cert, &pki.good_key, "400 Bad Request");
    let untrusted_srv = LocalTlsServer::spawn(&pki.untrusted_cert, &pki.untrusted_key, "200 OK");
    let expired_srv = LocalTlsServer::spawn(&pki.expired_cert, &pki.expired_key, "200 OK");

    let transport =
        CurlTransport::with_ca_bundle("save-relay-tls-proof-test/0.1.0", &pki.ca_pem).unwrap();

    // `untrusted_srv` serves CN=localhost / SAN=DNS:localhost, but signed by a CA not in `ca.pem`.
    let err = transport
        .probe_tls(&Request::new("GET", &untrusted_srv.url("/")))
        .expect_err("certificate from untrusted CA must be refused");
    assert!(is_tls_refusal(&err), "{err:?}");

    // Closed port (TCP connect refused, not a TLS certificate rejection) must fail the negative
    // check rather than reporting a false PASS.
    let closed_port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let targets = TlsProofTargets {
        dropbox_api_url: good_srv.url("/2/check/user"),
        wrong_host_url: format!("https://127.0.0.1:{closed_port}/"),
        expired_cert_url: expired_srv.url("/"),
    };
    let report = run_proof(&transport, &targets);
    assert!(report.dropbox_api_passed());
    assert!(!report.wrong_host_passed(), "{report:?}");
    assert!(report.expired_cert_passed());
    assert!(!report.passed());
    let text = report.to_text();
    assert!(
        text.contains("wrong-host: FAIL (not a TLS refusal: "),
        "{text}"
    );
    assert!(text.ends_with("RESULT: FAIL\n"), "{text}");
}

/// Verify accepting either negative certificate flips `RESULT: FAIL` and secret markers are redacted.
#[test]
fn tls_proof_accepting_wrong_host_or_expired_cert_flips_result_to_fail_and_redacts_secrets() {
    let dir = TempDir::new("negatives");
    let accepted_probe = TlsProbe {
        status: 200,
        tls_version: "TLSv1.2".into(),
        cert_subject: "CN=api.dropboxapi.com".into(),
    };
    let refused = CheckOutcome::TlsRefused(
        "badssl: libcurl error 60: peer certificate could not be verified".into(),
    );

    let wrong_accepted = TlsProofReport {
        dropbox_api: CheckOutcome::Connected(accepted_probe.clone()),
        wrong_host: CheckOutcome::Connected(accepted_probe.clone()),
        expired_cert: refused.clone(),
    };
    assert!(!wrong_accepted.passed());
    let wrong_text = wrong_accepted.to_text();
    assert!(
        wrong_text.contains("wrong-host: FAIL (accepted wrong host!"),
        "{wrong_text}"
    );
    assert!(wrong_text.ends_with("RESULT: FAIL\n"), "{wrong_text}");

    let expired_accepted = TlsProofReport {
        dropbox_api: CheckOutcome::Connected(accepted_probe),
        wrong_host: refused,
        expired_cert: CheckOutcome::Connected(TlsProbe {
            status: 200,
            tls_version: "TLSv1.2".into(),
            cert_subject: "CN=expired.badssl.com".into(),
        }),
    };
    assert!(!expired_accepted.passed());
    let expired_text = expired_accepted.to_text();
    assert!(
        expired_text.contains("expired-cert: FAIL (accepted expired certificate!"),
        "{expired_text}"
    );
    assert!(expired_text.ends_with("RESULT: FAIL\n"), "{expired_text}");

    // Even if hostile inputs contain secret/token markers, formatted lines and written files never
    // hold any secret or token strings.
    let hostile = TlsProofReport {
        dropbox_api: CheckOutcome::Connected(TlsProbe {
            status: 401,
            tls_version: "TLSv1.3".into(),
            cert_subject: "CN=api.dropboxapi.com Bearer leaked-secret refresh_token=tok123".into(),
        }),
        wrong_host: CheckOutcome::TlsRefused(
            "Authorization: Bearer tok456 access_token=tok789 libcurl error 60: bad cert".into(),
        ),
        expired_cert: CheckOutcome::TlsRefused(
            "client_secret=sec1 code_verifier=ver1 device_code=dev1 libcurl error 60: expired"
                .into(),
        ),
    };
    let out_path = dir.path().join("sanitized-proof.txt");
    write_report_file(&out_path, &hostile).unwrap();
    let sanitized = fs::read_to_string(&out_path).unwrap();
    assert!(!contains_secret_marker(&sanitized), "{sanitized}");
    for secret in [
        "leaked-secret",
        "tok123",
        "tok456",
        "tok789",
        "sec1",
        "ver1",
        "dev1",
    ] {
        assert!(
            !sanitized.contains(secret),
            "report leaked {secret:?}:\n{sanitized}"
        );
    }
}
