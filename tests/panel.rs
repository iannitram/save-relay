//! `save-relay panel` (F63, `src/panel.rs`, `cli::panel_command`): the token, the request
//! parser, the routes, the API arguments, the responses, the `panel` arm of the command line,
//! and a real loopback socket served with a fake command runner (no Steam, no server, no
//! keyring). The socket tests bind port 0 and read the port from the announcement.

use save_relay::api::PanelData;
use save_relay::cli::{self, Command};
use save_relay::panel::{
    self, api_args, api_call, parse_request, response, route, token_from_bytes, Request, Route,
    API_COMMANDS, TOKEN_HEADER,
};
use serde_json::Value;
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

const TOKEN: &str = "T0ken-for_the-tests-0123456789abcdefghiJ";
const PNG: &[u8] = &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 0];
const JPEG: &[u8] = &[0xFF, 0xD8, 0xFF, 0xE0, 0, 16];

/// The header line that carries the test token.
fn token_line() -> String {
    format!("{TOKEN_HEADER}: {TOKEN}")
}

/// Raw request bytes with a `Content-Length` that matches `body`.
fn raw(method: &str, target: &str, headers: &[String], body: &str) -> Vec<u8> {
    let mut text = format!("{method} {target} HTTP/1.1\r\nHost: 127.0.0.1\r\n");
    for header in headers {
        text.push_str(header);
        text.push_str("\r\n");
    }
    text.push_str(&format!("Content-Length: {}\r\n\r\n{body}", body.len()));
    text.into_bytes()
}

fn parsed(method: &str, target: &str, headers: &[String], body: &str) -> Request {
    parse_request(&raw(method, target, headers, body))
        .expect("a well-formed request")
        .expect("a complete request")
}

// ---- the token ------------------------------------------------------------------------------

#[test]
fn token_is_43_base64url_characters_from_32_bytes() {
    assert_eq!(token_from_bytes(&[0; 32]), "A".repeat(43));
    let token = token_from_bytes(&[0xFF; 32]);
    assert_eq!(token.len(), 43);
    assert!(token
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_'));
    let mut other = [0u8; 32];
    other[31] = 1;
    assert_ne!(token_from_bytes(&other), token_from_bytes(&[0; 32]));
}

// ---- the request parser ---------------------------------------------------------------------

#[test]
fn a_complete_request_is_parsed_with_its_path_query_headers_and_body() {
    let request = parsed(
        "POST",
        "/api/status?token=a%2Bb&space=x+y&bare",
        &["X-Note: hello  ".to_string()],
        "{}",
    );
    assert_eq!(request.method, "POST");
    assert_eq!(request.path, "/api/status");
    assert_eq!(
        request.query,
        vec![
            ("token".to_string(), "a+b".to_string()),
            ("space".to_string(), "x y".to_string()),
            ("bare".to_string(), String::new()),
        ]
    );
    assert!(request
        .headers
        .contains(&("X-Note".to_string(), "hello".to_string())));
    assert_eq!(request.body, b"{}".to_vec());
}

#[test]
fn the_path_is_percent_decoded() {
    let request = parsed("GET", "/picture/my%20game/entry%C3%A9", &[], "");
    assert_eq!(request.path, "/picture/my game/entry\u{e9}");
}

#[test]
fn an_incomplete_request_is_none_until_the_body_has_arrived() {
    assert_eq!(
        parse_request(b"GET / HTTP/1.1\r\nHost: x\r\n").unwrap(),
        None
    );
    let partial = b"POST /api/status HTTP/1.1\r\nContent-Length: 10\r\n\r\n{}";
    assert_eq!(parse_request(partial).unwrap(), None);
}

#[test]
fn bytes_after_the_body_are_not_part_of_the_request() {
    let bytes = b"POST /api/status HTTP/1.1\r\nContent-Length: 2\r\n\r\n{}GET / HTTP/1.1\r\n\r\n";
    let request = parse_request(bytes).unwrap().unwrap();
    assert_eq!(request.body, b"{}".to_vec());
}

#[test]
fn a_malformed_request_is_a_usage_error() {
    let bad: [&[u8]; 14] = [
        b"GET / HTTP/1.0\r\n\r\n",
        b"get / HTTP/1.1\r\n\r\n",
        b"GET http://example.test/ HTTP/1.1\r\n\r\n",
        b"GET /a%2Fb HTTP/1.1\r\n\r\n",
        b"GET /a%2fb HTTP/1.1\r\n\r\n",
        b"GET /a%zz HTTP/1.1\r\n\r\n",
        b"GET /a%FF HTTP/1.1\r\n\r\n",
        b"GET / HTTP/1.1\r\nBadHeader\r\n\r\n",
        b"GET / HTTP/1.1\r\nBad Name: x\r\n\r\n",
        b"POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n",
        b"POST / HTTP/1.1\r\nContent-Length: abc\r\n\r\n",
        b"POST / HTTP/1.1\r\nContent-Length: 1\r\nContent-Length: 1\r\n\r\nx",
        b"POST / HTTP/1.1\r\nContent-Length: 2000000\r\n\r\n",
        b"GET  / HTTP/1.1\r\n\r\n",
    ];
    for bytes in bad {
        let text = String::from_utf8_lossy(bytes).into_owned();
        let error = parse_request(bytes).expect_err(&text);
        assert_eq!(error.code(), "usage", "{text}");
    }
}

#[test]
fn headers_that_never_end_are_refused_past_16_kib() {
    let mut bytes = b"GET / HTTP/1.1\r\nX-Pad: ".to_vec();
    bytes.extend(vec![b'a'; 17 * 1024]);
    assert_eq!(parse_request(&bytes).unwrap_err().code(), "usage");
}

// ---- routes ---------------------------------------------------------------------------------

#[test]
fn the_token_line_carries_the_test_token() {
    assert!(token_line().ends_with(TOKEN));
}

#[test]
fn the_initial_page_supplies_the_token_but_wrong_tokens_are_refused() {
    let page = |headers: &[String]| parsed("GET", "/", headers, "");
    assert_eq!(route(&page(&[]), TOKEN), Route::Asset("index.html"));
    let mut rebound = page(&[]);
    rebound.headers = vec![("Host".into(), "hostile.example:8080".into())];
    assert_eq!(route(&rebound, TOKEN), Route::Forbidden);
    rebound.headers.clear();
    assert_eq!(route(&rebound, TOKEN), Route::Forbidden);
    assert_eq!(
        route(&page(&["X-Save-Relay-Token: wrong".to_string()]), TOKEN),
        Route::Forbidden
    );
    let almost = format!("{TOKEN_HEADER}: {TOKEN}x");
    assert_eq!(route(&page(&[almost]), TOKEN), Route::Forbidden);
    // A wrong token of the right length, in the header and in the query: one byte off at the end,
    // then one off at the start. A comparator that checks only the length, or only the first
    // byte, passes the first of these.
    let last_byte_off = format!("{}x", &TOKEN[..TOKEN.len() - 1]);
    let first_byte_off = format!("U{}", &TOKEN[1..]);
    for wrong in [last_byte_off, first_byte_off] {
        assert_eq!(wrong.len(), TOKEN.len());
        let header = format!("{TOKEN_HEADER}: {wrong}");
        assert_eq!(route(&page(&[header]), TOKEN), Route::Forbidden, "{wrong}");
        let by_query = parsed("GET", &format!("/?token={wrong}"), &[], "");
        assert_eq!(route(&by_query, TOKEN), Route::Forbidden, "{wrong}");
    }
    assert_eq!(
        route(&page(&[token_line()]), TOKEN),
        Route::Asset("index.html")
    );
    assert_eq!(
        route(&parsed("GET", &format!("/?token={TOKEN}"), &[], ""), TOKEN),
        Route::Asset("index.html")
    );
    assert_eq!(
        route(&parsed("GET", "/index.html", &[token_line()], ""), TOKEN),
        Route::Asset("index.html")
    );
}

#[test]
fn the_header_name_is_case_insensitive_and_the_header_wins_over_the_query() {
    let lower = format!("x-save-relay-token: {TOKEN}");
    assert_eq!(
        route(&parsed("GET", "/", &[lower], ""), TOKEN),
        Route::Asset("index.html")
    );
    let wrong_header = format!("{TOKEN_HEADER}: nope");
    assert_eq!(
        route(
            &parsed("GET", &format!("/?token={TOKEN}"), &[wrong_header], ""),
            TOKEN
        ),
        Route::Forbidden
    );
}

#[test]
fn the_token_is_checked_before_the_path() {
    assert_eq!(
        route(&parsed("GET", "/nope", &[], ""), TOKEN),
        Route::Forbidden
    );
    assert_eq!(
        route(&parsed("GET", "/nope", &[token_line()], ""), TOKEN),
        Route::NotFound
    );
    assert_eq!(
        route(&parsed("PUT", "/", &[token_line()], ""), TOKEN),
        Route::NotFound
    );
}

#[test]
fn the_front_end_files_need_the_token_like_every_other_request() {
    let by_header = parsed("GET", "/app.js", &[token_line()], "");
    let by_query = parsed("GET", &format!("/app.css?token={TOKEN}"), &[], "");
    #[cfg(feature = "panel-dist")]
    {
        assert_eq!(route(&by_header, TOKEN), Route::Asset("app.js"));
        assert_eq!(route(&by_query, TOKEN), Route::Asset("app.css"));
    }
    #[cfg(not(feature = "panel-dist"))]
    {
        // The placeholder build has no other files.
        assert_eq!(route(&by_header, TOKEN), Route::NotFound);
        assert_eq!(route(&by_query, TOKEN), Route::NotFound);
    }
    assert_eq!(
        route(&parsed("GET", "/app.js", &[], ""), TOKEN),
        Route::Forbidden
    );
    let wrong = parsed("GET", "/app.css?token=nope", &[], "");
    assert_eq!(route(&wrong, TOKEN), Route::Forbidden);
    // A POST to a file name is not an API call, with or without the token.
    assert_eq!(
        route(&parsed("POST", "/app.js", &[token_line()], ""), TOKEN),
        Route::NotFound
    );
    assert_eq!(
        route(&parsed("POST", "/app.js", &[], ""), TOKEN),
        Route::Forbidden
    );
}

#[test]
fn the_served_page_carries_the_token_on_its_front_end_files() {
    let html = br#"<head><script src="./app.js"></script><link href="./app.css"></head>"#;
    let served = String::from_utf8(panel::served_page(TOKEN, html)).expect("text");
    assert!(served.contains(&format!(
        r#"<meta name="save-relay-token" content="{TOKEN}">"#
    )));
    for file in ["app.js", "app.css"] {
        assert!(served.contains(&format!("./{file}?token={TOKEN}")));
    }
    let placeholder = b"<p>this build has no panel</p>";
    assert_eq!(panel::served_page(TOKEN, placeholder), placeholder.to_vec());
}

#[test]
fn api_posts_run_the_known_commands_with_the_token() {
    for command in API_COMMANDS {
        let request = parsed("POST", &format!("/api/{command}"), &[token_line()], "{}");
        assert_eq!(
            route(&request, TOKEN),
            Route::Api(command.to_string()),
            "{command}"
        );
    }
    let by_query = parsed("POST", &format!("/api/status?token={TOKEN}"), &[], "{}");
    assert_eq!(route(&by_query, TOKEN), Route::Forbidden);
}

#[test]
fn commands_outside_the_panel_list_and_malformed_api_paths_are_not_found() {
    for path in [
        "/api/push",
        "/api/picture",
        "/api/which",
        "/api/wrap",
        "/api/panel",
        "/api/",
        "/api/status/extra",
        "/api/Status",
    ] {
        let request = parsed("POST", path, &[token_line()], "{}");
        assert_eq!(route(&request, TOKEN), Route::NotFound, "{path}");
    }
    assert_eq!(
        route(&parsed("GET", "/api/status", &[token_line()], ""), TOKEN),
        Route::NotFound
    );
    assert_eq!(
        route(&parsed("POST", "/picture/g/e", &[token_line()], ""), TOKEN),
        Route::NotFound
    );
}

#[test]
fn pictures_take_a_game_and_an_entry_with_an_optional_file_segment() {
    let picture = |path: &str| route(&parsed("GET", path, &[token_line()], ""), TOKEN);
    let expected = Route::Picture {
        game: "steam-1".to_string(),
        entry: "2026-11-01".to_string(),
    };
    assert_eq!(picture("/picture/steam-1/2026-11-01"), expected);
    assert_eq!(
        picture("/picture/steam-1/2026-11-01/.save-relay-picture.png"),
        expected
    );
    assert_eq!(picture("/picture/steam-1"), Route::NotFound);
    assert_eq!(picture("/picture/steam-1/a/b/c"), Route::NotFound);
    assert_eq!(picture("/picture//entry"), Route::NotFound);
    assert_eq!(picture("/picture/--json/entry"), Route::NotFound);
    assert_eq!(
        route(&parsed("GET", "/picture/steam-1/entry", &[], ""), TOKEN),
        Route::Forbidden
    );
}

// ---- API arguments --------------------------------------------------------------------------

fn args(command: &str, body: &str) -> Vec<String> {
    api_args(command, body.as_bytes()).expect("accepted")
}

fn refused(command: &str, body: &str) {
    let error = api_args(command, body.as_bytes()).expect_err(body);
    assert_eq!(error.code(), "usage", "{command} {body}");
}

#[test]
fn each_command_becomes_its_command_line_with_json_last() {
    assert_eq!(args("status", r#"{"game":"g"}"#), ["status", "g", "--json"]);
    assert_eq!(
        args("history", r#"{"game":"g"}"#),
        ["history", "g", "--json"]
    );
    assert_eq!(
        args("restore", r#"{"game":"g","entry":"e"}"#),
        ["restore", "g", "e", "--json"]
    );
    assert_eq!(
        args("pull", r#"{"game":"g","anyway":true}"#),
        ["pull", "g", "--anyway", "--json"]
    );
    assert_eq!(
        args("pull", r#"{"game":"g","anyway":false}"#),
        ["pull", "g", "--json"]
    );
    assert_eq!(
        args("answer", r#"{"game":"g","answer":"wait"}"#),
        ["answer", "g", "wait", "--json"]
    );
    assert_eq!(args("where", "{}"), ["where", "--json"]);
    assert_eq!(args("where", ""), ["where", "--json"]);
    assert_eq!(
        args("setup", r#"{"service":"gdrive","no-browser":true}"#),
        ["setup", "--service", "gdrive", "--no-browser", "--json"]
    );
    assert_eq!(
        args("setup", r#"{"service":"dropbox","no-browser":true}"#),
        ["setup", "--service", "dropbox", "--no-browser", "--json"]
    );
}

#[test]
fn slot_is_passed_to_the_commands_that_take_it() {
    assert_eq!(
        args("status", r#"{"game":"g","slot":3}"#),
        ["status", "g", "--slot", "3", "--json"]
    );
    assert_eq!(
        args("history", r#"{"game":"g","slot":10}"#),
        ["history", "g", "--slot", "10", "--json"]
    );
    assert_eq!(
        args("restore", r#"{"game":"g","entry":"e","slot":1}"#),
        ["restore", "g", "e", "--slot", "1", "--json"]
    );
    assert_eq!(
        args("pull", r#"{"game":"g","anyway":true,"slot":2}"#),
        ["pull", "g", "--anyway", "--slot", "2", "--json"]
    );
    assert_eq!(
        args("answer", r#"{"game":"g","answer":"wait","slot":4}"#),
        ["answer", "g", "wait", "--slot", "4", "--json"]
    );
}

#[test]
fn slot_is_refused_outside_one_to_ten_and_outside_the_commands_that_take_it() {
    refused("where", r#"{"slot":1}"#);
    refused("steam-games", r#"{"slot":1}"#);
    refused(
        "setup",
        r#"{"service":"gdrive","no-browser":true,"slot":1}"#,
    );
    refused("status", r#"{"game":"g","slot":"3"}"#);
    refused("history", r#"{"game":"g","slot":0}"#);
    refused("restore", r#"{"game":"g","entry":"e","slot":11}"#);
    refused("pull", r#"{"game":"g","slot":-1}"#);
    refused("answer", r#"{"game":"g","answer":"wait","slot":1.5}"#);
    refused("status", r#"{"game":"g","slot":true}"#);
    refused("history", r#"{"game":"g","slot":null}"#);
    refused("status", r#"{"game":"g","slot":[1]}"#);
    refused("pull", r#"{"game":"g","anyway":1}"#);
    refused("launch-option", r#"{"appid":42,"current":1}"#);
}

#[test]
fn every_panel_command_is_accepted_by_its_own_shape() {
    for command in API_COMMANDS {
        let line = match command {
            "where" => args(command, "{}"),
            "launch-option" => args(command, r#"{"appid":1}"#),
            "install-wrap" | "steam-games" => args(command, "{}"),
            "mirror-status" | "mirror-sync" => args(command, "{}"),
            "restore" => args(command, r#"{"game":"g","entry":"e"}"#),
            "answer" => args(command, r#"{"game":"g","answer":"wait"}"#),
            "setup" => args(command, r#"{"service":"gdrive","no-browser":true}"#),
            _ => args(command, r#"{"game":"g"}"#),
        };
        let words: Vec<&str> = match command {
            "mirror-status" => vec!["mirror", "status"],
            "mirror-sync" => vec!["mirror", "sync"],
            other => vec![other],
        };
        let got: Vec<&str> = line[..words.len()].iter().map(String::as_str).collect();
        assert_eq!(got, words);
        assert_eq!(line.last().map(String::as_str), Some("--json"));
    }
}

#[test]
fn appids_must_be_whole_numbers_in_range() {
    refused("launch-option", r#"{"appid":-1}"#);
    refused("launch-option", r#"{"appid":4294967296}"#);
    refused("launch-option", r#"{"appid":1.5}"#);
    refused("launch-option", r#"{"appid":true}"#);
    assert_eq!(
        args("launch-option", r#"{"appid":4294967295}"#),
        ["launch-option", "4294967295", "--json"]
    );
    assert_eq!(
        args("steam-games", r#"{"refresh":true}"#),
        ["steam-games", "--refresh", "--json"]
    );
    assert_eq!(
        args("install-wrap", r#"{"app-ids":[42,43],"remove":true}"#),
        ["install-wrap", "42", "43", "--remove", "--json"]
    );
    assert_eq!(
        args(
            "launch-option",
            r#"{"appid":42,"current":"-novid %command%"}"#
        ),
        [
            "launch-option",
            "42",
            "--current=-novid %command%",
            "--json"
        ]
    );
    assert_eq!(
        args("launch-option", r#"{"appid":42,"current":""}"#),
        ["launch-option", "42", "--current=", "--json"]
    );
}

#[test]
fn commands_outside_the_panel_are_refused() {
    for command in ["push", "picture", "which", "wrap", "panel", "nope", ""] {
        refused(command, "{}");
    }
}

#[test]
fn fields_the_command_does_not_take_or_a_missing_one_are_refused() {
    refused("status", "{}");
    refused("status", r#"{"game":"g","anyway":true}"#);
    refused("status", r#"{"game":"g","extra":"x"}"#);
    refused("history", r#"{"game":"g","resolve":"keep-local"}"#);
    refused("restore", r#"{"game":"g"}"#);
    refused("picture", r#"{"game":"g","entry":"e","out":"/tmp/x"}"#);
    refused("answer", r#"{"game":"g"}"#);
    refused("launch-option", r#"{"appid":42,"other":true}"#);
    refused("install-wrap", r#"{"app-ids":[42],"other":true}"#);
}

#[test]
fn values_must_be_strings_that_do_not_look_like_flags() {
    refused("status", r#"{"game":42}"#);
    refused("status", r#"{"game":""}"#);
    refused("status", r#"{"game":"-json"}"#);
    refused("status", "{\"game\":\"g\\u0000x\"}");
    refused("pull", r#"{"game":"g","anyway":"yes"}"#);
    refused("pull", r#"{"game":"g","resolve":true}"#);
    refused("launch-option", r#"{"appid":42,"current":"two\nlines"}"#);
    refused("launch-option", r#"{"appid":42,"current":"bad\u0000text"}"#);
    refused("install-wrap", r#"{"app-ids":["42"]}"#);
    refused("install-wrap", r#"{"app-ids":[0]}"#);
}

#[test]
fn setup_signs_in_to_drive_or_dropbox_without_a_browser_of_its_own() {
    refused(
        "setup",
        r#"{"service":"nextcloud","server":"https://x.test","user":"u"}"#,
    );
    refused("setup", r#"{"service":"nextcloud","no-browser":true}"#);
    refused("setup", r#"{"service":"gdrive"}"#);
    refused("setup", r#"{"service":"gdrive","no-browser":false}"#);
    refused("setup", r#"{"no-browser":true}"#);
    refused(
        "setup",
        r#"{"service":"gdrive","no-browser":true,"server":"https://x.test"}"#,
    );
    refused("setup", r#"{"service":"other","no-browser":true}"#);
    refused("setup", r#"{"service":"dropbox","finish":true}"#);
    refused(
        "setup",
        r#"{"service":"dropbox","no-browser":true,"finish":true}"#,
    );
}

#[test]
fn setup_finishes_a_sign_in_and_dropbox_code_goes_to_standard_input() {
    // #440: a controller can finish the sign-in the panel started.
    assert_eq!(
        args("setup", r#"{"service":"gdrive","finish":true}"#),
        ["setup", "--service", "gdrive", "--finish", "--json"]
    );
    let call = api_call("setup", br#"{"service":"gdrive","finish":true}"#).expect("gdrive");
    assert!(call.stdin.is_empty());
    let call = api_call(
        "setup",
        br#"{"service":"dropbox","finish":true,"code":"  aBc-123_x \t"}"#,
    )
    .expect("dropbox");
    assert_eq!(
        call.argv,
        ["setup", "--service", "dropbox", "--finish", "--json"]
    );
    assert_eq!(&call.stdin[..], b"aBc-123_x\n");
    assert!(
        !call.argv.iter().any(|word| word.contains("aBc")),
        "the code never goes into argv"
    );
    let call = api_call("setup", br#"{"service":"dropbox","no-browser":true}"#).expect("start");
    assert!(call.stdin.is_empty());

    // Match Decky's UTF-8 byte limit and Rust's Unicode White_Space trimming.
    for (code, expected) in [
        ("x".repeat(512), "x".repeat(512)),
        ("\u{e9}".repeat(256), "\u{e9}".repeat(256)),
        ("\u{2003}abc\u{3000}".into(), "abc".into()),
        ("\u{1c}abc\u{1f}".into(), "\u{1c}abc\u{1f}".into()),
    ] {
        let body = serde_json::json!({"service":"dropbox","finish":true,"code":code});
        let call = api_call("setup", body.to_string().as_bytes()).expect("valid code");
        assert_eq!(&call.stdin[..], format!("{expected}\n").as_bytes());
        assert_eq!(
            call.argv,
            ["setup", "--service", "dropbox", "--finish", "--json"]
        );
    }
    for code in ["\u{e9}".repeat(257), "\u{1f600}".repeat(129)] {
        refused(
            "setup",
            &serde_json::json!({"service":"dropbox","finish":true,"code":code}).to_string(),
        );
    }

    refused("setup", r#"{"service":"dropbox","finish":true,"code":""}"#);
    refused(
        "setup",
        r#"{"service":"dropbox","finish":true,"code":"   "}"#,
    );
    refused(
        "setup",
        r#"{"service":"dropbox","finish":true,"code":"a\nb"}"#,
    );
    refused(
        "setup",
        r#"{"service":"dropbox","finish":true,"code":"a\u0000b"}"#,
    );
    refused("setup", r#"{"service":"dropbox","finish":true,"code":7}"#);
    refused(
        "setup",
        &serde_json::json!({"service":"dropbox","finish":true,"code":"x".repeat(513)}).to_string(),
    );
    refused(
        "setup",
        r#"{"service":"dropbox","no-browser":true,"code":"abc"}"#,
    );
    refused(
        "setup",
        r#"{"service":"gdrive","finish":true,"code":"abc"}"#,
    );
    refused("setup", r#"{"service":"gdrive","finish":false}"#);
    refused("setup", r#"{"service":"nextcloud","finish":true}"#);
    refused("status", r#"{"game":"g","code":"abc"}"#);
}

#[test]
fn a_dropbox_finish_posted_to_the_server_runs_with_the_code_on_standard_input() {
    let data = start(fake_run(Vec::new()));
    let header = format!("{TOKEN_HEADER}: {}", token_in(&data.url));
    let (status, body) = post(
        data.port,
        "/api/setup",
        Some(header),
        r#"{"service":"dropbox","finish":true,"code":"abc123"}"#,
    );
    assert_eq!(status, "HTTP/1.1 200 OK");
    let envelope: Value = serde_json::from_slice(&body).expect("json");
    assert_eq!(
        envelope["data"]["argv"],
        serde_json::json!(["setup", "--service", "dropbox", "--finish", "--json"])
    );
    assert_eq!(envelope["data"]["stdin"], "abc123\n");
}

#[test]
fn a_body_that_is_not_a_json_object_is_refused() {
    refused("status", "[]");
    refused("status", "\"game\"");
    refused("status", "not json");
    refused("status", "{");
}

#[test]
fn unused_panel_parameters_are_refused() {
    for command in ["status", "pull", "restore"] {
        for field in ["manifest", "saves-dir", "resolve"] {
            let body = serde_json::json!({"game":"g", "entry":"e", field:"x"});
            let mut body = body.as_object().unwrap().clone();
            if command != "restore" {
                body.remove("entry");
            }
            refused(command, &Value::Object(body).to_string());
        }
    }
    for field in ["root", "device", "finish"] {
        refused("setup", &serde_json::json!({"service":"gdrive", "no-browser":true, field: if field == "finish" { Value::Bool(true) } else { Value::String("x".into()) }}).to_string());
    }
    refused("steam-games", r#"{"no-steam-cloud":true}"#);
    refused("install-wrap", r#"{"app-ids":[42],"dry-run":true}"#);
    refused("install-wrap", r#"{"app-ids":[42],"no-steam-cloud":true}"#);
}

// ---- responses ------------------------------------------------------------------------------

#[test]
fn a_response_is_an_http_1_1_answer_with_length_and_no_store() {
    assert_eq!(
        response(200, "text/plain", b"hi"),
        b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 2\r\nCache-Control: no-store\r\nX-Frame-Options: DENY\r\nContent-Security-Policy: frame-ancestors 'none'\r\nX-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\nConnection: close\r\n\r\nhi".to_vec()
    );
    let forbidden = String::from_utf8(response(403, "text/plain", b"")).unwrap();
    assert!(forbidden.starts_with("HTTP/1.1 403 Forbidden\r\n"));
    assert!(forbidden.contains("Content-Length: 0\r\n"));
}

#[test]
fn the_token_page_is_served_only_to_the_users_own_top_level_navigation() {
    let page = |extra: &[(&str, &str)]| {
        let mut request = parsed("GET", "/", &[], "");
        for (name, value) in extra {
            request.headers.push((name.to_string(), value.to_string()));
        }
        route(&request, TOKEN)
    };
    // A typed address, a bookmark or the opened browser, and a client with no fetch metadata.
    let own = [("Sec-Fetch-Site", "none"), ("Sec-Fetch-Dest", "document")];
    assert_eq!(page(&own), Route::Asset("index.html"));
    assert_eq!(
        page(&[("Sec-Fetch-Site", "same-origin")]),
        Route::Asset("index.html")
    );
    // Another site's link or frame, or any embedding, never gets the token.
    for hostile in [
        [
            ("Sec-Fetch-Site", "cross-site"),
            ("Sec-Fetch-Dest", "iframe"),
        ],
        [
            ("Sec-Fetch-Site", "same-site"),
            ("Sec-Fetch-Dest", "document"),
        ],
        [
            ("Sec-Fetch-Site", "cross-site"),
            ("Sec-Fetch-Dest", "document"),
        ],
        [("Sec-Fetch-Site", "none"), ("Sec-Fetch-Dest", "iframe")],
        [
            ("Sec-Fetch-Site", "same-origin"),
            ("Sec-Fetch-Dest", "frame"),
        ],
        [
            ("Sec-Fetch-Site", "same-origin"),
            ("Sec-Fetch-Dest", "embed"),
        ],
        [
            ("Sec-Fetch-Site", "same-origin"),
            ("Sec-Fetch-Dest", "object"),
        ],
        [
            ("Sec-Fetch-Site", "cross-site"),
            ("Sec-Fetch-Dest", "empty"),
        ],
    ] {
        assert_eq!(page(&hostile), Route::Forbidden, "{hostile:?}");
    }
    // `/index.html` is the same page.
    let mut framed = parsed("GET", "/index.html", &[], "");
    framed
        .headers
        .push(("Sec-Fetch-Dest".into(), "iframe".into()));
    assert_eq!(route(&framed, TOKEN), Route::Forbidden);
}

// ---- the panel arm of the command line ------------------------------------------------------

fn command_line(line: &[&str]) -> Result<cli::Args, save_relay::Error> {
    let owned: Vec<String> = line.iter().map(|word| word.to_string()).collect();
    cli::parse(&owned)
}

#[test]
fn panel_parses_its_port_and_no_open_flags() {
    let plain = command_line(&["panel"]).unwrap();
    assert_eq!(
        plain.command,
        Command::Panel {
            port: None,
            open: true
        }
    );
    assert!(!plain.json);

    let both = command_line(&["panel", "--port", "8080", "--no-open", "--json"]).unwrap();
    assert_eq!(
        both.command,
        Command::Panel {
            port: Some(8080),
            open: false
        }
    );
    assert!(both.json);
    assert_eq!(cli::command_name(&both.command), "panel");
}

#[test]
fn launch_option_cli_keeps_current_text_verbatim() {
    for (args, expected) in [
        (
            &["launch-option", "42", "--current=-novid %command%"] as &[_],
            Some("-novid %command%"),
        ),
        (&["launch-option", "42", "--current="] as &[_], Some("")),
        (
            &["launch-option", "42", "--current", "--current=value"] as &[_],
            Some("--current=value"),
        ),
    ] {
        let parsed = command_line(args).unwrap();
        assert_eq!(
            parsed.command,
            Command::LaunchOption {
                app_id: 42,
                remove: false,
                current: expected.map(str::to_owned),
            }
        );
    }
    let parsed = command_line(&["launch-option", "42", "--current=--remove"]).unwrap();
    assert_eq!(
        parsed.command,
        Command::LaunchOption {
            app_id: 42,
            remove: false,
            current: Some("--remove".to_string()),
        }
    );
}

#[test]
fn panel_refuses_a_bad_port_and_stray_words() {
    for line in [
        &["panel", "--port", "0"][..],
        &["panel", "--port", "65536"],
        &["panel", "--port", "x"],
        &["panel", "extra"],
    ] {
        let error = command_line(line).expect_err(&line.join(" "));
        assert_eq!(error.code(), "usage", "{}", line.join(" "));
    }
}

// ---- the server on a real loopback socket ---------------------------------------------------

/// The fake command runner: a `--json` envelope that echoes its arguments. `picture` writes
/// `picture_bytes` to its `--out` file (an empty file for "no picture"); `status` with `game`
/// `broken` prints no envelope. The envelope's `stdin` is what the command was given on it.
fn fake_run(
    picture_bytes: Vec<u8>,
) -> impl Fn(&[String], &[u8]) -> (i32, Vec<u8>) + Send + 'static {
    fake_run_seen(picture_bytes, None)
}

/// `fake_run`, which also sends each argument line of `picture` to `seen`, when there is one.
fn fake_run_seen(
    picture_bytes: Vec<u8>,
    seen: Option<mpsc::Sender<Vec<String>>>,
) -> impl Fn(&[String], &[u8]) -> (i32, Vec<u8>) + Send + 'static {
    move |args: &[String], stdin: &[u8]| {
        if args[0] == "picture" {
            if let Some(seen) = &seen {
                let _ = seen.send(args.to_vec());
            }
            let out = args.iter().position(|word| word == "--out").expect("--out");
            let _ = fs::write(&args[out + 1], &picture_bytes);
            let code = if picture_bytes.is_empty() { 1 } else { 0 };
            return (code, b"{}".to_vec());
        }
        if args.get(1).map(String::as_str) == Some("broken") {
            return (1, b"not an envelope".to_vec());
        }
        let envelope = serde_json::json!({
            "ok": true,
            "command": args[0],
            "data": { "argv": args, "stdin": String::from_utf8_lossy(stdin) },
        });
        (0, envelope.to_string().into_bytes())
    }
}

/// How long the socket helpers wait for the panel: its announcement, and one request's answer.
/// The panel answers in milliseconds, but a loaded runner (48 test threads beside a parallel
/// release build) can leave its threads unscheduled for many seconds on Windows. A server that
/// never answers still fails the test, here, and the message says so.
const PANEL_DEADLINE: Duration = Duration::from_secs(60);

/// Serve on port 0 in a thread; the announcement gives the port and the URL with the token.
/// The thread serves until the test process ends.
fn start(run: impl Fn(&[String], &[u8]) -> (i32, Vec<u8>) + Send + Sync + 'static) -> PanelData {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let announce = |data: &PanelData| {
            let _ = sender.send(data.clone());
        };
        let _ = panel::serve(Some(0), false, &announce, &run);
    });
    receiver
        .recv_timeout(PANEL_DEADLINE)
        .expect("the panel announces its URL")
}

fn token_in(url: &str) -> String {
    let port = url
        .strip_prefix("http://127.0.0.1:")
        .unwrap()
        .split('/')
        .next()
        .unwrap()
        .parse()
        .unwrap();
    let (status, page) = get(port, "/", None);
    assert_eq!(status, "HTTP/1.1 200 OK");
    String::from_utf8(page)
        .unwrap()
        .split("name=\"save-relay-token\" content=\"")
        .nth(1)
        .expect("injected token")
        .split('"')
        .next()
        .unwrap()
        .to_string()
}

/// Send `request` and read the answer to its end (the server closes the connection). The wait
/// tolerates a loaded runner but not a server that never answers: that fails the test at
/// `PANEL_DEADLINE` with a message naming the request.
fn exchange(port: u16, request: &[u8]) -> Vec<u8> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect");
    stream
        .set_read_timeout(Some(PANEL_DEADLINE))
        .expect("timeout");
    stream
        .set_write_timeout(Some(PANEL_DEADLINE))
        .expect("timeout");
    stream.write_all(request).expect("send");
    let mut answer = Vec::new();
    if let Err(error) = stream.read_to_end(&mut answer) {
        let request_line = String::from_utf8_lossy(request)
            .lines()
            .next()
            .unwrap_or_default()
            .to_string();
        panic!(
            "the panel sent no complete answer within {PANEL_DEADLINE:?} ({error}; \
             request line {request_line:?}; received {} bytes)",
            answer.len()
        );
    }
    answer
}

/// The status line and the body of an answer.
fn split(answer: &[u8]) -> (String, Vec<u8>) {
    let end = answer
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("a header end");
    let status = String::from_utf8_lossy(&answer[..end])
        .lines()
        .next()
        .unwrap_or_default()
        .to_string();
    (status, answer[end + 4..].to_vec())
}

fn get(port: u16, target: &str, header: Option<String>) -> (String, Vec<u8>) {
    let mut text = format!("GET {target} HTTP/1.1\r\nHost: 127.0.0.1\r\n");
    if let Some(header) = header {
        text.push_str(&header);
        text.push_str("\r\n");
    }
    text.push_str("\r\n");
    split(&exchange(port, text.as_bytes()))
}

fn post(port: u16, target: &str, header: Option<String>, body: &str) -> (String, Vec<u8>) {
    let mut text = format!(
        "POST {target} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\n",
        body.len()
    );
    if let Some(header) = header {
        text.push_str(&header);
        text.push_str("\r\n");
    }
    text.push_str("\r\n");
    text.push_str(body);
    split(&exchange(port, text.as_bytes()))
}

#[test]
fn the_server_announces_a_loopback_url_without_a_token() {
    let data = start(fake_run(Vec::new()));
    assert_eq!(data.url, format!("http://127.0.0.1:{}/", data.port));
    assert_eq!(token_in(&data.url).len(), 43);
    assert_ne!(data.port, 0);
}

#[test]
fn the_page_bootstraps_without_a_url_token() {
    let data = start(fake_run(Vec::new()));
    let token = token_in(&data.url);
    let (status, body) = get(data.port, &format!("/?token={token}"), None);
    assert_eq!(status, "HTTP/1.1 200 OK");
    assert!(String::from_utf8_lossy(&body).contains('<'));
    let (status, _) = get(data.port, "/", None);
    assert_eq!(status, "HTTP/1.1 200 OK");
    let wrong = format!("{TOKEN_HEADER}: {}", "x".repeat(43));
    let (status, _) = get(data.port, "/", Some(wrong));
    assert_eq!(status, "HTTP/1.1 403 Forbidden");
    let right = format!("{TOKEN_HEADER}: {token}");
    let (status, _) = get(data.port, "/", Some(right));
    assert_eq!(status, "HTTP/1.1 200 OK");
}

#[test]
fn an_api_post_runs_the_command_line_and_answers_its_envelope() {
    let data = start(fake_run(Vec::new()));
    let header = format!("{TOKEN_HEADER}: {}", token_in(&data.url));
    let (status, body) = post(data.port, "/api/status", Some(header), r#"{"game":"g"}"#);
    assert_eq!(status, "HTTP/1.1 200 OK");
    let envelope: Value = serde_json::from_slice(&body).expect("JSON");
    assert_eq!(envelope["ok"], true);
    assert_eq!(
        envelope["data"]["argv"],
        serde_json::json!(["status", "g", "--json"])
    );

    let (status, body) = post(data.port, "/api/status", None, r#"{"game":"g"}"#);
    assert_eq!(status, "HTTP/1.1 403 Forbidden");
    assert_eq!(body, b"forbidden".to_vec());
}

#[test]
fn steam_game_api_routes_run_with_numeric_ids_and_reject_extra_fields() {
    let data = start(fake_run(Vec::new()));
    let header = format!("{TOKEN_HEADER}: {}", token_in(&data.url));
    for (path, body, expected) in [
        (
            "/api/steam-games",
            r#"{"refresh":true}"#,
            vec!["steam-games", "--refresh", "--json"],
        ),
        (
            "/api/install-wrap",
            r#"{"app-ids":[42,43],"remove":true}"#,
            vec!["install-wrap", "42", "43", "--remove", "--json"],
        ),
        (
            "/api/launch-option",
            r#"{"appid":42,"current":"-novid %command%"}"#,
            vec![
                "launch-option",
                "42",
                "--current=-novid %command%",
                "--json",
            ],
        ),
    ] {
        let (status, body) = post(data.port, path, Some(header.clone()), body);
        assert_eq!(status, "HTTP/1.1 200 OK", "{path}");
        let envelope: Value = serde_json::from_slice(&body).expect("JSON envelope");
        assert_eq!(
            envelope["data"]["argv"],
            serde_json::json!(expected),
            "{path}"
        );
    }
    for (path, body) in [
        ("/api/install-wrap", r#"{"app-ids":["42"]}"#),
        ("/api/launch-option", r#"{"appid":42,"extra":true}"#),
    ] {
        let (status, body) = post(data.port, path, Some(header.clone()), body);
        assert_eq!(status, "HTTP/1.1 400 Bad Request", "{path}");
        let envelope: Value = serde_json::from_slice(&body).expect("JSON failure");
        assert_eq!(envelope["error"]["code"], "usage");
    }
}

#[test]
fn an_api_refusal_is_a_400_failure_envelope_and_an_unknown_command_is_404() {
    let data = start(fake_run(Vec::new()));
    let header = format!("{TOKEN_HEADER}: {}", token_in(&data.url));
    let (status, body) = post(data.port, "/api/status", Some(header.clone()), "{}");
    assert_eq!(status, "HTTP/1.1 400 Bad Request");
    let envelope: Value = serde_json::from_slice(&body).expect("JSON");
    assert_eq!(envelope["ok"], false);
    assert_eq!(envelope["error"]["code"], "usage");

    let (status, _) = post(data.port, "/api/picture", Some(header.clone()), "{}");
    assert_eq!(status, "HTTP/1.1 404 Not Found");

    let (status, _) = post(data.port, "/api/wrap", Some(header), "{}");
    assert_eq!(status, "HTTP/1.1 404 Not Found");
}

#[test]
fn an_output_that_is_not_an_envelope_is_a_500() {
    let data = start(fake_run(Vec::new()));
    let header = format!("{TOKEN_HEADER}: {}", token_in(&data.url));
    let (status, _) = post(
        data.port,
        "/api/status",
        Some(header),
        r#"{"game":"broken"}"#,
    );
    assert_eq!(status, "HTTP/1.1 500 Internal Server Error");
}

#[test]
fn a_picture_is_served_as_its_image_type_or_not_found() {
    let data = start(fake_run(PNG.to_vec()));
    let token = token_in(&data.url);
    let (status, body) = get(
        data.port,
        &format!("/picture/steam-1/entry/card.png?token={token}"),
        None,
    );
    assert_eq!(status, "HTTP/1.1 200 OK");
    assert_eq!(body, PNG.to_vec());

    let jpeg = start(fake_run(JPEG.to_vec()));
    let (status, body) = get(
        jpeg.port,
        &format!("/picture/g/e?token={}", token_in(&jpeg.url)),
        None,
    );
    assert_eq!(status, "HTTP/1.1 200 OK");
    assert_eq!(body, JPEG.to_vec());

    let none = start(fake_run(Vec::new()));
    let (status, _) = get(
        none.port,
        &format!("/picture/g/e?token={}", token_in(&none.url)),
        None,
    );
    assert_eq!(status, "HTTP/1.1 404 Not Found");

    let (status, _) = get(data.port, "/picture/g/e", None);
    assert_eq!(status, "HTTP/1.1 403 Forbidden");
}

#[test]
fn history_api_args_refuse_invalid_game_ids() {
    let error = save_relay::panel::api_args("history", br#"{"game":"con"}"#).unwrap_err();
    assert_eq!(error.code(), "usage");
    assert_eq!(error.to_string(), "invalid <game> id");
}

#[test]
fn picture_is_not_a_post_api_command() {
    // Pictures are read only through `GET /picture/<game>/<entry>`, whose route checks the
    // game id (see `picture_route_refuses_manifest_invalid_game_ids_before_running_cli`).
    let error =
        save_relay::panel::api_args("picture", br#"{"game":"CON","entry":"e"}"#).unwrap_err();
    assert_eq!(error.code(), "usage");
    assert_eq!(error.to_string(), "'picture' is not a panel command");
}

#[test]
fn picture_route_refuses_manifest_invalid_game_ids_before_running_cli() {
    let (seen, calls) = mpsc::channel();
    let data = start(fake_run_seen(Vec::new(), Some(seen)));
    let (status, _) = get(
        data.port,
        &format!("/picture/con/e?token={}", token_in(&data.url)),
        None,
    );
    assert_eq!(status, "HTTP/1.1 404 Not Found");
    assert!(calls.recv_timeout(Duration::from_millis(20)).is_err());
}

/// The picture command gets the game and the entry from the URL, and no file segment: a swap of
/// the two, or a file name in its command line, fails here.
#[test]
fn the_picture_command_gets_the_game_and_the_entry_from_the_url() {
    let (seen, argv) = mpsc::channel();
    let data = start(fake_run_seen(PNG.to_vec(), Some(seen)));
    let token = token_in(&data.url);
    let (status, body) = get(
        data.port,
        &format!("/picture/steam-1/2026-11-01/.save-relay-picture.png?token={token}"),
        None,
    );
    assert_eq!(status, "HTTP/1.1 200 OK");
    assert_eq!(body, PNG.to_vec());
    let line = argv
        .recv_timeout(Duration::from_secs(10))
        .expect("the picture command ran");
    let words: Vec<&str> = line.iter().map(String::as_str).collect();
    assert_eq!(words.len(), 6, "{words:?}");
    assert_eq!(&words[..3], &["picture", "steam-1", "2026-11-01"]);
    assert_eq!(words[3], "--out");
    assert_eq!(words[5], "--json");
}

#[test]
fn a_picture_url_in_panel_pictures_shape_loads_with_the_token_in_its_query() {
    // The shape `panelPicture(token)` builds (panel/src/App.tsx): `/picture/<game>/<entry>/<file>`
    // with `?token=` for the `<img>`, which cannot send the header. This URL is written by hand
    // here, and panel/src/picture.test.ts holds its own literal of the same shape. Nothing runs
    // one against the other, so a change to only one side is not caught by these tests.
    let data = start(fake_run(PNG.to_vec()));
    let token = token_in(&data.url);
    let built = format!("/picture/steam-1/2026-11-01/.save-relay-picture.png?token={token}");
    let (status, body) = get(data.port, &built, None);
    assert_eq!(status, "HTTP/1.1 200 OK");
    assert_eq!(body, PNG.to_vec());

    let without = "/picture/steam-1/2026-11-01/.save-relay-picture.png";
    let (status, _) = get(data.port, without, None);
    assert_eq!(status, "HTTP/1.1 403 Forbidden");
}

#[test]
fn the_front_end_files_are_refused_without_the_token_over_the_socket() {
    let data = start(fake_run(Vec::new()));
    let token = token_in(&data.url);
    let (status, _) = get(data.port, "/app.js", None);
    assert_eq!(status, "HTTP/1.1 403 Forbidden");
    let wrong = format!("{TOKEN_HEADER}: {}", "x".repeat(43));
    let (status, _) = get(data.port, "/app.css", Some(wrong));
    assert_eq!(status, "HTTP/1.1 403 Forbidden");
    let right = format!("{TOKEN_HEADER}: {token}");
    let (status, _) = get(data.port, "/app.js", Some(right));
    #[cfg(feature = "panel-dist")]
    assert_eq!(status, "HTTP/1.1 200 OK");
    #[cfg(not(feature = "panel-dist"))]
    assert_eq!(status, "HTTP/1.1 404 Not Found");
}

#[cfg(feature = "panel-dist")]
#[test]
fn the_page_loads_its_front_end_files_with_the_token_it_carries() {
    let data = start(fake_run(Vec::new()));
    let token = token_in(&data.url);
    let (status, page) = get(data.port, &format!("/?token={token}"), None);
    assert_eq!(status, "HTTP/1.1 200 OK");
    let page = String::from_utf8_lossy(&page).into_owned();
    for file in ["app.js", "app.css"] {
        assert!(page.contains(&format!("./{file}?token={token}")), "{file}");
        let (status, body) = get(data.port, &format!("/{file}?token={token}"), None);
        assert_eq!(status, "HTTP/1.1 200 OK", "{file}");
        assert!(!body.is_empty(), "{file}");
    }
}

#[test]
fn a_malformed_request_is_a_400_and_the_next_connection_is_still_served() {
    let data = start(fake_run(Vec::new()));
    let (status, _) = split(&exchange(data.port, b"GET / HTTP/1.0\r\n\r\n"));
    assert_eq!(status, "HTTP/1.1 400 Bad Request");
    let (status, _) = get(data.port, &format!("/?token={}", token_in(&data.url)), None);
    assert_eq!(status, "HTTP/1.1 200 OK");
}

#[test]
fn a_panicking_request_gets_500_and_the_server_serves_the_next_request() {
    let server = start(|args, _stdin| {
        if args.get(1).map(String::as_str) == Some("panic") {
            panic!("scripted request panic");
        }
        let envelope = serde_json::json!({"ok": true, "command": args[0], "data": {}});
        (0, envelope.to_string().into_bytes())
    });
    let token = token_in(&server.url);

    let (status, body) = post(
        server.port,
        "/api/status",
        Some(format!("{}: {token}", panel::TOKEN_HEADER)),
        r#"{"game":"panic"}"#,
    );
    assert!(status.starts_with("HTTP/1.1 500"), "{status}");
    assert!(String::from_utf8_lossy(&body).contains("failed unexpectedly"));

    let (status, body) = post(
        server.port,
        "/api/status",
        Some(format!("{}: {token}", panel::TOKEN_HEADER)),
        r#"{"game":"ok"}"#,
    );
    assert!(status.starts_with("HTTP/1.1 200"), "{status}");
    assert!(serde_json::from_slice::<Value>(&body).unwrap()["ok"]
        .as_bool()
        .unwrap());
}

#[test]
fn a_slow_request_does_not_block_another_connection() {
    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    let slow_gate = Arc::clone(&gate);
    let (started, started_rx) = mpsc::channel();
    let server = start(move |args, _stdin| {
        if args.get(1).map(String::as_str) == Some("slow") {
            let _ = started.send(());
            let (lock, ready) = &*slow_gate;
            let mut released = lock.lock().unwrap();
            while !*released {
                released = ready.wait(released).unwrap();
            }
        }
        let envelope = serde_json::json!({"ok": true, "command": args[0], "data": {}});
        (0, envelope.to_string().into_bytes())
    });
    let token = token_in(&server.url);
    let slow_token = token.clone();
    let port = server.port;
    let slow = thread::spawn(move || {
        post(
            port,
            "/api/status",
            Some(format!("{}: {slow_token}", panel::TOKEN_HEADER)),
            r#"{"game":"slow"}"#,
        )
    });
    started_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("the slow request reached its command");

    let (status, _) = post(
        server.port,
        "/api/status",
        Some(format!("{}: {token}", panel::TOKEN_HEADER)),
        r#"{"game":"fast"}"#,
    );
    let (lock, ready) = &*gate;
    *lock.lock().unwrap() = true;
    ready.notify_one();
    assert!(slow.join().unwrap().0.starts_with("HTTP/1.1 200"));
    assert!(status.starts_with("HTTP/1.1 200"), "{status}");
}

#[test]
fn a_port_that_is_taken_is_an_error_and_nothing_is_announced() {
    let held = TcpListener::bind(("127.0.0.1", 0)).expect("bind");
    let port = held.local_addr().expect("address").port();
    let announce = |_: &PanelData| panic!("nothing is announced when the port is taken");
    let run = fake_run(Vec::new());
    let error = panel::serve(Some(port), false, &announce, &run).expect_err("port in use");
    assert_eq!(error.code(), "io");
}

/// The whole head of an answer (status line and headers) as text.
fn head_of(answer: &[u8]) -> String {
    let end = answer
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("a header end");
    String::from_utf8_lossy(&answer[..end]).into_owned()
}

#[test]
fn every_answer_forbids_framing_and_a_framed_page_request_gets_no_token() {
    let data = start(fake_run(Vec::new()));
    let token = token_in(&data.url);
    let header = format!("{TOKEN_HEADER}: {token}");
    let page = |extra: &str| {
        exchange(
            data.port,
            format!("GET / HTTP/1.1\r\nHost: 127.0.0.1\r\n{extra}\r\n").as_bytes(),
        )
    };
    let answers = [
        // the page, a refusal, a bad request, an unknown route, an API answer, a picture miss
        page(""),
        page("Sec-Fetch-Site: cross-site\r\nSec-Fetch-Dest: iframe\r\n"),
        exchange(data.port, b"GET / HTTP/1.0\r\n\r\n"),
        exchange(
            data.port,
            format!("GET /nope HTTP/1.1\r\nHost: 127.0.0.1\r\n{header}\r\n\r\n").as_bytes(),
        ),
        exchange(
            data.port,
            format!(
                "POST /api/status HTTP/1.1\r\nHost: 127.0.0.1\r\n{header}\r\nContent-Length: 2\r\n\r\n{{}}"
            )
            .as_bytes(),
        ),
        exchange(
            data.port,
            format!("GET /picture/g/e HTTP/1.1\r\nHost: 127.0.0.1\r\n{header}\r\n\r\n").as_bytes(),
        ),
    ];
    for answer in &answers {
        let head = head_of(answer);
        assert!(head.contains("\r\nX-Frame-Options: DENY"), "{head}");
        assert!(
            head.contains("\r\nContent-Security-Policy: frame-ancestors 'none'"),
            "{head}"
        );
    }
    // The page for the user's own navigation has the token; the framed request is refused and
    // its answer, like every refusal, has no token in it.
    let (status, body) = split(&answers[0]);
    assert_eq!(status, "HTTP/1.1 200 OK");
    assert!(String::from_utf8_lossy(&body).contains(&token));
    let (status, body) = split(&answers[1]);
    assert_eq!(status, "HTTP/1.1 403 Forbidden");
    assert!(!String::from_utf8_lossy(&body).contains(&token));
}

#[test]
fn picture_temp_folder_is_cleaned_up_on_success_early_return_and_panic() {
    let (dirs_tx, dirs_rx) = mpsc::channel();
    let server = start(move |args, _stdin| {
        if args[0] == "picture" {
            let out_idx = args.iter().position(|word| word == "--out").expect("--out");
            let out_path = std::path::PathBuf::from(&args[out_idx + 1]);
            let folder = out_path.parent().expect("temp folder").to_path_buf();
            assert!(folder.exists(), "temp folder exists while picture runs");
            let _ = dirs_tx.send(folder);
            match args[2].as_str() {
                "ok" => {
                    fs::write(&out_path, PNG).expect("write png");
                    return (0, b"{}".to_vec());
                }
                "fail" => {
                    fs::write(&out_path, b"partial").expect("write partial");
                    return (1, b"{}".to_vec());
                }
                "bad-magic" => {
                    fs::write(&out_path, b"not-an-image").expect("write invalid");
                    return (0, b"{}".to_vec());
                }
                "panic" => {
                    fs::write(&out_path, PNG).expect("write before panic");
                    panic!("scripted picture panic");
                }
                other => panic!("unexpected entry {other}"),
            }
        }
        let envelope = serde_json::json!({"ok": true, "command": args[0], "data": {}});
        (0, envelope.to_string().into_bytes())
    });
    let token = token_in(&server.url);

    for (entry, expected_prefix) in [
        ("ok", "HTTP/1.1 200"),
        ("fail", "HTTP/1.1 404"),
        ("bad-magic", "HTTP/1.1 404"),
        ("panic", "HTTP/1.1 500"),
    ] {
        let (status, _) = get(
            server.port,
            &format!("/picture/steam-1/{entry}?token={token}"),
            None,
        );
        assert!(
            status.starts_with(expected_prefix),
            "{entry}: got {status}, expected {expected_prefix}"
        );
        let folder = dirs_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("captured temp folder");
        assert!(
            !folder.exists(),
            "{entry}: temp folder {} leaked on disk",
            folder.display()
        );
    }

    let (status, _) = get(server.port, &format!("/?token={token}"), None);
    assert_eq!(status, "HTTP/1.1 200 OK");
}

#[test]
fn concurrent_connections_are_bounded_and_panicking_workers_release_their_permits() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    const LIMIT: usize = panel::MAX_CONNECTIONS;
    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    let slow_gate = Arc::clone(&gate);
    let in_flight = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let active_counter = Arc::clone(&in_flight);
    let peak_counter = Arc::clone(&peak);
    let (started_tx, started_rx) = mpsc::channel();

    let server = start(move |args, _stdin| {
        let current = active_counter.fetch_add(1, Ordering::SeqCst) + 1;
        peak_counter.fetch_max(current, Ordering::SeqCst);
        struct ActiveDrop(Arc<AtomicUsize>);
        impl Drop for ActiveDrop {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::SeqCst);
            }
        }
        let _active = ActiveDrop(Arc::clone(&active_counter));

        match args.get(1).map(String::as_str) {
            Some("hold") | Some("hold-panic") => {
                let _ = started_tx.send(());
                let (lock, ready) = &*slow_gate;
                let mut released = lock.lock().unwrap();
                while !*released {
                    released = ready.wait(released).unwrap();
                }
                drop(released);
                if args.get(1).map(String::as_str) == Some("hold-panic") {
                    panic!("scripted held worker panic");
                }
            }
            _ => {}
        }
        let envelope = serde_json::json!({"ok": true, "command": args[0], "data": {}});
        (0, envelope.to_string().into_bytes())
    });
    let token = token_in(&server.url);

    let mut held = Vec::with_capacity(LIMIT);
    for index in 0..LIMIT {
        let port = server.port;
        let header = format!("{TOKEN_HEADER}: {token}");
        let game = if index == 0 { "hold-panic" } else { "hold" };
        held.push(thread::spawn(move || {
            post(
                port,
                "/api/status",
                Some(header),
                &format!(r#"{{"game":"{game}"}}"#),
            )
        }));
    }
    for _ in 0..LIMIT {
        started_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("worker entered command");
    }

    // All 16 worker permits are occupied: excess connections are answered immediately with 503
    // rather than spawning more worker threads.
    let mut excess = Vec::new();
    for _ in 0..8 {
        let port = server.port;
        let tok = token.clone();
        excess.push(thread::spawn(move || {
            exchange(
                port,
                format!("GET /?token={tok} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").as_bytes(),
            )
        }));
    }
    for join in excess {
        let raw_answer = join.join().expect("excess connection finished");
        let head = head_of(&raw_answer);
        assert!(head.contains("\r\nX-Frame-Options: DENY"), "{head}");
        assert!(
            head.contains("\r\nContent-Security-Policy: frame-ancestors 'none'"),
            "{head}"
        );
        let (status, _) = split(&raw_answer);
        assert_eq!(status, "HTTP/1.1 503 Service Unavailable");
    }
    assert!(
        peak.load(Ordering::SeqCst) <= LIMIT,
        "peak concurrent workers exceeded {LIMIT}: {}",
        peak.load(Ordering::SeqCst)
    );

    // Release the 16 held workers (one panics, 15 succeed).
    {
        let (lock, ready) = &*gate;
        *lock.lock().unwrap() = true;
        ready.notify_all();
    }
    for (index, join) in held.into_iter().enumerate() {
        let (status, _) = join.join().expect("held worker joined");
        if index == 0 {
            assert!(status.starts_with("HTTP/1.1 500"), "{status}");
        } else {
            assert_eq!(status, "HTTP/1.1 200 OK");
        }
    }

    // All 16 permits—including the panicking worker's—are available again: verify by holding all
    // 16 simultaneously a second time.
    {
        let (lock, _) = &*gate;
        *lock.lock().unwrap() = false;
    }
    let mut second_wave = Vec::with_capacity(LIMIT);
    for _ in 0..LIMIT {
        let port = server.port;
        let header = format!("{TOKEN_HEADER}: {token}");
        second_wave.push(thread::spawn(move || {
            post(port, "/api/status", Some(header), r#"{"game":"hold"}"#)
        }));
    }
    for _ in 0..LIMIT {
        started_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("second-wave worker acquired permit");
    }
    {
        let (lock, ready) = &*gate;
        *lock.lock().unwrap() = true;
        ready.notify_all();
    }
    for join in second_wave {
        let (status, _) = join.join().expect("second-wave worker joined");
        assert_eq!(status, "HTTP/1.1 200 OK");
    }
}
