//! Host-testable TLS handshake proof runner and report formatter for the 3DS console (#341, #623).
//!
//! Proves on real 3DS hardware (and in host tests against local TLS servers) that
//! [`crate::http::CurlTransport`]:
//! 1. Completes a verified TLS 1.2+ handshake to each cloud host the console talks to
//!    ([`DROPBOX_PROBE_URL`], [`DROPBOX_CONTENT_PROBE_URL`], [`GOOGLE_OAUTH_PROBE_URL`],
//!    [`GOOGLE_DRIVE_PROBE_URL`]) and reports the negotiated TLS version, leaf certificate subject,
//!    and HTTP status code;
//! 2. Refuses a certificate issued for a different host name ([`WRONG_HOST_URL`]);
//! 3. Refuses an expired certificate ([`EXPIRED_CERT_URL`]).
//!
//! All checks run with `CURLOPT_SSL_VERIFYPEER = 1`, `CURLOPT_SSL_VERIFYHOST = 2`, and a TLS 1.2
//! floor, sending zero credentials and sanitizing every formatted report line so no token or secret
//! marker can ever appear on screen or in `sdmc:/save-relay-tls-proof.txt`.

use crate::http::{is_tls_refusal, CurlTransport, TlsProbe};
use save_relay::http::Request;
use save_relay::{Error, Result};
use std::fs::{self, File};
use std::io::Write;
use std::path::Path;

/// SD-card destination written by `save-relay-tls-proof.3dsx` on the console.
pub const PROOF_OUTPUT_PATH: &str = "sdmc:/save-relay-tls-proof.txt";

/// Unauthenticated Dropbox API endpoint probed to prove a verified TLS handshake.
pub const DROPBOX_PROBE_URL: &str = "https://api.dropboxapi.com/2/check/user";

/// Dropbox content host (file upload and download), probed with no credential.
pub const DROPBOX_CONTENT_PROBE_URL: &str = "https://content.dropboxapi.com/2/files/download";

/// Google sign-in token host, probed with an empty form body.
pub const GOOGLE_OAUTH_PROBE_URL: &str = "https://oauth2.googleapis.com/token";

/// Google Drive API host, probed with no credential.
pub const GOOGLE_DRIVE_PROBE_URL: &str = "https://www.googleapis.com/drive/v3/about?fields=user";

/// Negative-check endpoint serving a certificate for the wrong host name.
pub const WRONG_HOST_URL: &str = "https://wrong.host.badssl.com/";

/// Negative-check endpoint serving an expired certificate.
pub const EXPIRED_CERT_URL: &str = "https://expired.badssl.com/";

/// `User-Agent` header sent by the TLS proof binary.
pub const PROOF_USER_AGENT: &str = concat!("save-relay-tls-proof/", env!("CARGO_PKG_VERSION"));

/// Secret and credential markers forbidden from ever appearing in a TLS proof report.
const FORBIDDEN_MARKERS: &[&str] = &[
    "bearer",
    "refresh_token",
    "access_token",
    "id_token",
    "client_secret",
    "code_verifier",
    "device_code",
    "authorization:",
];

/// Target URLs for the six TLS proof checks (live endpoints on the console, local TLS servers in
/// host tests).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TlsProofTargets {
    /// Positive endpoint whose TLS certificate and host name must validate.
    pub dropbox_api_url: String,
    /// Positive Dropbox content endpoint.
    pub dropbox_content_url: String,
    /// Positive Google sign-in token endpoint.
    pub google_oauth_url: String,
    /// Positive Google Drive endpoint.
    pub google_drive_url: String,
    /// Negative endpoint serving a certificate for a different host name.
    pub wrong_host_url: String,
    /// Negative endpoint serving an expired certificate.
    pub expired_cert_url: String,
}

impl TlsProofTargets {
    /// Production endpoints probed on the Nintendo 3DS console (the Dropbox and Google hosts, and
    /// `badssl.com`).
    pub fn live() -> Self {
        Self {
            dropbox_api_url: DROPBOX_PROBE_URL.to_string(),
            dropbox_content_url: DROPBOX_CONTENT_PROBE_URL.to_string(),
            google_oauth_url: GOOGLE_OAUTH_PROBE_URL.to_string(),
            google_drive_url: GOOGLE_DRIVE_PROBE_URL.to_string(),
            wrong_host_url: WRONG_HOST_URL.to_string(),
            expired_cert_url: EXPIRED_CERT_URL.to_string(),
        }
    }
}

/// Outcome of probing a single HTTPS endpoint during the TLS proof.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckOutcome {
    /// Verified TLS handshake succeeded and received an HTTP status response.
    Connected(TlsProbe),
    /// Peer TLS certificate, host name, or TLS handshake was rejected by libcurl.
    TlsRefused(String),
    /// Pre-TLS or local transport error (such as Wi-Fi down, DNS failure, closed TCP port, or
    /// missing CA bundle) that does not prove TLS certificate rejection.
    TransportError(String),
}

/// Outcomes of all six 3DS TLS proof checks (#623).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TlsProofReport {
    /// Positive check against the Dropbox API (must connect over TLS 1.2+ with a certificate subject).
    pub dropbox_api: CheckOutcome,
    /// Positive check against the Dropbox content host, under the same rule.
    pub dropbox_content: CheckOutcome,
    /// Positive check against the Google sign-in token host, under the same rule.
    pub google_oauth: CheckOutcome,
    /// Positive check against the Google Drive host, under the same rule.
    pub google_drive: CheckOutcome,
    /// Negative check against a wrong-host certificate (must be refused by TLS verification).
    pub wrong_host: CheckOutcome,
    /// Negative check against an expired certificate (must be refused by TLS verification).
    pub expired_cert: CheckOutcome,
}

impl TlsProofReport {
    /// Construct a failing report when Wi-Fi or `CurlTransport` could not start on the console.
    pub fn transport_unavailable(reason: &str) -> Self {
        let clean = sanitize_field(reason);
        Self {
            dropbox_api: CheckOutcome::TransportError(clean.clone()),
            dropbox_content: CheckOutcome::TransportError(clean.clone()),
            google_oauth: CheckOutcome::TransportError(clean.clone()),
            google_drive: CheckOutcome::TransportError(clean.clone()),
            wrong_host: CheckOutcome::TransportError(clean.clone()),
            expired_cert: CheckOutcome::TransportError(clean),
        }
    }

    /// True when `dropbox_api` completed a verified TLS 1.2+ handshake with a non-empty subject and
    /// valid HTTP status code.
    pub fn dropbox_api_passed(&self) -> bool {
        positive_passed(&self.dropbox_api)
    }

    /// The four positive checks with their report labels, in report order.
    fn positives(&self) -> [(&'static str, &CheckOutcome); 4] {
        [
            ("dropbox-api", &self.dropbox_api),
            ("dropbox-content", &self.dropbox_content),
            ("google-oauth", &self.google_oauth),
            ("google-drive", &self.google_drive),
        ]
    }

    /// True when `wrong_host` was rejected by TLS verification (not accepted and not a non-TLS
    /// network failure).
    pub fn wrong_host_passed(&self) -> bool {
        matches!(self.wrong_host, CheckOutcome::TlsRefused(_))
    }

    /// True when `expired_cert` was rejected by TLS verification (not accepted and not a non-TLS
    /// network failure).
    pub fn expired_cert_passed(&self) -> bool {
        matches!(self.expired_cert, CheckOutcome::TlsRefused(_))
    }

    /// True only when all four positive handshakes passed AND both bad certificates were refused by
    /// TLS verification.
    pub fn passed(&self) -> bool {
        self.positives()
            .iter()
            .all(|(_, outcome)| positive_passed(outcome))
            && self.wrong_host_passed()
            && self.expired_cert_passed()
    }

    /// Format deterministic plain-text report lines for both the 3DS screen and
    /// `sdmc:/save-relay-tls-proof.txt`, guaranteeing zero token or secret strings.
    pub fn format_lines(&self) -> Vec<String> {
        let mut lines = Vec::with_capacity(8);
        lines.push("save-relay 3DS TLS proof (#623)".to_string());
        for (label, outcome) in self.positives() {
            lines.push(format_positive_line(label, outcome));
        }
        lines.push(self.format_negative_line("wrong-host", "wrong host", &self.wrong_host));
        lines.push(self.format_negative_line(
            "expired-cert",
            "expired certificate",
            &self.expired_cert,
        ));
        lines.push(if self.passed() {
            "RESULT: PASS".to_string()
        } else {
            "RESULT: FAIL".to_string()
        });
        debug_assert!(
            lines.iter().all(|line| !contains_secret_marker(line)),
            "formatted TLS proof report contained a secret marker: {lines:?}"
        );
        lines
    }

    /// Format the full newline-terminated report text written to `sdmc:/save-relay-tls-proof.txt`.
    pub fn to_text(&self) -> String {
        let mut text = self.format_lines().join("\n");
        text.push('\n');
        text
    }

    /// Format a negative-check (`wrong-host:` or `expired-cert:`) report line.
    fn format_negative_line(
        &self,
        label: &str,
        accepted_what: &str,
        outcome: &CheckOutcome,
    ) -> String {
        match outcome {
            CheckOutcome::TlsRefused(reason) => {
                format!("{label}: PASS (refused: {})", sanitize_field(reason))
            }
            CheckOutcome::Connected(probe) => {
                let ver = sanitize_field(&probe.tls_version);
                format!(
                    "{label}: FAIL (accepted {accepted_what}! {ver}, HTTP {})",
                    probe.status
                )
            }
            CheckOutcome::TransportError(reason) => {
                format!(
                    "{label}: FAIL (not a TLS refusal: {})",
                    sanitize_field(reason)
                )
            }
        }
    }
}

/// True when a positive check completed a verified TLS 1.2+ handshake with a non-empty subject and
/// any valid HTTP status code (a 4xx is expected: no credential is sent).
fn positive_passed(outcome: &CheckOutcome) -> bool {
    match outcome {
        CheckOutcome::Connected(probe) => {
            is_acceptable_tls_version(&probe.tls_version)
                && !sanitize_field(&probe.cert_subject).is_empty()
                && (100..600).contains(&probe.status)
        }
        CheckOutcome::TlsRefused(_) | CheckOutcome::TransportError(_) => false,
    }
}

/// Format one positive check's report line; `label` names the service that was probed.
fn format_positive_line(label: &str, outcome: &CheckOutcome) -> String {
    match outcome {
        CheckOutcome::Connected(probe) => {
            let ver = sanitize_field(&probe.tls_version);
            let subject = sanitize_field(&probe.cert_subject);
            let status = probe.status;
            if positive_passed(outcome) {
                format!("{label}: PASS ({ver}, subject: {subject}, HTTP {status})")
            } else {
                format!(
                    "{label}: FAIL (unacceptable handshake: {ver}, subject: {subject}, HTTP {status})"
                )
            }
        }
        CheckOutcome::TlsRefused(reason) => {
            format!(
                "{label}: FAIL (TLS verification failed: {})",
                sanitize_field(reason)
            )
        }
        CheckOutcome::TransportError(reason) => {
            format!("{label}: FAIL (unreachable: {})", sanitize_field(reason))
        }
    }
}

/// Run the four positive and two negative TLS proof checks over `transport` against `targets`,
/// sending no client id, token or secret.
pub fn run_proof(transport: &CurlTransport, targets: &TlsProofTargets) -> TlsProofReport {
    let probe =
        |request: Request| classify_probe(transport.probe_tls(&request.max_response_bytes(4096)));

    TlsProofReport {
        dropbox_api: probe(
            Request::new("POST", &targets.dropbox_api_url)
                .header("Content-Type", "application/json")
                .body(b"{\"query\":\"tls-proof\"}".to_vec()),
        ),
        dropbox_content: probe(Request::new("POST", &targets.dropbox_content_url)),
        google_oauth: probe(
            Request::new("POST", &targets.google_oauth_url)
                .header("Content-Type", "application/x-www-form-urlencoded"),
        ),
        google_drive: probe(Request::new("GET", &targets.google_drive_url)),
        wrong_host: probe(Request::new("GET", &targets.wrong_host_url)),
        expired_cert: probe(Request::new("GET", &targets.expired_cert_url)),
    }
}

/// Write the formatted TLS proof report to `path`, flushing bytes to storage.
pub fn write_report_file(path: &Path, report: &TlsProofReport) -> Result<()> {
    let text = report.to_text();
    if contains_secret_marker(&text) {
        return Err(Error::StateInvalid(
            "refusing to write a TLS proof report containing a secret marker".to_string(),
        ));
    }
    if let Some(parent) = path.parent() {
        let raw = parent.as_os_str().to_string_lossy();
        if !raw.is_empty() && raw != "sdmc:" && raw != "sdmc:/" && !parent.exists() {
            fs::create_dir_all(parent)
                .map_err(|e| Error::Io(format!("create {}: {e}", parent.display())))?;
        }
    }
    let mut file =
        File::create(path).map_err(|e| Error::Io(format!("open {}: {e}", path.display())))?;
    file.write_all(text.as_bytes())
        .map_err(|e| Error::Io(format!("write {}: {e}", path.display())))?;
    let _ = file.sync_all();
    Ok(())
}

/// True if `text` contains any case-insensitive token or credential marker (`Bearer`,
/// `refresh_token`, `access_token`, `client_secret`, `code_verifier`, `device_code`, etc.).
pub fn contains_secret_marker(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    FORBIDDEN_MARKERS.iter().any(|m| lower.contains(m))
}

/// Classify a [`CurlTransport::probe_tls`] result into [`CheckOutcome`].
fn classify_probe(res: Result<TlsProbe>) -> CheckOutcome {
    match res {
        Ok(probe) => CheckOutcome::Connected(probe),
        Err(err) if is_tls_refusal(&err) => CheckOutcome::TlsRefused(err.to_string()),
        Err(err) => CheckOutcome::TransportError(err.to_string()),
    }
}

/// True when `version` is TLS 1.2 or newer (for example `"TLSv1.2"` or `"TLSv1.3"`).
fn is_acceptable_tls_version(version: &str) -> bool {
    let trimmed = version.trim();
    let Some(ver) = trimmed.strip_prefix("TLSv") else {
        return false;
    };
    let Some((major_s, minor_s)) = ver.split_once('.') else {
        return false;
    };
    let (Ok(major), Ok(minor)) = (major_s.parse::<u32>(), minor_s.parse::<u32>()) else {
        return false;
    };
    (major, minor) >= (1, 2)
}

/// Strip control characters and redact any whitespace-delimited token carrying a secret marker.
fn sanitize_field(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let mut out = String::new();
    let mut skip_next = false;
    for word in cleaned.split_whitespace() {
        if skip_next {
            if !word.eq_ignore_ascii_case("bearer") {
                skip_next = false;
            }
            continue;
        }
        let lower = word.to_ascii_lowercase();
        if lower == "bearer" || lower.trim_end_matches(':') == "authorization" {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str("[redacted]");
            skip_next = true;
            continue;
        }
        if FORBIDDEN_MARKERS.iter().any(|m| lower.contains(m)) {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str("[redacted]");
            continue;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Verify the TLS version floor accepts TLS 1.2+ and rejects pre-1.2 versions.
    #[test]
    fn tls_proof_version_floor_accepts_1_2_and_1_3_and_rejects_older() {
        assert!(is_acceptable_tls_version("TLSv1.2"));
        assert!(is_acceptable_tls_version("TLSv1.3"));
        assert!(!is_acceptable_tls_version("TLSv1.1"));
        assert!(!is_acceptable_tls_version("TLSv1.0"));
        assert!(!is_acceptable_tls_version("SSLv3"));
        assert!(!is_acceptable_tls_version(""));
    }

    /// Verify `TlsProofReport` passes only when all four positive probes connect and both negative
    /// certs are refused.
    #[test]
    fn tls_proof_report_passes_only_when_dropbox_connects_and_both_bad_certs_are_tls_refused() {
        let good = TlsProofReport {
            dropbox_api: CheckOutcome::Connected(TlsProbe {
                status: 400,
                tls_version: "TLSv1.2".into(),
                cert_subject: "CN=api.dropboxapi.com".into(),
            }),
            dropbox_content: CheckOutcome::Connected(TlsProbe {
                status: 400,
                tls_version: "TLSv1.3".into(),
                cert_subject: "CN=content.dropboxapi.com".into(),
            }),
            google_oauth: CheckOutcome::Connected(TlsProbe {
                status: 400,
                tls_version: "TLSv1.3".into(),
                cert_subject: "CN=upload.video.google.com".into(),
            }),
            google_drive: CheckOutcome::Connected(TlsProbe {
                status: 403,
                tls_version: "TLSv1.3".into(),
                cert_subject: "CN=*.googleapis.com".into(),
            }),
            wrong_host: CheckOutcome::TlsRefused(
                "wrong.host.badssl.com: libcurl error 60: peer certificate could not be verified"
                    .into(),
            ),
            expired_cert: CheckOutcome::TlsRefused(
                "expired.badssl.com: libcurl error 60: peer certificate could not be verified"
                    .into(),
            ),
        };
        assert!(good.passed());
        let lines = good.format_lines();
        assert_eq!(lines[0], "save-relay 3DS TLS proof (#623)");
        assert_eq!(
            lines[1],
            "dropbox-api: PASS (TLSv1.2, subject: CN=api.dropboxapi.com, HTTP 400)"
        );
        assert_eq!(
            lines[2],
            "dropbox-content: PASS (TLSv1.3, subject: CN=content.dropboxapi.com, HTTP 400)"
        );
        assert_eq!(
            lines[3],
            "google-oauth: PASS (TLSv1.3, subject: CN=upload.video.google.com, HTTP 400)"
        );
        assert_eq!(
            lines[4],
            "google-drive: PASS (TLSv1.3, subject: CN=*.googleapis.com, HTTP 403)"
        );
        assert!(lines[5].starts_with("wrong-host: PASS (refused: "));
        assert!(lines[6].starts_with("expired-cert: PASS (refused: "));
        assert_eq!(lines[7], "RESULT: PASS");
        assert!(!contains_secret_marker(&good.to_text()));

        // Each positive probe is needed on its own, under the same pass rule.
        for slot in 0..4 {
            let mut report = good.clone();
            let outcome = [
                &mut report.dropbox_api,
                &mut report.dropbox_content,
                &mut report.google_oauth,
                &mut report.google_drive,
            ]
            .into_iter()
            .nth(slot)
            .unwrap();
            *outcome = CheckOutcome::Connected(TlsProbe {
                status: 200,
                tls_version: "TLSv1.1".into(),
                cert_subject: "CN=old.example.test".into(),
            });
            assert!(!report.passed(), "{report:?}");
            assert!(report.format_lines()[slot + 1].contains(": FAIL (unacceptable handshake: "));
        }

        let down = TlsProofReport::transport_unavailable("no Wi-Fi").format_lines();
        for label in ["dropbox-content", "google-oauth", "google-drive"] {
            assert!(down.contains(&format!("{label}: FAIL (unreachable: no Wi-Fi)")));
        }
    }
}
