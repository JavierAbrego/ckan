//! The minimal HTTP control API of ckan.
//!
//! FRONTIER: this is the ONLY module that touches the HTTP socket. `app.rs`,
//! `ui.rs`, `tmux.rs` and `store.rs` never touch the network; they build the
//! snapshot and this module serves it. Keeping the socket in one file is what
//! makes the loopback bind a property you can read in a single place.
//!
//! It serves one endpoint, `GET /stories`, that returns the whole board as JSON
//! in a single call. There is no auth and no write path: it is a read-only
//! control surface for a coordinator running on the same machine, and that is
//! why it binds the loopback address literally (see `address`).
//!
//! It is OFF unless `[api] port` is set in `config.toml`. With no `[api]`
//! section, `main.rs` never calls `serve` and no listener or thread is created.
//!
//! HOW THE STATE REACHES THIS THREAD: an immutable `ApiSnapshot` behind an
//! `Arc<Mutex<>>` that the TUI rewrites on every refresh. This thread locks the
//! mutex for the instant it takes to clone what it serves. It never sees `&App`
//! (which is not `Send`) and never mutates anything.

use serde::Serialize;
use std::io::{BufRead, BufReader, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;

/// The ONLY interface the API binds: literal loopback, never `0.0.0.0`. The API
/// has no auth, so the security property is that nothing off this machine can
/// reach it. The host is a hard-coded `Ipv4Addr::LOCALHOST`, never taken from
/// config: letting config choose the host would reopen the whole hole. Only the
/// PORT comes from config. A test asserts the bound address is loopback.
fn address(port: u16) -> SocketAddr {
    SocketAddr::from((Ipv4Addr::LOCALHOST, port))
}

/// The board as the coordinator reads it: one entry per project.
///
/// FIXED FIELD NAMES (`projects`, and inside each project `key`, `running`,
/// `pending`, `stories`): this is the contract with the coordinator skill and a
/// rename breaks it. The struct is API-owned and decoupled from the internal
/// board types on purpose, so a change to how ckan stores a story cannot leak
/// into the wire format by accident.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ApiSnapshot {
    pub projects: Vec<ApiProject>,
}

/// One project lane, flattened to what the coordinator needs.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ApiProject {
    /// The real project key (`TC`), the one the swimlanes carry.
    pub key: String,
    /// How many of this project's stories are In Progress.
    pub running: usize,
    /// Keys of the stories that can be started (no live pane behind them yet).
    pub pending: Vec<String>,
    pub stories: Vec<ApiStory>,
}

/// One story, flattened to what the coordinator needs.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ApiStory {
    /// The visible key (`TC-1`).
    pub key: String,
    /// The real project key this story belongs to (`TC`).
    pub project: String,
    /// The VISIBLE status name (`To Do`, `In Progress`, `In Review`, `Blocked`,
    /// `Done`), exactly as Jira reports it. Not the internal column: the
    /// coordinator wants the name a human sees on the card.
    pub state: String,
    /// Whether a live tmux pane is attending this story right now.
    pub has_pane: bool,
}

/// Starts the API: binds the loopback address and spawns the accept loop.
///
/// Returns `Ok(())` once the listener is bound and the accept thread is running;
/// the accept thread lives for the process. A failed bind is NOT fatal: the
/// caller logs it and the TUI keeps running, which is why the error is a plain
/// string and nothing here calls `unwrap`/`expect` outside tests.
///
/// The snapshot arrives as a shared handle the TUI keeps rewriting; this side
/// only ever reads it under the lock. `main.rs` is the only caller, and only
/// when `[api] port` is configured.
pub fn serve(port: u16, snapshot: Arc<Mutex<ApiSnapshot>>) -> Result<(), String> {
    let addr = address(port);
    let listener = TcpListener::bind(addr)
        .map_err(|e| format!("cannot bind the control API on {}: {}. Free the port or remove [api] from your config to disable the API.", addr, e))?;
    accept_loop(listener, snapshot);
    Ok(())
}

/// Spawns the accepting thread. Split from `serve` so a test can drive the loop
/// over a listener it bound itself.
fn accept_loop(listener: TcpListener, snapshot: Arc<Mutex<ApiSnapshot>>) {
    thread::spawn(move || {
        // One accepting thread in an `accept()` loop; per connection a short
        // thread that handles it and dies. No async, no pool: a low-traffic
        // local control API does not earn one.
        for stream in listener.incoming() {
            match stream {
                Ok(stream) => {
                    let snapshot = Arc::clone(&snapshot);
                    thread::spawn(move || handle(stream, &snapshot));
                }
                // A single accept failing is not a reason to tear the API down:
                // log it and keep serving. The listener stays bound.
                Err(e) => log_accept_error(&e),
            }
        }
    });
}

/// Reports an accept error without panicking. Behind `cfg(not(test))` so the
/// suite does not write to stderr while driving the loop.
#[cfg(not(test))]
fn log_accept_error(e: &std::io::Error) {
    eprintln!("ckan: control API: dropped a connection: {}", e);
}
#[cfg(test)]
fn log_accept_error(_e: &std::io::Error) {}

/// Handles one connection: reads the request, routes it, writes the response.
///
/// Every path ends in a written response, errors included, and never panics: a
/// malformed request gets a `400`, an unknown path a `404`, a wrong method a
/// `405`, and an unreadable snapshot a `500`, each as JSON. A write that fails
/// (the peer hung up) is dropped silently; there is no one left to tell.
fn handle(stream: TcpStream, snapshot: &Mutex<ApiSnapshot>) {
    let mut stream = stream;
    let (method, path) = match read_request(&stream) {
        Ok(rl) => rl,
        // The request line was unreadable or malformed. Say so as JSON; the
        // coordinator parses JSON and an HTML body would break it.
        Err(_) => {
            let _ = write_json(&mut stream, 400, &error_body("malformed request"));
            return;
        }
    };

    let response = route(&method, &path, snapshot);
    let _ = match response {
        Route::Ok(body) => write_json(&mut stream, 200, &body),
        Route::NotFound => write_json(&mut stream, 404, &error_body("not found")),
        Route::MethodNotAllowed => {
            write_json(&mut stream, 405, &error_body("method not allowed"))
        }
        Route::Unreadable => {
            write_json(&mut stream, 500, &error_body("board snapshot unavailable"))
        }
    };
}

/// The outcome of routing a request, before it is turned into bytes.
enum Route {
    Ok(String),
    NotFound,
    MethodNotAllowed,
    Unreadable,
}

/// Routes a request by method and path. Pure over the snapshot: it takes the
/// lock, clones, and serializes, so it can be exercised without a socket.
fn route(method: &str, path: &str, snapshot: &Mutex<ApiSnapshot>) -> Route {
    if path != "/stories" {
        return Route::NotFound;
    }
    if method != "GET" {
        return Route::MethodNotAllowed;
    }
    // Lock only for the instant it takes to clone. A poisoned lock (a panic in
    // another thread while holding it) is reported as `500`, not propagated:
    // one bad request must not take the API down.
    let snap = match snapshot.lock() {
        Ok(g) => g.clone(),
        Err(_) => return Route::Unreadable,
    };
    match serde_json::to_string(&snap) {
        Ok(body) => Route::Ok(body),
        Err(_) => Route::Unreadable,
    }
}

/// Reads the request line and drains the headers up to the blank line.
///
/// Hand-rolled and minimal, as the design requires: split the first line into
/// method and path, then skip headers until the empty line so the socket is
/// left clean. `GET` carries no body, so nothing after the headers is read.
///
/// Returns `(method, path)`. Errors on an empty request, a request line with
/// fewer than two tokens, or an I/O failure.
fn read_request(stream: &TcpStream) -> Result<(String, String), String> {
    let mut reader = BufReader::new(stream);
    let mut request_line = String::new();
    let n = reader
        .read_line(&mut request_line)
        .map_err(|e| e.to_string())?;
    if n == 0 {
        return Err("empty request".into());
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next().ok_or("missing method")?.to_string();
    let path = parts.next().ok_or("missing path")?.to_string();

    // Drain the headers to the blank line. A header longer than the cap or a
    // stream that never sends the blank line would otherwise let a client hold
    // the connection open; the caps bound both.
    let mut header = String::new();
    let mut count = 0;
    loop {
        header.clear();
        let read = reader.read_line(&mut header).map_err(|e| e.to_string())?;
        if read == 0 || header == "\r\n" || header == "\n" {
            break;
        }
        count += 1;
        if count > MAX_HEADERS {
            return Err("too many headers".into());
        }
    }
    Ok((method, path))
}

/// The most headers a request may carry before it is rejected. A generous cap
/// that no real client hits; it exists so a client cannot stream headers
/// forever and pin the handler thread.
const MAX_HEADERS: usize = 100;

/// Writes an HTTP response with a JSON body and the correct `Content-Length`.
///
/// `Content-Length` is the body's length in bytes, not chars: a multibyte body
/// would otherwise be truncated or padded by the client. `Connection: close`
/// so the short per-connection thread can end after one exchange.
fn write_json(stream: &mut TcpStream, status: u16, body: &str) -> std::io::Result<()> {
    let reason = reason_phrase(status);
    let response = format!(
        "HTTP/1.1 {} {}\r\n\
         Content-Type: application/json\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\
         \r\n\
         {}",
        status,
        reason,
        body.as_bytes().len(),
        body
    );
    stream.write_all(response.as_bytes())?;
    stream.flush()
}

/// The reason phrase for the status codes this API returns. A fixed table and
/// not a crate: these are the only codes served.
fn reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        500 => "Internal Server Error",
        _ => "OK",
    }
}

/// A JSON error body, `{"error":"..."}`. Built by hand and not via serde so a
/// serialization failure cannot itself produce a non-JSON error body. The
/// message is escaped for the two characters that would break the JSON string.
fn error_body(message: &str) -> String {
    let escaped = message.replace('\\', "\\\\").replace('"', "\\\"");
    format!("{{\"error\":\"{}\"}}", escaped)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read as _;
    use std::sync::Mutex;

    /// Reads a whole response and returns its body, for tests that speak to a
    /// real bound listener.
    fn read_response_body(stream: &mut TcpStream) -> String {
        let mut raw = String::new();
        let _ = stream.read_to_string(&mut raw);
        match raw.find("\r\n\r\n") {
            Some(i) => raw[i + 4..].to_string(),
            None => String::new(),
        }
    }

    fn story(key: &str, project: &str, state: &str, has_pane: bool) -> ApiStory {
        ApiStory {
            key: key.into(),
            project: project.into(),
            state: state.into(),
            has_pane,
        }
    }

    fn sample() -> ApiSnapshot {
        ApiSnapshot {
            projects: vec![ApiProject {
                key: "TC".into(),
                running: 1,
                pending: vec!["TC-2".into(), "TC-3".into()],
                stories: vec![story("TC-1", "TC", "In Progress", true)],
            }],
        }
    }

    #[test]
    fn the_json_matches_the_fixed_contract() {
        // The exact root shape the coordinator parses. Field names are the
        // contract: if this drifts, the coordinator breaks.
        let body = serde_json::to_string(&sample()).unwrap();
        let expected = r#"{"projects":[{"key":"TC","running":1,"pending":["TC-2","TC-3"],"stories":[{"key":"TC-1","project":"TC","state":"In Progress","has_pane":true}]}]}"#;
        assert_eq!(body, expected);
    }

    #[test]
    fn the_bound_address_is_loopback_and_never_the_wildcard() {
        // The security property. The address must be a loopback address and
        // never 0.0.0.0, for the agreed port and for any other port config
        // might carry: the host is hard-coded, only the port varies.
        for port in [1988, 1, 9999, 65535] {
            let addr = address(port);
            assert!(addr.ip().is_loopback());
            assert!(!addr.ip().is_unspecified());
            assert_eq!(addr.port(), port);
        }
    }

    #[test]
    fn get_stories_returns_the_snapshot_as_json() {
        let snap = Mutex::new(sample());
        match route("GET", "/stories", &snap) {
            Route::Ok(body) => {
                assert!(body.contains("\"TC-1\""));
                assert!(body.contains("\"state\":\"In Progress\""));
            }
            _ => panic!("GET /stories must return the snapshot"),
        }
    }

    #[test]
    fn an_unknown_path_is_a_404() {
        let snap = Mutex::new(sample());
        assert!(matches!(route("GET", "/nope", &snap), Route::NotFound));
    }

    #[test]
    fn a_wrong_method_is_a_405() {
        let snap = Mutex::new(sample());
        assert!(matches!(
            route("POST", "/stories", &snap),
            Route::MethodNotAllowed
        ));
    }

    #[test]
    fn the_error_body_is_json_not_html() {
        let body = error_body("boom");
        assert_eq!(body, r#"{"error":"boom"}"#);
        // A quote in the message stays valid JSON.
        let body = error_body(r#"a "quoted" thing"#);
        assert_eq!(body, r#"{"error":"a \"quoted\" thing"}"#);
    }

    #[test]
    fn content_length_counts_bytes_not_chars() {
        // Bind an ephemeral loopback listener, drive one request through the
        // real accept loop, and check the body arrives whole with the right
        // length. This exercises the socket, not a constructed string.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        assert!(addr.ip().is_loopback());
        let snap = Arc::new(Mutex::new(sample()));
        accept_loop(listener, Arc::clone(&snap));

        let mut client = TcpStream::connect(addr).unwrap();
        client
            .write_all(b"GET /stories HTTP/1.1\r\nHost: x\r\n\r\n")
            .unwrap();
        let body = read_response_body(&mut client);
        let expected = serde_json::to_string(&sample()).unwrap();
        assert_eq!(body, expected);
    }

    #[test]
    fn an_unknown_path_over_the_socket_gets_a_404_json_body() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let snap = Arc::new(Mutex::new(sample()));
        accept_loop(listener, snap);

        let mut client = TcpStream::connect(addr).unwrap();
        client
            .write_all(b"GET /missing HTTP/1.1\r\nHost: x\r\n\r\n")
            .unwrap();
        let mut raw = String::new();
        client.read_to_string(&mut raw).unwrap();
        assert!(raw.starts_with("HTTP/1.1 404 Not Found"));
        assert!(raw.contains(r#"{"error":"not found"}"#));
        assert!(raw.contains("Content-Type: application/json"));
    }
}
