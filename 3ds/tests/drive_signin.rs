//! The console's Google Drive sign-in with no browser (X19): the device-code flow, `drive.file`
//! only, the refresh token alone in its own file on the SD card. Host-run against `FakeDrive`;
//! invented tokens only.
use save_relay::fake::{FakeDrive, REFRESH_TOKEN};
use save_relay::Error;
use save_relay_3ds::drive_signin::{finish, start, DRIVE_TOKEN_PATH};
use save_relay_3ds::signin::{TokenStore, DEFAULT_TOKEN_PATH};
use std::fs;
use std::path::PathBuf;

const T0: u64 = 1_793_476_260;
const DRIVE_SCOPE: &str = "https://www.googleapis.com/auth/drive.file";

fn clock() -> u64 {
    T0
}
fn late() -> u64 {
    T0 + 100_000
}

struct TempDir(PathBuf);

impl std::ops::Deref for TempDir {
    type Target = std::path::Path;

    fn deref(&self) -> &std::path::Path {
        &self.0
    }
}

impl AsRef<std::path::Path> for TempDir {
    fn as_ref(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn dir(name: &str) -> TempDir {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let d = std::env::temp_dir().join(format!(
        "save-relay-3ds-drive-{}-{}-{name}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    TempDir(d)
}

#[test]
fn start_shows_the_code_and_page_and_asks_for_drive_file_only() {
    let fake = FakeDrive::new();
    let session = start(&fake, T0).unwrap();
    assert_eq!(session.user_code(), "ABCD-EFGH");
    assert_eq!(session.url(), "https://www.google.com/device");
    assert_eq!(session.qr_payload(), session.url().as_bytes());
    assert!(session.expires_at() > T0);
    assert_eq!(fake.device_scope().as_deref(), Some(DRIVE_SCOPE));
}

#[test]
fn finish_stores_only_the_refresh_token_in_its_own_file() {
    let fake = FakeDrive::new();
    let d = dir("finish");
    let store = TokenStore::new(d.join("gdrive.token"));
    let session = start(&fake, T0).unwrap();
    finish(&session, &fake, clock, &|_| {}, &store).unwrap();
    assert_eq!(store.load().unwrap().unwrap().expose(), REFRESH_TOKEN);
    let text = fs::read_to_string(store.path()).unwrap();
    assert!(
        !text.contains("fake-access-") && !text.contains("device-code"),
        "{text}"
    );
    assert!(!d.join("dropbox.token").exists());
}

#[test]
fn an_expired_code_is_a_sign_in_failure_and_writes_no_token_file() {
    let fake = FakeDrive::new();
    let d = dir("expired");
    let store = TokenStore::new(d.join("gdrive.token"));
    let session = start(&fake, T0).unwrap();
    assert!(session.expires_at() < late());
    let error = finish(&session, &fake, late, &|_| {}, &store).unwrap_err();
    assert!(matches!(error, Error::SignInFailed(_)), "{error:?}");
    assert!(!store.path().exists());
}

#[test]
fn the_two_services_keep_their_tokens_in_different_files() {
    assert_ne!(DRIVE_TOKEN_PATH, DEFAULT_TOKEN_PATH);
    assert!(
        DRIVE_TOKEN_PATH.starts_with("sdmc:/3ds/save-relay/")
            && DRIVE_TOKEN_PATH.ends_with("gdrive.token")
    );
}
