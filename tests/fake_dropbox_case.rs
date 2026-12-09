//! Dropbox treats paths as case-insensitive (SR-DBX-CASE-1): `/Saves/Game/Save.sav` and
//! `/saves/game/save.sav` are one file. `FakeDropbox` must answer the same way, or no test over it
//! can show a push colliding two save files whose names differ only in case.

use save_relay::dropbox::header_json;
use save_relay::fake::{FakeDropbox, REFRESH_TOKEN};
use save_relay::http::{Request, Response, Transport};
use serde_json::{json, Value};

const TOKEN: &str = "https://api.dropboxapi.com/oauth2/token";
const UPLOAD: &str = "https://content.dropboxapi.com/2/files/upload";
const DOWNLOAD: &str = "https://content.dropboxapi.com/2/files/download";

fn send(fake: &FakeDropbox, request: Request) -> Response {
    fake.send(&request).expect("the request reaches the fake")
}

fn access(fake: &FakeDropbox) -> String {
    let response = send(
        fake,
        Request::new("POST", TOKEN)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body(format!("grant_type=refresh_token&refresh_token={REFRESH_TOKEN}").into_bytes()),
    );
    let body: Value = serde_json::from_slice(&response.body).expect("a JSON answer");
    body["access_token"]
        .as_str()
        .expect("an access token")
        .to_string()
}

fn upload_add(fake: &FakeDropbox, token: &str, path: &str, bytes: &[u8]) -> Response {
    let arg = json!({
        "path": path,
        "mode": "add",
        "autorename": false,
        "mute": true,
        "strict_conflict": true,
    });
    send(
        fake,
        Request::new("POST", UPLOAD)
            .header("Authorization", &format!("Bearer {token}"))
            .header("Dropbox-API-Arg", &header_json(&arg))
            .body(bytes.to_vec()),
    )
}

fn download(fake: &FakeDropbox, token: &str, path: &str) -> Response {
    send(
        fake,
        Request::new("POST", DOWNLOAD)
            .header("Authorization", &format!("Bearer {token}"))
            .header("Dropbox-API-Arg", &header_json(&json!({ "path": path }))),
    )
}

#[test]
fn a_path_is_found_whatever_its_case() {
    let fake = FakeDropbox::new();
    let token = access(&fake);
    let first = upload_add(&fake, &token, "/Saves/Game/Save.sav", b"one");
    assert_eq!(first.status, 200, "{}", first.text());
    let read = download(&fake, &token, "/saves/game/SAVE.SAV");
    assert_eq!(
        read.status,
        200,
        "Dropbox finds a file by its path in any case; the fake answered {}",
        read.text()
    );
    assert_eq!(read.body, b"one".to_vec());
}

#[test]
fn a_second_file_whose_name_differs_only_in_case_is_a_path_conflict() {
    let fake = FakeDropbox::new();
    let token = access(&fake);
    assert_eq!(
        upload_add(&fake, &token, "/Saves/Game/Save.sav", b"one").status,
        200
    );
    let second = upload_add(&fake, &token, "/Saves/Game/save.sav", b"two");
    assert_eq!(
        second.status, 409,
        "adding `save.sav` beside `Save.sav` is a path/conflict on Dropbox; the fake answered {}",
        second.status
    );
    // The first file is untouched.
    assert_eq!(
        download(&fake, &token, "/Saves/Game/Save.sav").body,
        b"one".to_vec()
    );
}
