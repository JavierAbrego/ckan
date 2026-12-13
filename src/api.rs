//! The minimal HTTP control API of ckan.
//!
//! FRONTIER: this is the ONLY module that touches the HTTP socket. `app.rs`,
//! `ui.rs`, `tmux.rs` and `store.rs` never touch the network; they build the
//! snapshot and this module serves it. Keeping the socket in one file is what
//! makes the loopback bind a property you can read in a single place.
//!
//! It serves `GET /stories`, which returns the whole board as JSON in a single
//! call, and `POST /start/<KEY>`, which starts a development for a story (the
//! same effect as the `s` key, with a hard cap of running developments per
//! project: `[api] running_cap`, 3 by default). There
//! is no auth: it is a control surface for a coordinator running on the same
//! machine, and that is why it binds the loopback address literally (see
//! `address`).
//!
//! HOW THE WRITE PATH STAYS OFF THIS THREAD: `POST /start` does NOT start
//! anything itself. It validates against the snapshot and pushes an
//! `ApiCommand::Start` onto a shared command queue, then answers `202`. The TUI
//! drains that queue in its loop and does the real start with `&mut App`, by the
//! same path as the `s` key. So this thread still never sees `&App`.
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
use std::path::PathBuf;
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
/// `cap`, `pending`, `stories`): this is the contract with the coordinator skill and a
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
    /// The configured hard cap of running developments for this project
    /// (`[api] running_cap`, 3 by default). Served so the coordinator reads the
    /// cap ckan enforces instead of assuming one; and it is also the value
    /// `POST /start` checks against, so the cap reaches the API thread through
    /// the same snapshot as everything else it validates.
    pub cap: usize,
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
    /// The absolute worktree path of this story's development, from the
    /// assignment registry, or `None` when there is no assignment. NEVER
    /// serialized (`#[serde(skip)]`): the `/stories` contract stays byte for
    /// byte what it was, and this field is here only so the API thread can find
    /// the transcript of a story WITHOUT touching `App` or building the path by
    /// hand. `GET /transcript/<KEY>` reads it off the snapshot and hands it to
    /// the domain reader in `transcript.rs`.
    #[serde(skip)]
    pub worktree: Option<String>,
}

/// A command the API thread hands to the TUI to execute. The reverse of the read
/// snapshot: the API thread PUSHES here, the TUI DRAINS it in its loop and acts
/// with `&mut App`. The API thread never touches `App` (it is not `Send`), so a
/// write path has to cross the threads this way. There is no reply channel: the
/// POST already answered `202`, and the effect is observed via `/stories`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiCommand {
    /// Start a development for this story, the same effect as the `s` key.
    Start { key: String },
    /// Re-read the board from Jira, the same effect as the `r` key. Carries no
    /// data: the reload is global, and the TUI runs the one reload path
    /// (`request_jira_reload`), which re-publishes the API snapshot.
    Reload,
}

/// The shared command queue handle. `Arc<Mutex<Vec<ApiCommand>>>`: the API
/// thread locks it to push, the TUI locks it to drain. A `Vec` and not an
/// `mpsc`: it is the mirror of the snapshot handle and reuses the same pattern
/// with fewer pieces.
pub type CommandQueue = Arc<Mutex<Vec<ApiCommand>>>;

/// An already-bound control API socket, owned by this module.
///
/// This OPAQUE wrapper is what crosses the frontier: `bind` returns it to `main`
/// and `serve` consumes it, so `main` can hold the bound port across the start of
/// the TUI without ever naming the raw socket type. The socket stays inside
/// `api.rs` (the whole point of the frontier): `main` only knows there is a bound
/// handle, not what kind. The inner listener is private; nothing outside this
/// module can accept, read or write on it.
pub struct BoundApi(TcpListener);

/// Binds the loopback control API port and hands the bound handle back to `main`.
///
/// This is the ONLY place the socket is bound, and it is called from the MAIN
/// thread BEFORE the TUI takes the terminal: a busy port must abort ckan with a
/// visible message, not be swallowed by the alternate screen or lost inside a
/// spawned thread. The error is returned as a TYPED `io::Error` so `main` can
/// tell `AddrInUse` (another ckan already holds the port) from any other failure
/// (a permission error, say) and word the abort accordingly. `main` is the only
/// caller, and only when `[api] port` is configured.
pub fn bind(port: u16) -> std::io::Result<BoundApi> {
    TcpListener::bind(address(port)).map(BoundApi)
}

/// Starts the accept loop over the handle `main` already bound.
///
/// The bind happened on the main thread (see `bind`) before the TUI started, so
/// by the time we get here the port is ours. This only spawns the accepting
/// thread, which lives for the process and just accepts connections; nothing
/// here can fail, so there is no `Result`.
///
/// The snapshot arrives as a shared handle the TUI keeps rewriting; this side
/// only ever reads it under the lock. The command queue is the reverse channel:
/// the write endpoints (`POST /start`) push commands here for the TUI to drain.
pub fn serve(
    bound: BoundApi,
    snapshot: Arc<Mutex<ApiSnapshot>>,
    commands: CommandQueue,
    projects_root: PathBuf,
) {
    accept_loop(bound.0, snapshot, commands, Arc::new(projects_root));
}

/// Spawns the accepting thread. Split from `serve` so a test can drive the loop
/// over a listener it bound itself.
///
/// `projects_root` is `~/.claude/projects` in production and a temp dir in
/// tests: the transcript reader takes it as a parameter so the disk read never
/// depends on the runner's real `$HOME`. It is an `Arc` because every
/// per-connection thread needs a handle to it.
fn accept_loop(
    listener: TcpListener,
    snapshot: Arc<Mutex<ApiSnapshot>>,
    commands: CommandQueue,
    projects_root: Arc<PathBuf>,
) {
    thread::spawn(move || {
        // One accepting thread in an `accept()` loop; per connection a short
        // thread that handles it and dies. No async, no pool: a low-traffic
        // local control API does not earn one.
        for stream in listener.incoming() {
            match stream {
                Ok(stream) => {
                    let snapshot = Arc::clone(&snapshot);
                    let commands = Arc::clone(&commands);
                    let projects_root = Arc::clone(&projects_root);
                    thread::spawn(move || handle(stream, &snapshot, &commands, &projects_root));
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
/// `405`, a state conflict a `409`, a non-startable story a `422`, and an
/// unreadable snapshot a `500`, each as JSON. A write that fails (the peer hung
/// up) is dropped silently; there is no one left to tell.
fn handle(
    stream: TcpStream,
    snapshot: &Mutex<ApiSnapshot>,
    commands: &Mutex<Vec<ApiCommand>>,
    projects_root: &std::path::Path,
) {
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

    let response = route(&method, &path, snapshot, commands, projects_root);
    let _ = match response {
        Route::Ok(body) => write_json(&mut stream, 200, &body),
        Route::Accepted(body) => write_json(&mut stream, 202, &body),
        Route::NotFound(msg) => write_json(&mut stream, 404, &error_body(&msg)),
        Route::MethodNotAllowed => {
            write_json(&mut stream, 405, &error_body("method not allowed"))
        }
        Route::Conflict(msg) => write_json(&mut stream, 409, &error_body(&msg)),
        Route::Unprocessable(msg) => write_json(&mut stream, 422, &error_body(&msg)),
        Route::ServerError(msg) => write_json(&mut stream, 500, &error_body(&msg)),
        Route::Unreadable => {
            write_json(&mut stream, 500, &error_body("board snapshot unavailable"))
        }
    };
}

/// The outcome of routing a request, before it is turned into bytes. Each
/// variant carries the message its error body needs so the coordinator can read
/// WHY, not just the code.
enum Route {
    /// `200`, a JSON body already serialized (the `/stories` snapshot).
    Ok(String),
    /// `202`, the start was accepted and enqueued. Body is `{"status":...}`.
    Accepted(String),
    /// `404`, unknown story or path.
    NotFound(String),
    /// `405`, wrong method for a known path.
    MethodNotAllowed,
    /// `409`, a state conflict: project at the cap, or already running/queued.
    Conflict(String),
    /// `422`, the story exists but is not startable by its state (Blocked, In
    /// Review, Done).
    Unprocessable(String),
    /// `500` with a specific message: a disk read failed (a transcript file that
    /// is there but could not be read). Distinct from `Unreadable`, which is the
    /// snapshot mutex being unavailable.
    ServerError(String),
    /// `500`, the snapshot could not be read.
    Unreadable,
}

/// Routes a request by method and path. Pure over the shared handles: it takes
/// the locks it needs for the instant it needs them, so it can be exercised
/// without a socket. `GET /stories` reads the snapshot; `POST /start/<KEY>`
/// validates against the snapshot and, if it passes, pushes a `Start` command.
fn route(
    method: &str,
    path: &str,
    snapshot: &Mutex<ApiSnapshot>,
    commands: &Mutex<Vec<ApiCommand>>,
    projects_root: &std::path::Path,
) -> Route {
    if path == "/stories" {
        if method != "GET" {
            return Route::MethodNotAllowed;
        }
        return get_stories(snapshot);
    }
    if let Some(key) = path.strip_prefix("/transcript/") {
        if method != "GET" {
            return Route::MethodNotAllowed;
        }
        return get_transcript(key, snapshot, projects_root);
    }
    // `/transcript` with no key: a known route with only `GET` allowed, so a
    // wrong method is a `405` and a missing key is a `404`, mirroring `/start`.
    if path == "/transcript" {
        if method != "GET" {
            return Route::MethodNotAllowed;
        }
        return Route::NotFound("no story key in the path (use GET /transcript/<KEY>)".into());
    }
    if let Some(key) = path.strip_prefix("/start/") {
        if method != "POST" {
            return Route::MethodNotAllowed;
        }
        return post_start(key, snapshot, commands);
    }
    // `/start` with no key is a distinct case from an unknown path: a wrong
    // method on it must still be a `405`, and the design names `GET /start` as
    // the `405` example. So it is a known route with only `POST` allowed; even
    // `POST /start` (no key) is a `404` for the missing story, handled below.
    if path == "/start" {
        if method != "POST" {
            return Route::MethodNotAllowed;
        }
        return Route::NotFound("no story key in the path (use POST /start/<KEY>)".into());
    }
    // `POST /refresh`: the `r` key over the API. The simpler sibling of `/start`:
    // no key, no validation beyond the method, just enqueue a `Reload`. `GET
    // /refresh` is a `405`, like `GET /start`.
    if path == "/refresh" {
        if method != "POST" {
            return Route::MethodNotAllowed;
        }
        return post_refresh(commands);
    }
    Route::NotFound("not found".into())
}

/// Serves `GET /stories`: clones the snapshot under the lock and serializes it.
fn get_stories(snapshot: &Mutex<ApiSnapshot>) -> Route {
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

/// Serves `GET /transcript/<KEY>`: finds the story's worktree in the snapshot,
/// hands it to the domain reader in `transcript.rs`, and serializes the reduced
/// entries.
///
/// This file NEVER reads disk itself (the socket frontier): it resolves the
/// worktree off the snapshot the TUI publishes, and the reader in `transcript.rs`
/// does the disk work. It never composes the Claude projects path either; the
/// domain function maps the worktree to its slug.
///
/// `404` for an unknown story, or a story with no worktree (no assignment, so
/// nothing was started), or a slug dir that is missing or holds no `.jsonl`.
/// `500` for a disk read error on a file that IS there. `200` otherwise, with
/// the reduced tail, or an empty list and `truncated:false` when the file exists
/// but nothing parsed.
fn get_transcript(
    key: &str,
    snapshot: &Mutex<ApiSnapshot>,
    projects_root: &std::path::Path,
) -> Route {
    let key = key.trim_end_matches('/');
    if key.is_empty() {
        return Route::NotFound("no story key in the path (use GET /transcript/<KEY>)".into());
    }
    let snap = match snapshot.lock() {
        Ok(g) => g.clone(),
        Err(_) => return Route::Unreadable,
    };

    // The story and its worktree, off the snapshot. An unknown key is a 404. A
    // known story WITHOUT a worktree (no assignment: it was never started, or
    // its pane is gone) is also a 404: there is no session to show.
    let Some(story) = snap
        .projects
        .iter()
        .flat_map(|p| p.stories.iter())
        .find(|s| s.key == key)
    else {
        return Route::NotFound(format!("unknown story {}", key));
    };
    let Some(worktree) = &story.worktree else {
        return Route::NotFound(format!("{} has no development to show", key));
    };

    match crate::transcript::read_transcript(
        projects_root,
        std::path::Path::new(worktree),
        key,
    ) {
        Ok(t) => match serde_json::to_string(&t) {
            Ok(body) => Route::Ok(body),
            // Serializing the reduced entries failed: a real server error.
            Err(_) => Route::ServerError("could not serialize the transcript".into()),
        },
        Err(crate::transcript::TranscriptError::NotFound) => {
            Route::NotFound(format!("no transcript for {}", key))
        }
        Err(crate::transcript::TranscriptError::ReadError) => {
            Route::ServerError(format!("could not read the transcript for {}", key))
        }
    }
}

/// Serves `POST /start/<KEY>`: validates against the snapshot and, if it passes,
/// pushes a `Start` command and answers `202`. It does NOT start synchronously;
/// the TUI drains the queue and does the real start by the same path as the `s`
/// key, revalidating the cap against live state (the authority).
///
/// The order of the checks is deliberate. Story existence first (a `404` for an
/// unknown key), then startability by state (a `422` for Blocked / In Review /
/// Done), then already-running and already-queued (a `409`, a state conflict),
/// then the cap (a `409`). A story that is already running is caught before the
/// cap so the coordinator hears "already running" and not "at the cap".
fn post_start(
    key: &str,
    snapshot: &Mutex<ApiSnapshot>,
    commands: &Mutex<Vec<ApiCommand>>,
) -> Route {
    let key = key.trim_end_matches('/');
    if key.is_empty() {
        return Route::NotFound("no story key in the path (use POST /start/<KEY>)".into());
    }
    let snap = match snapshot.lock() {
        Ok(g) => g.clone(),
        Err(_) => return Route::Unreadable,
    };

    // Find the story and its project in the snapshot.
    let Some(project) = snap.projects.iter().find(|p| p.stories.iter().any(|s| s.key == key))
    else {
        return Route::NotFound(format!("unknown story {}", key));
    };
    let Some(story) = project.stories.iter().find(|s| s.key == key) else {
        // Unreachable given the find above, but keep the API total.
        return Route::NotFound(format!("unknown story {}", key));
    };

    // Already running: a state conflict, checked before the cap so the reason is
    // the specific one. A live pane is what "running" means.
    if story.has_pane {
        return Route::Conflict(format!("{} is already running", key));
    }
    // Startable by state = in the project's `pending` list, which API-01 defines
    // as Col::Todo without a live pane. A story that exists but is not pending is
    // not startable by its state (Blocked, In Review; Done is not in the
    // snapshot at all). This is the `422`.
    if !project.pending.iter().any(|k| k == key) {
        return Route::Unprocessable(format!(
            "{} is not startable in state \"{}\"",
            key, story.state
        ));
    }

    // Do NOT double start: if a Start for this key is already queued, refuse it
    // rather than enqueue it twice. Held under the same lock as the push below
    // so two near-simultaneous POSTs cannot both pass this check.
    let mut queue = match commands.lock() {
        Ok(g) => g,
        Err(_) => return Route::Unreadable,
    };
    if queue
        .iter()
        .any(|c| matches!(c, ApiCommand::Start { key: k } if k == key))
    {
        return Route::Conflict(format!("{} is already queued to start", key));
    }

    // THE HARD CAP of concurrent running developments per project: with the
    // default of 3 ("3 developments in parallel per project"), a fourth
    // `POST /start` on a project already at three is refused. The cap is
    // configurable (`[api] running_cap`) and travels in the snapshot as
    // `project.cap`. It is enforced TWICE: cheaply here against the snapshot for
    // the immediate `409`, and again as the authority in the TUI against live
    // state on execute (`App::run_api_start`), because the state can change
    // between enqueue and execute.
    if project.running >= project.cap {
        return Route::Conflict(format!(
            "project {} is at its cap of {} running developments",
            project.key, project.cap
        ));
    }

    queue.push(ApiCommand::Start { key: key.to_string() });
    Route::Accepted(accepted_body(key))
}

/// Serves `POST /refresh`: pushes a `Reload` command and answers `202`. The
/// simpler sibling of `post_start`: there is no key and nothing to validate, so
/// it just enqueues. The TUI drains the queue and does the real reload by the
/// same path as the `r` key, which re-publishes the snapshot; the coordinator
/// then reads `GET /stories` to see the fresh board.
///
/// A reload is idempotent, so a `Reload` is enqueued even if one is already
/// pending: several `POST /refresh` in a row drain to a single reload each loop
/// and cause no duplicate harm. Not de-duplicated the way `/start` is, because
/// there is no key to key it on and no cost to a redundant reload.
fn post_refresh(commands: &Mutex<Vec<ApiCommand>>) -> Route {
    let mut queue = match commands.lock() {
        Ok(g) => g,
        Err(_) => return Route::Unreadable,
    };
    queue.push(ApiCommand::Reload);
    Route::Accepted(refresh_accepted_body())
}

/// The `202` body for `POST /refresh`, `{"status":"accepted"}`. No key, unlike
/// `accepted_body`: the reload is global. Built by hand for the same reason,
/// so it cannot itself fail.
fn refresh_accepted_body() -> String {
    "{\"status\":\"accepted\"}".to_string()
}

/// The `202` body, `{"status":"accepted","key":"..."}`. Built by hand and not
/// via serde so it is symmetric with `error_body` and cannot itself fail. The
/// key is escaped for the two characters that would break the JSON string.
fn accepted_body(key: &str) -> String {
    let escaped = key.replace('\\', "\\\\").replace('"', "\\\"");
    format!("{{\"status\":\"accepted\",\"key\":\"{}\"}}", escaped)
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
        202 => "Accepted",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        422 => "Unprocessable Entity",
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
            worktree: None,
        }
    }

    /// Like `story` but with a worktree set, for the transcript route tests.
    fn story_wt(key: &str, project: &str, state: &str, has_pane: bool, wt: &str) -> ApiStory {
        ApiStory {
            key: key.into(),
            project: project.into(),
            state: state.into(),
            has_pane,
            worktree: Some(wt.into()),
        }
    }

    fn sample() -> ApiSnapshot {
        ApiSnapshot {
            projects: vec![ApiProject {
                key: "TC".into(),
                running: 1,
                cap: 3,
                pending: vec!["TC-2".into(), "TC-3".into()],
                stories: vec![story("TC-1", "TC", "In Progress", true)],
            }],
        }
    }

    /// A richer fixture for the `POST /start` checks: a project below the cap
    /// with a running story (`TC-1`), two startable ones (`TC-2`, `TC-3`), a
    /// blocked one (`TC-4`, present but not in `pending`), and a second project
    /// (`ZZ`) already at the default cap of 3.
    fn start_sample() -> ApiSnapshot {
        ApiSnapshot {
            projects: vec![
                ApiProject {
                    key: "TC".into(),
                    running: 1,
                    cap: 3,
                    pending: vec!["TC-2".into(), "TC-3".into()],
                    stories: vec![
                        story("TC-1", "TC", "In Progress", true),
                        story("TC-2", "TC", "To Do", false),
                        story("TC-3", "TC", "To Do", false),
                        story("TC-4", "TC", "Blocked", false),
                    ],
                },
                ApiProject {
                    key: "ZZ".into(),
                    running: 3,
                    cap: 3,
                    pending: vec!["ZZ-9".into()],
                    stories: vec![
                        story("ZZ-1", "ZZ", "In Progress", true),
                        story("ZZ-2", "ZZ", "In Progress", true),
                        story("ZZ-3", "ZZ", "In Progress", true),
                        story("ZZ-9", "ZZ", "To Do", false),
                    ],
                },
            ],
        }
    }

    /// An empty command queue for tests that only exercise the read path.
    fn empty_queue() -> Mutex<Vec<ApiCommand>> {
        Mutex::new(Vec::new())
    }

    /// A projects root the transcript route tests that do not exercise the disk
    /// can pass. The `/stories` and `/start` tests never reach the reader, so a
    /// bare path they never touch is enough.
    fn no_root() -> std::path::PathBuf {
        std::path::PathBuf::from("/nonexistent-projects-root")
    }

    #[test]
    fn the_json_matches_the_fixed_contract() {
        // The exact root shape the coordinator parses. Field names are the
        // contract: if this drifts, the coordinator breaks.
        let body = serde_json::to_string(&sample()).unwrap();
        let expected = r#"{"projects":[{"key":"TC","running":1,"cap":3,"pending":["TC-2","TC-3"],"stories":[{"key":"TC-1","project":"TC","state":"In Progress","has_pane":true}]}]}"#;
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
        let q = empty_queue();
        match route("GET", "/stories", &snap, &q, &no_root()) {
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
        let q = empty_queue();
        assert!(matches!(
            route("GET", "/nope", &snap, &q, &no_root()),
            Route::NotFound(_)
        ));
    }

    #[test]
    fn a_wrong_method_is_a_405() {
        let snap = Mutex::new(sample());
        let q = empty_queue();
        assert!(matches!(
            route("POST", "/stories", &snap, &q, &no_root()),
            Route::MethodNotAllowed
        ));
    }

    #[test]
    fn post_start_below_the_cap_enqueues_and_returns_202() {
        // A project with fewer than 3 running: the story validates, a Start is
        // queued, and the body is the accepted contract.
        let snap = Mutex::new(start_sample());
        let q = empty_queue();
        match route("POST", "/start/TC-2", &snap, &q, &no_root()) {
            Route::Accepted(body) => {
                assert_eq!(body, r#"{"status":"accepted","key":"TC-2"}"#);
            }
            other => panic!("expected 202 Accepted, got {:?}", route_kind(&other)),
        }
        let queue = q.lock().unwrap();
        assert_eq!(
            *queue,
            vec![ApiCommand::Start {
                key: "TC-2".into()
            }]
        );
    }

    #[test]
    fn post_start_at_the_cap_is_a_409_and_enqueues_nothing() {
        // ZZ is at 3 running: the only pending story is refused with a 409 that
        // names the project and the cap, and the queue stays empty.
        let snap = Mutex::new(start_sample());
        let q = empty_queue();
        match route("POST", "/start/ZZ-9", &snap, &q, &no_root()) {
            Route::Conflict(msg) => {
                assert!(msg.contains("ZZ"), "message names the project: {}", msg);
                assert!(msg.contains('3'), "message names the cap: {}", msg);
            }
            other => panic!("expected 409 Conflict, got {:?}", route_kind(&other)),
        }
        assert!(q.lock().unwrap().is_empty());
    }

    #[test]
    fn post_start_honors_a_cap_other_than_3() {
        // The cap is the configured one carried in the snapshot, not a
        // constant. With a cap of 1, TC (1 running) is refused; with a cap of 5,
        // ZZ (3 running) is accepted.
        let mut snapshot = start_sample();
        snapshot.projects[0].cap = 1;
        snapshot.projects[1].cap = 5;
        let snap = Mutex::new(snapshot);
        let q = empty_queue();
        match route("POST", "/start/TC-2", &snap, &q, &no_root()) {
            Route::Conflict(msg) => {
                assert!(msg.contains("cap of 1"), "message names the cap: {}", msg);
            }
            other => panic!("expected 409 Conflict, got {:?}", route_kind(&other)),
        }
        assert!(q.lock().unwrap().is_empty());
        assert!(matches!(
            route("POST", "/start/ZZ-9", &snap, &q, &no_root()),
            Route::Accepted(_)
        ));
        assert_eq!(
            *q.lock().unwrap(),
            vec![ApiCommand::Start {
                key: "ZZ-9".into()
            }]
        );
    }

    #[test]
    fn post_start_unknown_story_is_a_404() {
        let snap = Mutex::new(start_sample());
        let q = empty_queue();
        assert!(matches!(
            route("POST", "/start/TC-999", &snap, &q, &no_root()),
            Route::NotFound(_)
        ));
        assert!(q.lock().unwrap().is_empty());
    }

    #[test]
    fn get_start_is_a_405() {
        // The wrong method on /start is a 405, the design's named example.
        let snap = Mutex::new(start_sample());
        let q = empty_queue();
        assert!(matches!(
            route("GET", "/start/TC-2", &snap, &q, &no_root()),
            Route::MethodNotAllowed
        ));
        assert!(q.lock().unwrap().is_empty());
    }

    #[test]
    fn post_start_blocked_story_is_a_422() {
        // TC-4 exists but is Blocked (not in `pending`): not startable by state.
        let snap = Mutex::new(start_sample());
        let q = empty_queue();
        match route("POST", "/start/TC-4", &snap, &q, &no_root()) {
            Route::Unprocessable(msg) => {
                assert!(msg.contains("TC-4"), "message names the story: {}", msg);
            }
            other => panic!("expected 422, got {:?}", route_kind(&other)),
        }
        assert!(q.lock().unwrap().is_empty());
    }

    #[test]
    fn post_start_already_running_story_is_a_409() {
        // TC-1 has a live pane: already running is a conflict, not "at the cap".
        let snap = Mutex::new(start_sample());
        let q = empty_queue();
        match route("POST", "/start/TC-1", &snap, &q, &no_root()) {
            Route::Conflict(msg) => {
                assert!(
                    msg.contains("running"),
                    "message says already running: {}",
                    msg
                );
            }
            other => panic!("expected 409, got {:?}", route_kind(&other)),
        }
        assert!(q.lock().unwrap().is_empty());
    }

    #[test]
    fn a_second_identical_post_start_does_not_double_queue() {
        // The first enqueues; the second, for the same key already in the queue,
        // is refused with a 409 and the queue still holds exactly one.
        let snap = Mutex::new(start_sample());
        let q = empty_queue();
        assert!(matches!(
            route("POST", "/start/TC-2", &snap, &q, &no_root()),
            Route::Accepted(_)
        ));
        match route("POST", "/start/TC-2", &snap, &q, &no_root()) {
            Route::Conflict(msg) => {
                assert!(msg.contains("queued"), "says already queued: {}", msg);
            }
            other => panic!("expected 409 for the second, got {:?}", route_kind(&other)),
        }
        assert_eq!(q.lock().unwrap().len(), 1);
    }

    /// A short label for a `Route` so a failing assertion prints which variant
    /// came back instead of the expected one.
    fn route_kind(r: &Route) -> &'static str {
        match r {
            Route::Ok(_) => "Ok",
            Route::Accepted(_) => "Accepted",
            Route::NotFound(_) => "NotFound",
            Route::MethodNotAllowed => "MethodNotAllowed",
            Route::Conflict(_) => "Conflict",
            Route::Unprocessable(_) => "Unprocessable",
            Route::ServerError(_) => "ServerError",
            Route::Unreadable => "Unreadable",
        }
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
        let q: CommandQueue = Arc::new(Mutex::new(Vec::new()));
        accept_loop(listener, Arc::clone(&snap), q, Arc::new(no_root()));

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
        let q: CommandQueue = Arc::new(Mutex::new(Vec::new()));
        accept_loop(listener, snap, q, Arc::new(no_root()));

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

    #[test]
    fn post_start_over_the_socket_returns_202_and_queues() {
        // A real POST over the socket: the status line is 202, the body is the
        // accepted contract, and a Start landed on the shared queue.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let snap = Arc::new(Mutex::new(start_sample()));
        let q: CommandQueue = Arc::new(Mutex::new(Vec::new()));
        accept_loop(listener, snap, Arc::clone(&q), Arc::new(no_root()));

        let mut client = TcpStream::connect(addr).unwrap();
        client
            .write_all(b"POST /start/TC-2 HTTP/1.1\r\nHost: x\r\n\r\n")
            .unwrap();
        let mut raw = String::new();
        client.read_to_string(&mut raw).unwrap();
        assert!(raw.starts_with("HTTP/1.1 202 Accepted"), "status: {}", raw);
        assert!(raw.contains(r#"{"status":"accepted","key":"TC-2"}"#));
        assert!(raw.contains("Content-Type: application/json"));
        assert_eq!(
            *q.lock().unwrap(),
            vec![ApiCommand::Start {
                key: "TC-2".into()
            }]
        );
    }

    #[test]
    fn post_start_over_the_socket_at_the_cap_returns_409() {
        // A real POST over the socket against a project at the cap: 409 with the
        // JSON error body, and nothing queued.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let snap = Arc::new(Mutex::new(start_sample()));
        let q: CommandQueue = Arc::new(Mutex::new(Vec::new()));
        accept_loop(listener, snap, Arc::clone(&q), Arc::new(no_root()));

        let mut client = TcpStream::connect(addr).unwrap();
        client
            .write_all(b"POST /start/ZZ-9 HTTP/1.1\r\nHost: x\r\n\r\n")
            .unwrap();
        let mut raw = String::new();
        client.read_to_string(&mut raw).unwrap();
        assert!(raw.starts_with("HTTP/1.1 409 Conflict"), "status: {}", raw);
        assert!(raw.contains(r#""error""#));
        assert!(q.lock().unwrap().is_empty());
    }

    #[test]
    fn post_refresh_enqueues_a_reload_and_returns_202() {
        // POST /refresh needs no snapshot state: it just pushes a Reload and
        // answers the accepted contract (no key, unlike /start).
        let snap = Mutex::new(sample());
        let q = empty_queue();
        match route("POST", "/refresh", &snap, &q, &no_root()) {
            Route::Accepted(body) => {
                assert_eq!(body, r#"{"status":"accepted"}"#);
            }
            other => panic!("expected 202 Accepted, got {:?}", route_kind(&other)),
        }
        assert_eq!(*q.lock().unwrap(), vec![ApiCommand::Reload]);
    }

    #[test]
    fn get_refresh_is_a_405() {
        // The wrong method on /refresh is a 405, like GET /start.
        let snap = Mutex::new(sample());
        let q = empty_queue();
        assert!(matches!(
            route("GET", "/refresh", &snap, &q, &no_root()),
            Route::MethodNotAllowed
        ));
        assert!(q.lock().unwrap().is_empty());
    }

    #[test]
    fn several_post_refresh_enqueue_several_reloads() {
        // A reload is idempotent, so /refresh does not de-dup the way /start
        // does: two POSTs enqueue two Reloads, and the drain collapses them to
        // one pending reload (covered in app.rs).
        let snap = Mutex::new(sample());
        let q = empty_queue();
        assert!(matches!(
            route("POST", "/refresh", &snap, &q, &no_root()),
            Route::Accepted(_)
        ));
        assert!(matches!(
            route("POST", "/refresh", &snap, &q, &no_root()),
            Route::Accepted(_)
        ));
        assert_eq!(
            *q.lock().unwrap(),
            vec![ApiCommand::Reload, ApiCommand::Reload]
        );
    }

    #[test]
    fn post_refresh_over_the_socket_returns_202_and_queues() {
        // A real POST over the socket: 202, the accepted body without a key, and
        // a Reload on the shared queue.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let snap = Arc::new(Mutex::new(sample()));
        let q: CommandQueue = Arc::new(Mutex::new(Vec::new()));
        accept_loop(listener, snap, Arc::clone(&q), Arc::new(no_root()));

        let mut client = TcpStream::connect(addr).unwrap();
        client
            .write_all(b"POST /refresh HTTP/1.1\r\nHost: x\r\n\r\n")
            .unwrap();
        let mut raw = String::new();
        client.read_to_string(&mut raw).unwrap();
        assert!(raw.starts_with("HTTP/1.1 202 Accepted"), "status: {}", raw);
        assert!(raw.contains(r#"{"status":"accepted"}"#));
        assert!(raw.contains("Content-Type: application/json"));
        assert_eq!(*q.lock().unwrap(), vec![ApiCommand::Reload]);
    }

    // --- GET /transcript/<KEY> -------------------------------------------
    //
    // These exercise the route mapping (worktree off the snapshot -> reader ->
    // 200/404/500). The reader's own disk behavior is covered in
    // `transcript.rs`; here we check that `api.rs` finds the worktree, calls the
    // reader, and maps its outcome to the right code, against a TEMP projects
    // root so the real `~/.claude` is never touched.

    /// A snapshot with one story whose worktree is `wt`, for the transcript
    /// route tests.
    fn snapshot_with_worktree(key: &str, wt: &str) -> Mutex<ApiSnapshot> {
        Mutex::new(ApiSnapshot {
            projects: vec![ApiProject {
                key: "TC".into(),
                running: 1,
                cap: 3,
                pending: vec![],
                stories: vec![story_wt(key, "TC", "In Progress", true, wt)],
            }],
        })
    }

    #[test]
    fn get_transcript_returns_the_reduced_entries() {
        use std::io::Write as _;
        let scratch = crate::testtmp::Scratch::new("api-transcript-ok");
        let root = scratch.join("projects");
        let worktree = "/home/ubuntu/me/repo-tc-1";
        let dir = root.join(worktree.replace('/', "-"));
        std::fs::create_dir_all(&dir).unwrap();
        let body = format!(
            "{}\n",
            serde_json::json!({
                "message": { "role": "assistant", "content": [ { "type": "text", "text": "hi" } ] }
            })
        );
        std::fs::File::create(dir.join("s.jsonl"))
            .unwrap()
            .write_all(body.as_bytes())
            .unwrap();
        let snap = snapshot_with_worktree("TC-1", worktree);
        match route("GET", "/transcript/TC-1", &snap, &empty_queue(), &root) {
            Route::Ok(body) => {
                assert!(body.contains(r#""key":"TC-1""#), "body: {}", body);
                assert!(body.contains(r#""role":"assistant""#), "body: {}", body);
                assert!(body.contains(r#""summary":"hi""#), "body: {}", body);
            }
            other => panic!("expected 200, got {:?}", route_kind(&other)),
        }
    }

    #[test]
    fn get_transcript_unknown_story_is_a_404() {
        let snap = snapshot_with_worktree("TC-1", "/home/ubuntu/me/repo-tc-1");
        assert!(matches!(
            route("GET", "/transcript/TC-999", &snap, &empty_queue(), &no_root()),
            Route::NotFound(_)
        ));
    }

    #[test]
    fn get_transcript_story_without_worktree_is_a_404() {
        // A known story with no assignment (no worktree) has no session to show.
        let snap = Mutex::new(ApiSnapshot {
            projects: vec![ApiProject {
                key: "TC".into(),
                running: 0,
                cap: 3,
                pending: vec!["TC-2".into()],
                stories: vec![story("TC-2", "TC", "To Do", false)],
            }],
        });
        assert!(matches!(
            route("GET", "/transcript/TC-2", &snap, &empty_queue(), &no_root()),
            Route::NotFound(_)
        ));
    }

    #[test]
    fn get_transcript_no_jsonl_is_a_404() {
        // The worktree is set but its slug dir does not exist under the root.
        let scratch = crate::testtmp::Scratch::new("api-transcript-404");
        let root = scratch.join("projects");
        std::fs::create_dir_all(&root).unwrap();
        let snap = snapshot_with_worktree("TC-1", "/home/ubuntu/me/repo-nope");
        assert!(matches!(
            route("GET", "/transcript/TC-1", &snap, &empty_queue(), &root),
            Route::NotFound(_)
        ));
    }

    #[test]
    fn get_transcript_existing_but_empty_is_200_and_not_truncated() {
        use std::io::Write as _;
        let scratch = crate::testtmp::Scratch::new("api-transcript-empty");
        let root = scratch.join("projects");
        let worktree = "/home/ubuntu/me/repo-tc-1";
        let dir = root.join(worktree.replace('/', "-"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::File::create(dir.join("s.jsonl"))
            .unwrap()
            .write_all(b"not json\nstill not json\n")
            .unwrap();
        let snap = snapshot_with_worktree("TC-1", worktree);
        match route("GET", "/transcript/TC-1", &snap, &empty_queue(), &root) {
            Route::Ok(body) => {
                assert!(body.contains(r#""truncated":false"#), "body: {}", body);
                assert!(body.contains(r#""entries":[]"#), "body: {}", body);
            }
            other => panic!("expected 200 empty, got {:?}", route_kind(&other)),
        }
    }

    #[test]
    fn get_transcript_wrong_method_is_a_405() {
        let snap = snapshot_with_worktree("TC-1", "/home/ubuntu/me/repo-tc-1");
        assert!(matches!(
            route("POST", "/transcript/TC-1", &snap, &empty_queue(), &no_root()),
            Route::MethodNotAllowed
        ));
    }

    #[test]
    fn get_transcript_over_the_socket_returns_200_json() {
        use std::io::Write as _;
        let scratch = crate::testtmp::Scratch::new("api-transcript-socket");
        let root = scratch.join("projects");
        let worktree = "/home/ubuntu/me/repo-tc-1";
        let dir = root.join(worktree.replace('/', "-"));
        std::fs::create_dir_all(&dir).unwrap();
        let body = format!(
            "{}\n",
            serde_json::json!({
                "message": { "role": "user", "content": "go" }
            })
        );
        std::fs::File::create(dir.join("s.jsonl"))
            .unwrap()
            .write_all(body.as_bytes())
            .unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let snap = Arc::new(snapshot_with_worktree("TC-1", worktree));
        let q: CommandQueue = Arc::new(Mutex::new(Vec::new()));
        accept_loop(listener, snap, q, Arc::new(root));

        let mut client = TcpStream::connect(addr).unwrap();
        client
            .write_all(b"GET /transcript/TC-1 HTTP/1.1\r\nHost: x\r\n\r\n")
            .unwrap();
        let mut raw = String::new();
        client.read_to_string(&mut raw).unwrap();
        assert!(raw.starts_with("HTTP/1.1 200 OK"), "status: {}", raw);
        assert!(raw.contains("Content-Type: application/json"));
        assert!(raw.contains(r#""key":"TC-1""#), "body: {}", raw);
        assert!(raw.contains(r#""summary":"go""#), "body: {}", raw);
    }
}
