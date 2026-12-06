//! The sign-in loopback listener reads the whole request head before it answers. Windows resets a
//! connection that is closed with request bytes still unread, and the browser then shows
//! "connection reset" instead of the signed-in page.
use save_relay::clients::GOOGLE_DESKTOP;
use save_relay::http::{Request, Response, Transport};
use save_relay::oauth::{sign_in_browser, GOOGLE};
use save_relay::Result;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

struct Mock;
impl Transport for Mock {
    fn send(&self, request: &Request) -> Result<Response> {
        assert_eq!(request.url, GOOGLE.token_url);
        Ok(Response::new(
            200,
            r#"{"access_token":"a","refresh_token":"r","expires_in":3600}"#,
        ))
    }
}

fn query(url: &str, key: &str) -> String {
    let query = url.split_once('?').unwrap().1;
    let pair = query
        .split('&')
        .find_map(|p| p.strip_prefix(&format!("{key}=")))
        .unwrap();
    pair.replace("%3A", ":").replace("%2F", "/")
}

/// A browser-like request: the request line first, then a browser's headers in a second
/// write a moment later (as a head split across two segments arrives).
fn browser_request(addr: &str, target: &str) -> std::io::Result<String> {
    let mut stream = TcpStream::connect(addr)?;
    stream.write_all(format!("GET {target} HTTP/1.1\r\n").as_bytes())?;
    stream.flush()?;
    std::thread::sleep(Duration::from_millis(100));
    let mut headers = format!("Host: {addr}\r\nConnection: keep-alive\r\n");
    for i in 0..20 {
        headers.push_str(&format!("X-Browser-Header-{i}: {}\r\n", "v".repeat(60)));
    }
    headers.push_str("\r\n");
    stream.write_all(headers.as_bytes())?;
    let mut answer = String::new();
    stream.read_to_string(&mut answer)?;
    Ok(answer)
}

#[test]
fn a_browser_request_gets_the_whole_signed_in_page() {
    let (sender, receiver) = std::sync::mpsc::channel();
    let open = move |url: &str| {
        let redirect = query(url, "redirect_uri");
        let state = query(url, "state");
        let addr = redirect
            .strip_prefix("http://")
            .and_then(|s| s.strip_suffix('/'))
            .unwrap()
            .to_string();
        let sender = sender.clone();
        std::thread::spawn(move || {
            let answer = browser_request(&addr, &format!("/?code=c&state={state}"));
            sender.send(answer.map_err(|e| e.to_string())).unwrap();
        });
        Ok(())
    };
    let tokens = sign_in_browser(&GOOGLE, GOOGLE_DESKTOP, &Mock, &open, || 1000);
    assert_eq!(tokens.unwrap().access.expose(), "a");
    let answer = receiver
        .recv()
        .unwrap()
        .expect("the browser's read is not reset");
    assert!(answer.starts_with("HTTP/1.1 200 OK"), "{answer}");
    assert!(answer.contains("Signed in to save-relay"), "{answer}");
}

fn raw(addr: &str, bytes: &[u8], shut: bool) -> String {
    let mut stream = TcpStream::connect(addr).unwrap();
    let _ = stream.write_all(bytes);
    if shut {
        let _ = stream.shutdown(std::net::Shutdown::Write);
    }
    let mut answer = Vec::new();
    let _ = stream.read_to_end(&mut answer);
    String::from_utf8_lossy(&answer).into_owned()
}

/// A head over the cap is answered `431` and the sign-in keeps waiting; a head that is cut off
/// before its blank line is not taken as the redirect, even with this sign-in's code and state.
#[test]
fn an_oversized_or_cut_off_head_is_not_the_redirect() {
    let (sender, receiver) = std::sync::mpsc::channel();
    let open = move |url: &str| {
        let redirect = query(url, "redirect_uri");
        let state = query(url, "state");
        let addr = redirect
            .strip_prefix("http://")
            .and_then(|s| s.strip_suffix('/'))
            .unwrap()
            .to_string();
        let sender = sender.clone();
        std::thread::spawn(move || {
            let mut big = format!("GET /?code=big&state={state} HTTP/1.1\r\nHost: {addr}\r\n");
            big.push_str(&format!("X-Big: {}\r\n\r\n", "b".repeat(9000)));
            let oversized = raw(&addr, big.as_bytes(), false);
            let cut = raw(
                &addr,
                format!("GET /?code=cut&state={state} HTTP/1.1\r\nHost: {addr}\r\n").as_bytes(),
                true,
            );
            let real = raw(
                &addr,
                format!("GET /?code=c&state={state} HTTP/1.1\r\nHost: {addr}\r\n\r\n").as_bytes(),
                false,
            );
            sender.send((oversized, cut, real)).unwrap();
        });
        Ok(())
    };
    let tokens = sign_in_browser(&GOOGLE, GOOGLE_DESKTOP, &Mock, &open, || 1000);
    assert_eq!(tokens.unwrap().access.expose(), "a");
    let (oversized, cut, real) = receiver.recv().unwrap();
    assert!(oversized.starts_with("HTTP/1.1 431"), "{oversized}");
    assert!(!cut.contains("200 OK"), "{cut}");
    assert!(real.starts_with("HTTP/1.1 200 OK"), "{real}");
}
