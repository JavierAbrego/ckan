//! Reading the RECENT transcript of a story's Claude Code session.
//!
//! DOMAIN, NOT SOCKET: this module reads disk and reduces the raw Claude Code
//! events to `{role, summary}` entries. `api.rs` never reads disk; it calls
//! `read_transcript` with a worktree path and a projects root, and serializes
//! the outcome to 200/404/500 JSON. Keeping the disk read here is the same
//! frontier `api.rs` documents for the socket: one file per concern.
//!
//! HOW THE PATH IS FOUND: Claude Code stores conversations under
//! `~/.claude/projects/<slug>/<session-uuid>.jsonl`, where `<slug>` is the
//! session cwd with `/` replaced by `-`. A started story runs `claude` in its
//! worktree, so the worktree absolute path, slashed to dashes, is the slug. The
//! projects root arrives as a PARAMETER (`~/.claude/projects` for the real
//! caller, a temp dir for tests) so the reader never hard-codes `$HOME` in a way
//! a test cannot override.
//!
//! HOW MUCH IS READ: never the whole file. A live session's `.jsonl` was seen at
//! 37MB, so dumping it is out. The reader seeks to the end, reads back a bounded
//! block (`TAIL_BYTES`), splits it into lines, drops the first (possibly cut)
//! one, and keeps the last `MAX_ENTRIES` that parse. `truncated` is `true` when
//! the tail was cut, so the coordinator reads it as the tail and not the start.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// How many bytes of the file tail to read. A live `.jsonl` can be tens of MB;
/// only the last block is ever touched. 64KB comfortably holds the last ~50
/// entries of a real conversation and keeps the response small. Adjustable.
const TAIL_BYTES: u64 = 64 * 1024;

/// The most entries returned. The coordinator wants the recent tail, not the
/// whole history. 50 is enough to see where a development is; adjustable.
const MAX_ENTRIES: usize = 50;

/// The longest a single entry summary may be, in chars. A tool call or a long
/// message must not blow up the response; the summary is capped and marked with
/// an ellipsis when cut. Chars, not bytes, so a multibyte body is never split
/// mid-character.
const MAX_SUMMARY_CHARS: usize = 300;

/// One reduced transcript entry, the wire shape the coordinator reads.
///
/// NOT the raw Claude Code event: the coordinator has no reason to understand
/// that. `role` is `user`/`assistant`; `summary` is the message text, or the
/// tool name for a tool call, capped to `MAX_SUMMARY_CHARS`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Entry {
    pub role: String,
    pub summary: String,
}

/// The reduced transcript of a story, the `200` body shape.
///
/// `truncated` is `true` when the returned entries are the tail of a larger
/// file (more bytes than were read, or more entries than `MAX_ENTRIES`), and
/// `false` when the whole small file fit. An existing file that yields zero
/// parseable entries is `truncated:false` with an empty `entries`, so the
/// coordinator tells "started but nothing yet" (200 empty) from "not started"
/// (404).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Transcript {
    pub key: String,
    pub truncated: bool,
    pub entries: Vec<Entry>,
}

/// Why a transcript could not be produced, so `api.rs` maps each to its code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TranscriptError {
    /// No session on disk: the slug dir is missing, or holds no `.jsonl`. A
    /// `404`: there is nothing to show because nothing was started (or its
    /// worktree is gone).
    NotFound,
    /// The file is there but could not be read (permissions, an I/O failure). A
    /// `500`: a real error, not an absence.
    ReadError,
}

/// Resolves `~/.claude/projects` from `$HOME`, the real caller's projects root.
///
/// Taken from `$HOME` and returned by VALUE so the reader itself never reads the
/// environment: the reader takes the root as a parameter, which is what lets a
/// test point it at a temp dir without touching the real `~/.claude`. With no
/// `HOME` the path stays relative rather than inventing a `/root`, matching
/// `orchestrator::jenkins_skill_path`.
pub fn claude_projects_root() -> PathBuf {
    match std::env::var("HOME") {
        Ok(h) if !h.is_empty() => Path::new(&h).join(".claude").join("projects"),
        _ => PathBuf::from(".claude").join("projects"),
    }
}

/// The Claude Code slug of a worktree: its absolute path with `/` turned to `-`.
///
/// This is NOT the ckan worktree slug (`worktree::slug_for_key` is about the
/// worktree directory name); it is the mapping Claude Code uses to name the
/// projects subdir for a cwd. Written here, in the domain function, exactly as
/// the transcript decision requires: `api.rs` does not build it.
fn slug_for_worktree(worktree: &Path) -> String {
    worktree.to_string_lossy().replace('/', "-")
}

/// Reads the recent transcript of the session that ran in `worktree`.
///
/// `projects_root` is `~/.claude/projects` for the real caller and a temp dir
/// for tests. It maps the worktree to its slug, finds the newest `.jsonl` in
/// `projects_root/<slug>/` by mtime, reads only the tail, reduces each line to
/// `{role, summary}`, and returns at most `MAX_ENTRIES`.
///
/// `Err(NotFound)` when the slug dir is missing or has no `.jsonl` (a `404`);
/// `Err(ReadError)` when a file that IS there cannot be read (a `500`);
/// `Ok(Transcript)` otherwise, possibly with empty `entries` and
/// `truncated:false` when the file exists but nothing parsed.
pub fn read_transcript(
    projects_root: &Path,
    worktree: &Path,
    key: &str,
) -> Result<Transcript, TranscriptError> {
    let slug = slug_for_worktree(worktree);
    let dir = projects_root.join(&slug);

    // The newest `.jsonl` by mtime, or NotFound if the dir is gone or empty of
    // them. A dir that cannot be listed for a real reason (not just absence) is
    // a read error, so a permissions problem is a 500, not a false 404.
    let file = match newest_jsonl(&dir) {
        Ok(Some(p)) => p,
        Ok(None) => return Err(TranscriptError::NotFound),
        Err(FindError::Missing) => return Err(TranscriptError::NotFound),
        Err(FindError::Io) => return Err(TranscriptError::ReadError),
    };

    let (tail, cut) = read_tail(&file)?;
    let (entries, more) = reduce_tail(&tail);
    // `truncated` when the byte tail was cut OR more than MAX_ENTRIES parsed:
    // either way the returned entries are not the whole story. But with NO
    // entries there is no tail to signal: a file that exists yet yields nothing
    // parseable is "started, nothing yet", which the coordinator must tell from
    // "not started" (a 404). So an empty result is never truncated, even when the
    // byte tail was cut on a large but unparseable file.
    let truncated = !entries.is_empty() && (cut || more);
    Ok(Transcript {
        key: key.to_string(),
        truncated,
        entries,
    })
}

/// Why finding the newest `.jsonl` failed, split from "found none" so a missing
/// dir (a 404) is not confused with a dir that could not be read (a 500).
enum FindError {
    /// The slug dir does not exist. Not an error: no session was started here.
    Missing,
    /// The dir is there but could not be listed (permissions, I/O).
    Io,
}

/// The newest `.jsonl` in `dir` by mtime, or `Ok(None)` if the dir exists but
/// holds none. `Err(Missing)` if the dir is absent; `Err(Io)` if it is there
/// but unreadable.
///
/// A slug dir can hold several sessions; the one with the greatest mtime is the
/// live or the last session, which is the one whose progress the coordinator
/// wants. An entry whose metadata cannot be read is skipped, not fatal: one bad
/// dirent must not hide a good `.jsonl` next to it.
fn newest_jsonl(dir: &Path) -> Result<Option<PathBuf>, FindError> {
    let reader = match std::fs::read_dir(dir) {
        Ok(r) => r,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(FindError::Missing),
        Err(_) => return Err(FindError::Io),
    };
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    for entry in reader {
        let Ok(entry) = entry else {
            // A single unreadable dirent is skipped; the rest still count.
            continue;
        };
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let Ok(mtime) = meta.modified() else {
            continue;
        };
        match &best {
            Some((best_mtime, _)) if *best_mtime >= mtime => {}
            _ => best = Some((mtime, path)),
        }
    }
    Ok(best.map(|(_, p)| p))
}

/// Reads up to the last `TAIL_BYTES` of a file, returning the bytes and whether
/// the file was bigger than what was read (the tail was cut).
///
/// Seeks to the end, backs up a bounded block, and reads it: a 37MB file yields
/// at most `TAIL_BYTES`. A file smaller than the block is read whole and `cut`
/// is `false`. Any I/O failure is a `ReadError` (a `500`): the file is there,
/// something went wrong reading it.
fn read_tail(path: &Path) -> Result<(Vec<u8>, bool), TranscriptError> {
    let mut file = File::open(path).map_err(|_| TranscriptError::ReadError)?;
    let len = file
        .metadata()
        .map_err(|_| TranscriptError::ReadError)?
        .len();
    let (start, cut) = if len > TAIL_BYTES {
        (len - TAIL_BYTES, true)
    } else {
        (0, false)
    };
    file.seek(SeekFrom::Start(start))
        .map_err(|_| TranscriptError::ReadError)?;
    let mut buf = Vec::with_capacity((len - start) as usize);
    file.read_to_end(&mut buf)
        .map_err(|_| TranscriptError::ReadError)?;
    Ok((buf, cut))
}

/// Reduces a byte tail to the last `MAX_ENTRIES` entries, and whether more than
/// that parsed (so the caller can mark `truncated`).
///
/// The tail is the bytes `read_tail` returned: the whole file when it fit, or
/// only the last `TAIL_BYTES` when it was cut. There is no separate whole-file
/// path; this function always sees exactly those bytes. It splits them into
/// lines and reduces each by PARSE-OR-SKIP: a line that parses as one JSON event
/// is reduced and kept, a line that does not is skipped, not fatal. That single
/// rule covers the partial FIRST line of a cut tail (a partial JSON line does
/// not parse, so it is skipped like any corrupt one) with no special-casing, and
/// costs nothing when the whole file fit (a real complete first line parses and
/// is kept). The last `MAX_ENTRIES` reduced entries are kept, in order.
fn reduce_tail(tail: &[u8]) -> (Vec<Entry>, bool) {
    // Lossy so an invalid UTF-8 byte in the cut first line cannot abort the
    // whole tail; that line will fail to parse and be skipped anyway.
    let text = String::from_utf8_lossy(tail);
    let mut entries: Vec<Entry> = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        // A line that does not parse as one JSON event is skipped: the cut first
        // line of a byte tail, or a genuinely corrupt/partial line. Not fatal.
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if let Some(entry) = reduce_event(&value) {
            entries.push(entry);
        }
    }
    // Keep only the last MAX_ENTRIES; `more` is true when we dropped some, which
    // is one of the two reasons a response is `truncated`.
    let more = entries.len() > MAX_ENTRIES;
    if more {
        let drop = entries.len() - MAX_ENTRIES;
        entries.drain(0..drop);
    }
    (entries, more)
}

/// Reduces one raw Claude Code event to a `{role, summary}` entry, or `None`
/// when the event carries no user/assistant message (a summary line, a system
/// event, a shape we do not recognize).
///
/// The Claude Code `.jsonl` wraps the message under a `message` object with a
/// `role` and a `content`. `content` is either a plain string or an array of
/// blocks; a `text` block is message text, a `tool_use` block is a tool call
/// whose name is the summary. We take the first meaningful block: a call shows
/// as its tool name, a message as its (capped) text.
fn reduce_event(value: &serde_json::Value) -> Option<Entry> {
    let message = value.get("message")?;
    let role = message.get("role").and_then(|r| r.as_str())?;
    // Only user/assistant turns are transcript entries; anything else is not a
    // message the coordinator reads as progress.
    if role != "user" && role != "assistant" {
        return None;
    }
    let summary = summarize_content(message.get("content")?)?;
    Some(Entry {
        role: role.to_string(),
        summary: cap(&summary),
    })
}

/// Turns a message `content` into a short summary, or `None` when it holds
/// nothing worth showing.
///
/// A string content is the text itself. An array content is scanned for the
/// first block that yields a summary: a `text` block gives its text, a
/// `tool_use` block gives its tool name (as `tool: <name>`) so a call reads as
/// a call and not as empty. A `tool_result` (the user side of a call) is shown
/// as `tool result` so the turn is not dropped silently.
fn summarize_content(content: &serde_json::Value) -> Option<String> {
    if let Some(text) = content.as_str() {
        let text = text.trim();
        if text.is_empty() {
            return None;
        }
        return Some(text.to_string());
    }
    let blocks = content.as_array()?;
    for block in blocks {
        let kind = block.get("type").and_then(|t| t.as_str());
        match kind {
            Some("text") => {
                if let Some(t) = block.get("text").and_then(|t| t.as_str()) {
                    let t = t.trim();
                    if !t.is_empty() {
                        return Some(t.to_string());
                    }
                }
            }
            Some("tool_use") => {
                let name = block
                    .get("name")
                    .and_then(|n| n.as_str())
                    .unwrap_or("unknown");
                return Some(format!("tool: {}", name));
            }
            Some("tool_result") => {
                return Some("tool result".to_string());
            }
            _ => {}
        }
    }
    None
}

/// Caps a summary to `MAX_SUMMARY_CHARS`, appending an ellipsis when cut. By
/// chars, not bytes, so a multibyte body is never split mid-character. Newlines
/// are flattened to spaces so one entry stays one line in the response.
fn cap(s: &str) -> String {
    let flat: String = s
        .chars()
        .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
        .collect();
    if flat.chars().count() <= MAX_SUMMARY_CHARS {
        return flat;
    }
    let kept: String = flat.chars().take(MAX_SUMMARY_CHARS).collect();
    format!("{}...", kept)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testtmp::Scratch;
    use std::io::Write;

    /// Writes a slug dir under a temp projects root and a `.jsonl` in it,
    /// returning the projects root and the worktree whose slug is that dir.
    ///
    /// The worktree is a fixed absolute path; its slug is that path with `/`
    /// turned to `-`, which is the dir the file lands in. Tests point the reader
    /// at this temp root so the real `~/.claude` is never touched.
    fn fixture(scratch: &Scratch, worktree: &str, file: &str, body: &str) -> (PathBuf, PathBuf) {
        let root = scratch.join("projects");
        let slug = worktree.replace('/', "-");
        let dir = root.join(&slug);
        std::fs::create_dir_all(&dir).unwrap();
        let mut f = std::fs::File::create(dir.join(file)).unwrap();
        f.write_all(body.as_bytes()).unwrap();
        (root, PathBuf::from(worktree))
    }

    fn event(role: &str, text: &str) -> String {
        serde_json::json!({
            "type": "assistant",
            "message": { "role": role, "content": [ { "type": "text", "text": text } ] }
        })
        .to_string()
    }

    fn tool_event(role: &str, name: &str) -> String {
        serde_json::json!({
            "message": { "role": role, "content": [ { "type": "tool_use", "name": name } ] }
        })
        .to_string()
    }

    #[test]
    fn reduces_a_small_file_to_role_and_summary() {
        let scratch = Scratch::new("transcript-small");
        let body = format!(
            "{}\n{}\n",
            event("user", "please build the thing"),
            event("assistant", "on it")
        );
        let (root, worktree) = fixture(&scratch, "/home/ubuntu/me/repo-tc-1", "s1.jsonl", &body);
        let t = read_transcript(&root, &worktree, "TC-1").unwrap();
        assert_eq!(t.key, "TC-1");
        assert_eq!(t.entries.len(), 2);
        assert_eq!(t.entries[0].role, "user");
        assert_eq!(t.entries[0].summary, "please build the thing");
        assert_eq!(t.entries[1].role, "assistant");
        assert_eq!(t.entries[1].summary, "on it");
        // The whole small file fit: not the tail.
        assert!(!t.truncated);
    }

    #[test]
    fn a_tool_call_summarizes_to_its_name() {
        let scratch = Scratch::new("transcript-tool");
        let body = format!("{}\n", tool_event("assistant", "Bash"));
        let (root, worktree) = fixture(&scratch, "/home/ubuntu/me/repo-tc-2", "s.jsonl", &body);
        let t = read_transcript(&root, &worktree, "TC-2").unwrap();
        assert_eq!(t.entries.len(), 1);
        assert_eq!(t.entries[0].summary, "tool: Bash");
    }

    #[test]
    fn a_huge_file_yields_a_bounded_response() {
        // Many more lines than MAX_ENTRIES, each padded so the file is well over
        // the tail block. The response must hold at most MAX_ENTRIES and be
        // marked truncated. This is the "do not dump 37MB" guarantee.
        let scratch = Scratch::new("transcript-huge");
        let padding = "x".repeat(500);
        let mut body = String::new();
        for i in 0..5000 {
            body.push_str(&event("assistant", &format!("line {} {}", i, padding)));
            body.push('\n');
        }
        assert!(body.len() as u64 > TAIL_BYTES, "fixture must exceed the tail");
        let (root, worktree) = fixture(&scratch, "/home/ubuntu/me/repo-tc-3", "big.jsonl", &body);
        let t = read_transcript(&root, &worktree, "TC-3").unwrap();
        assert!(t.entries.len() <= MAX_ENTRIES, "bounded to MAX_ENTRIES");
        assert!(t.truncated, "the tail was cut");
        // The response itself is small: each summary is capped.
        let serialized = serde_json::to_string(&t).unwrap();
        assert!(
            serialized.len() < 64 * 1024,
            "response stays small: {} bytes",
            serialized.len()
        );
        // The last entry is the last line of the file, so it IS the tail.
        assert!(t.entries.last().unwrap().summary.starts_with("line 4999"));
    }

    #[test]
    fn the_newest_jsonl_by_mtime_wins() {
        let scratch = Scratch::new("transcript-mtime");
        let (root, worktree) = fixture(
            &scratch,
            "/home/ubuntu/me/repo-tc-4",
            "old.jsonl",
            &format!("{}\n", event("assistant", "from the old session")),
        );
        // A second, newer file in the same slug dir.
        let slug = "/home/ubuntu/me/repo-tc-4".replace('/', "-");
        let dir = root.join(&slug);
        // Sleep-free: set mtimes explicitly so the test is not timing-dependent.
        let older = std::fs::File::open(dir.join("old.jsonl")).unwrap();
        let mut newf = std::fs::File::create(dir.join("new.jsonl")).unwrap();
        newf.write_all(format!("{}\n", event("assistant", "from the new session")).as_bytes())
            .unwrap();
        drop(newf);
        // Force old older than new by a wide margin.
        let base = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
        older
            .set_times(
                std::fs::FileTimes::new()
                    .set_accessed(base)
                    .set_modified(base),
            )
            .unwrap();
        let newer = std::fs::File::open(dir.join("new.jsonl")).unwrap();
        newer
            .set_times(
                std::fs::FileTimes::new()
                    .set_accessed(base + std::time::Duration::from_secs(10))
                    .set_modified(base + std::time::Duration::from_secs(10)),
            )
            .unwrap();
        let t = read_transcript(&root, &worktree, "TC-4").unwrap();
        assert_eq!(t.entries.len(), 1);
        assert_eq!(t.entries[0].summary, "from the new session");
    }

    #[test]
    fn a_corrupt_or_partial_first_line_is_skipped_not_fatal() {
        let scratch = Scratch::new("transcript-corrupt");
        // A partial/garbage first line, then two good ones.
        let body = format!(
            "{{ this is not valid json\n{}\n{}\n",
            event("user", "the real first turn"),
            event("assistant", "the real reply")
        );
        let (root, worktree) = fixture(&scratch, "/home/ubuntu/me/repo-tc-5", "s.jsonl", &body);
        let t = read_transcript(&root, &worktree, "TC-5").unwrap();
        assert_eq!(t.entries.len(), 2, "the bad line was skipped, the rest stay");
        assert_eq!(t.entries[0].summary, "the real first turn");
    }

    #[test]
    fn no_jsonl_in_the_dir_is_not_found() {
        let scratch = Scratch::new("transcript-none");
        let root = scratch.join("projects");
        let slug = "/home/ubuntu/me/repo-tc-6".replace('/', "-");
        std::fs::create_dir_all(root.join(&slug)).unwrap();
        // Dir exists, but holds no .jsonl (a stray file).
        std::fs::write(root.join(&slug).join("notes.txt"), b"nope").unwrap();
        let err = read_transcript(&root, &PathBuf::from("/home/ubuntu/me/repo-tc-6"), "TC-6")
            .unwrap_err();
        assert_eq!(err, TranscriptError::NotFound);
    }

    #[test]
    fn a_missing_slug_dir_is_not_found() {
        let scratch = Scratch::new("transcript-missing");
        let root = scratch.join("projects");
        std::fs::create_dir_all(&root).unwrap();
        let err = read_transcript(&root, &PathBuf::from("/home/ubuntu/me/repo-nope"), "TC-9")
            .unwrap_err();
        assert_eq!(err, TranscriptError::NotFound);
    }

    #[test]
    fn a_file_with_zero_parseable_entries_is_ok_and_empty() {
        // The file EXISTS (there is a session) but nothing parses: 200 with an
        // empty list and truncated:false, so the coordinator tells "started but
        // nothing yet" from "not started" (404).
        let scratch = Scratch::new("transcript-empty");
        let body = "not json at all\nstill not json\n";
        let (root, worktree) = fixture(&scratch, "/home/ubuntu/me/repo-tc-7", "s.jsonl", body);
        let t = read_transcript(&root, &worktree, "TC-7").unwrap();
        assert!(t.entries.is_empty());
        assert!(!t.truncated, "existing-but-empty is not the tail");
        assert_eq!(t.key, "TC-7");
    }

    #[test]
    fn a_large_file_with_zero_parseable_entries_is_not_truncated() {
        // The byte tail WAS cut (the file is bigger than the tail window), but
        // nothing parsed, so there is no tail to signal: truncated must be false,
        // not true. Without the empty-guard this returned truncated:true, which
        // would tell the coordinator "there is more" when there is nothing.
        let scratch = Scratch::new("transcript-big-empty");
        // Well over the 64KB tail window, none of it valid JSON.
        let body = "x".repeat(200 * 1024);
        let (root, worktree) =
            fixture(&scratch, "/home/ubuntu/me/repo-tc-9", "s.jsonl", &body);
        let t = read_transcript(&root, &worktree, "TC-9").unwrap();
        assert!(t.entries.is_empty(), "nothing parses");
        assert!(
            !t.truncated,
            "an empty result is never truncated, even when the byte tail was cut"
        );
    }

    #[test]
    fn a_long_summary_is_capped() {
        let scratch = Scratch::new("transcript-cap");
        let long = "a".repeat(1000);
        let body = format!("{}\n", event("assistant", &long));
        let (root, worktree) = fixture(&scratch, "/home/ubuntu/me/repo-tc-8", "s.jsonl", &body);
        let t = read_transcript(&root, &worktree, "TC-8").unwrap();
        let s = &t.entries[0].summary;
        assert!(s.chars().count() <= MAX_SUMMARY_CHARS + 3, "capped with ellipsis");
        assert!(s.ends_with("..."));
    }

    #[test]
    fn the_slug_maps_slashes_to_dashes() {
        assert_eq!(
            slug_for_worktree(Path::new("/home/ubuntu/me/repo-tc-1")),
            "-home-ubuntu-me-repo-tc-1"
        );
    }

    #[test]
    fn the_transcript_serializes_to_the_contract_shape() {
        let t = Transcript {
            key: "TC-1".into(),
            truncated: true,
            entries: vec![Entry {
                role: "assistant".into(),
                summary: "hello".into(),
            }],
        };
        let body = serde_json::to_string(&t).unwrap();
        assert_eq!(
            body,
            r#"{"key":"TC-1","truncated":true,"entries":[{"role":"assistant","summary":"hello"}]}"#
        );
    }
}
