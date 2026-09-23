//! Pre-trusting a worktree so a story session never stalls on the trust dialog.
//!
//! WHY THIS EXISTS: a story starts by opening a pane with
//! `claude --dangerously-skip-permissions "<context>"` in a fresh worktree. The
//! bypass flag skips permission PROMPTS but NOT the workspace trust dialog Claude
//! Code shows the FIRST time it opens any folder ("Is this a project you
//! trust?"). Claude stores that trust PER PATH in `~/.claude.json` under
//! `projects["<abs path>"].hasTrustDialogAccepted = true`, and every story gets a
//! brand new worktree, so without pre-trusting it EVERY first start hangs on a
//! modal waiting for a human. This module writes that flag ahead of the pane so
//! the session begins on its own.
//!
//! DOMAIN, NOT ORCHESTRATION: like `transcript.rs`, the disk path arrives as a
//! PARAMETER (`~/.claude.json` for the real caller, a temp file for tests) so the
//! helper never reads the environment. Resolving the real path from `$HOME` lives
//! in a SEPARATE function, mirroring `transcript::claude_projects_root`.
//!
//! MERGE, NEVER CLOBBER: the file holds every project the user has ever opened
//! (dozens) plus top-level keys. It is loaded as a `serde_json::Value`, not a
//! typed struct, so a struct's unknown-key drop can never wipe an entry. Only
//! `projects[<worktree>]["hasTrustDialogAccepted"]` is set; a new entry is the
//! minimal `{ "hasTrustDialogAccepted": true }` and Claude Code fills the rest.
//!
//! NON-FATAL: pre-trust NEVER aborts the story. A missing file is created; a
//! corrupt file is left untouched (never overwritten); any failure returns a
//! `TrustOutcome` the caller logs and ignores, and the pane still opens (the
//! human accepts the dialog by hand as before).

use std::io::Write;
use std::path::{Path, PathBuf};

/// The result of a pre-trust attempt, for the caller to log and IGNORE for
/// control flow. None of these ever aborts the story: the pane opens regardless.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrustOutcome {
    /// The flag is now set for the worktree (either newly written or already
    /// there). The next start in this worktree skips the trust dialog.
    Trusted,
    /// The file exists but does not parse as JSON. It was NOT overwritten (that
    /// would destroy the user's real config); the human accepts the dialog once.
    Corrupt,
    /// An I/O failure (read, temp write, or rename). The config is intact; the
    /// human accepts the dialog once.
    IoError,
}

/// Resolves `~/.claude.json` from `$HOME`, the real caller's config path.
///
/// Taken from `$HOME` and returned by VALUE so the helper itself never reads the
/// environment: `ensure_trusted` takes the path as a parameter, which is what
/// lets a test point it at a temp file without touching the real `~/.claude.json`.
/// With no `HOME` the path stays relative rather than inventing a `/root`,
/// matching `transcript::claude_projects_root`.
pub fn claude_json_path() -> PathBuf {
    match std::env::var("HOME") {
        Ok(h) if !h.is_empty() => Path::new(&h).join(".claude.json"),
        _ => PathBuf::from(".claude.json"),
    }
}

/// Registers `worktree` as trusted in the `~/.claude.json` at `claude_json_path`,
/// so Claude Code does not show the workspace trust dialog when it opens there.
///
/// Sets `projects[<worktree abs path>]["hasTrustDialogAccepted"] = true`, merging
/// into the existing file so every other project and every top-level key survive.
/// A missing file is created minimal; a file that does not parse is LEFT ALONE
/// and reported as `Corrupt`. The write is atomic: a temp file in the SAME
/// directory (rename is atomic only within one filesystem) then `std::fs::rename`,
/// so a failure never leaves `claude.json` half written.
///
/// The `worktree` string used as the key is exactly the cwd ckan passes to the
/// pane, because Claude Code keys trust by the cwd it opens.
pub fn ensure_trusted(claude_json_path: &Path, worktree: &Path) -> TrustOutcome {
    // Load the whole file as a Value so unknown top-level and per-project keys
    // survive the round trip. A missing file starts from an empty object; a file
    // that is there but does not parse is Corrupt and MUST NOT be overwritten.
    let mut root = match std::fs::read_to_string(claude_json_path) {
        Ok(text) => match serde_json::from_str::<serde_json::Value>(&text) {
            Ok(value) => value,
            // Do NOT clobber: returning here leaves the real config intact.
            Err(_) => return TrustOutcome::Corrupt,
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            serde_json::Value::Object(serde_json::Map::new())
        }
        Err(_) => return TrustOutcome::IoError,
    };

    // The key is the worktree absolute path verbatim: the same string ckan gives
    // the pane as its cwd, which is what Claude Code keys trust by.
    let key = worktree.to_string_lossy().into_owned();

    // A file that parsed to a non-object (e.g. a bare `true` or an array) has no
    // place to hang `projects`, and forcing one would discard whatever it held.
    // Treat that like a corrupt file: leave it, do not overwrite.
    let Some(obj) = root.as_object_mut() else {
        return TrustOutcome::Corrupt;
    };

    // Ensure `projects` is an object without disturbing a real one that is
    // already there. If it exists but is not an object the file is malformed for
    // our purposes; leave it rather than replace user data.
    let projects = obj
        .entry("projects")
        .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
    let Some(projects) = projects.as_object_mut() else {
        return TrustOutcome::Corrupt;
    };

    // A new entry is the MINIMAL object; Claude Code fills the rest on start. An
    // existing entry is preserved and only the one flag is set (idempotent: a
    // second call just sets true again). If the entry exists but is not an object
    // it is malformed; leave the file rather than drop whatever it held.
    let entry = projects
        .entry(key)
        .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
    let Some(entry) = entry.as_object_mut() else {
        return TrustOutcome::Corrupt;
    };
    entry.insert(
        "hasTrustDialogAccepted".to_string(),
        serde_json::Value::Bool(true),
    );

    match atomic_write(claude_json_path, &root) {
        Ok(()) => TrustOutcome::Trusted,
        Err(()) => TrustOutcome::IoError,
    }
}

/// Serializes `value` and writes it to `path` atomically: to a temp file in the
/// SAME directory, then rename over `path`.
///
/// Same directory because a rename is atomic only within one filesystem; a temp
/// under `/tmp` could land on another mount and turn the rename into a
/// copy-then-delete that a crash could catch half done. The temp name carries the
/// pid so two ckan processes pre-trusting at once do not share one temp file.
/// Every step returns `Result`; there is no `unwrap`/`expect` here.
fn atomic_write(path: &Path, value: &serde_json::Value) -> Result<(), ()> {
    let serialized = serde_json::to_vec_pretty(value).map_err(|_| ())?;
    // The directory of the target: the temp MUST live here so the rename stays on
    // one filesystem. A path with no parent (a bare filename) uses the cwd.
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let file_name = match path.file_name().and_then(|n| n.to_str()) {
        Some(n) => n,
        None => return Err(()),
    };
    let tmp = dir.join(format!(".{}.tmp.{}", file_name, std::process::id()));

    // Write and flush the temp fully before renaming: a rename over the target
    // must publish complete bytes, never a partial buffer.
    match write_all(&tmp, &serialized) {
        Ok(()) => {}
        Err(()) => {
            // Best effort cleanup: a failed temp write must not leave litter.
            let _ = std::fs::remove_file(&tmp);
            return Err(());
        }
    }
    if std::fs::rename(&tmp, path).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return Err(());
    }
    Ok(())
}

/// Creates `tmp`, writes all of `bytes`, and flushes, so the file on disk holds
/// the complete content before the caller renames it into place.
fn write_all(tmp: &Path, bytes: &[u8]) -> Result<(), ()> {
    let mut f = std::fs::File::create(tmp).map_err(|_| ())?;
    f.write_all(bytes).map_err(|_| ())?;
    f.flush().map_err(|_| ())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testtmp::Scratch;

    /// The worktree path used across tests: a fresh, absolute path, exactly the
    /// shape ckan hands the pane as its cwd.
    const WORKTREE: &str = "/home/ubuntu/me/ckan-worktrees/TRUST-01";

    /// Reads the temp claude.json back as a Value for assertions.
    fn read_json(path: &Path) -> serde_json::Value {
        let text = std::fs::read_to_string(path).unwrap();
        serde_json::from_str(&text).unwrap()
    }

    /// Whether the worktree entry has the flag set to true.
    fn is_trusted(root: &serde_json::Value, worktree: &str) -> bool {
        root.get("projects")
            .and_then(|p| p.get(worktree))
            .and_then(|e| e.get("hasTrustDialogAccepted"))
            .and_then(|v| v.as_bool())
            == Some(true)
    }

    #[test]
    fn writes_the_flag_for_a_fresh_worktree() {
        // AC1: after the helper, projects[<worktree>].hasTrustDialogAccepted is
        // true against a temp claude.json.
        let scratch = Scratch::new("trust-fresh");
        let path = scratch.join(".claude.json");
        std::fs::write(&path, r#"{ "projects": {} }"#).unwrap();
        let outcome = ensure_trusted(&path, Path::new(WORKTREE));
        assert_eq!(outcome, TrustOutcome::Trusted);
        assert!(is_trusted(&read_json(&path), WORKTREE));
    }

    #[test]
    fn preserves_other_projects_and_top_level_keys() {
        // AC2: two other projects AND a top-level key survive untouched. Loading
        // as a Value (not a typed struct) is what keeps unknown keys alive.
        let scratch = Scratch::new("trust-preserve");
        let path = scratch.join(".claude.json");
        let seed = serde_json::json!({
            "someTopLevel": 3,
            "projects": {
                "/some/other/project-a": {
                    "hasTrustDialogAccepted": true,
                    "allowedTools": ["Bash"]
                },
                "/some/other/project-b": {
                    "hasTrustDialogAccepted": false
                }
            }
        });
        std::fs::write(&path, serde_json::to_string_pretty(&seed).unwrap()).unwrap();

        let outcome = ensure_trusted(&path, Path::new(WORKTREE));
        assert_eq!(outcome, TrustOutcome::Trusted);

        let root = read_json(&path);
        // The top-level key is intact.
        assert_eq!(root.get("someTopLevel").and_then(|v| v.as_i64()), Some(3));
        // Project A keeps its extra key and its value.
        let a = root
            .get("projects")
            .and_then(|p| p.get("/some/other/project-a"))
            .unwrap();
        assert_eq!(
            a.get("allowedTools"),
            Some(&serde_json::json!(["Bash"]))
        );
        assert_eq!(
            a.get("hasTrustDialogAccepted").and_then(|v| v.as_bool()),
            Some(true)
        );
        // Project B is untouched, including its false flag.
        let b = root
            .get("projects")
            .and_then(|p| p.get("/some/other/project-b"))
            .unwrap();
        assert_eq!(
            b.get("hasTrustDialogAccepted").and_then(|v| v.as_bool()),
            Some(false)
        );
        // And ours is trusted.
        assert!(is_trusted(&root, WORKTREE));
    }

    #[test]
    fn is_idempotent() {
        // AC3: calling twice leaves the entry true, not duplicated, rest
        // unchanged. serde_json Maps cannot duplicate a key, so "not duplicated"
        // is checked as the single-key entry staying a single true flag.
        let scratch = Scratch::new("trust-idem");
        let path = scratch.join(".claude.json");
        std::fs::write(&path, r#"{ "someTopLevel": 3, "projects": {} }"#).unwrap();

        assert_eq!(
            ensure_trusted(&path, Path::new(WORKTREE)),
            TrustOutcome::Trusted
        );
        assert_eq!(
            ensure_trusted(&path, Path::new(WORKTREE)),
            TrustOutcome::Trusted
        );

        let root = read_json(&path);
        assert!(is_trusted(&root, WORKTREE));
        assert_eq!(root.get("someTopLevel").and_then(|v| v.as_i64()), Some(3));
        // The entry is exactly the one minimal key, not a grown/duplicated thing.
        let entry = root
            .get("projects")
            .and_then(|p| p.get(WORKTREE))
            .and_then(|e| e.as_object())
            .unwrap();
        assert_eq!(entry.len(), 1);
    }

    #[test]
    fn creates_a_minimal_file_when_absent() {
        // AC4: pointing at a non-existent path creates a minimal valid
        // { "projects": { "<path>": { "hasTrustDialogAccepted": true } } }.
        let scratch = Scratch::new("trust-absent");
        let path = scratch.join(".claude.json");
        assert!(!path.exists(), "the file must not exist to start");

        let outcome = ensure_trusted(&path, Path::new(WORKTREE));
        assert_eq!(outcome, TrustOutcome::Trusted);

        let root = read_json(&path);
        // Exactly one top-level key: projects.
        let obj = root.as_object().unwrap();
        assert_eq!(obj.len(), 1);
        assert!(is_trusted(&root, WORKTREE));
        // And only our worktree under projects.
        let projects = root.get("projects").and_then(|p| p.as_object()).unwrap();
        assert_eq!(projects.len(), 1);
    }

    #[test]
    fn does_not_overwrite_a_corrupt_file() {
        // AC5: seed non-JSON garbage; the helper does NOT overwrite it, returns a
        // Corrupt outcome, does NOT panic. The bytes on disk stay byte-for-byte.
        let scratch = Scratch::new("trust-corrupt");
        let path = scratch.join(".claude.json");
        let garbage = "{ this is not valid json at all >>>";
        std::fs::write(&path, garbage).unwrap();

        let outcome = ensure_trusted(&path, Path::new(WORKTREE));
        assert_eq!(outcome, TrustOutcome::Corrupt);
        // Untouched: the real config a user could recover is exactly as it was.
        assert_eq!(std::fs::read_to_string(&path).unwrap(), garbage);
    }

    #[test]
    fn a_non_object_root_is_left_alone() {
        // A file that parses but is not an object (a bare value) has nowhere to
        // hang projects; forcing one would discard it. Treated like corrupt:
        // reported Corrupt, bytes untouched.
        let scratch = Scratch::new("trust-nonobject");
        let path = scratch.join(".claude.json");
        std::fs::write(&path, "true").unwrap();

        let outcome = ensure_trusted(&path, Path::new(WORKTREE));
        assert_eq!(outcome, TrustOutcome::Corrupt);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "true");
    }

    #[test]
    fn the_write_is_atomic_no_temp_left_behind() {
        // AC6 (where practical): after a successful write the target holds valid
        // JSON and NO temp file is left in the same directory. A half-written
        // target is impossible because the target is only ever the rename result
        // of a fully-written temp.
        let scratch = Scratch::new("trust-atomic");
        let path = scratch.join(".claude.json");
        std::fs::write(&path, r#"{ "projects": {} }"#).unwrap();

        assert_eq!(
            ensure_trusted(&path, Path::new(WORKTREE)),
            TrustOutcome::Trusted
        );
        // The target parses (never half-written).
        let _ = read_json(&path);
        // No leftover temp: the only file in the dir is claude.json itself.
        let leftovers: Vec<_> = std::fs::read_dir(scratch.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n != ".claude.json")
            .collect();
        assert!(
            leftovers.is_empty(),
            "no temp file must survive a successful write: {:?}",
            leftovers
        );
    }

    #[test]
    fn preserves_an_existing_entry_for_the_same_worktree() {
        // If the worktree already had an entry with other keys, only the flag is
        // set and the other keys survive (merge, not replace).
        let scratch = Scratch::new("trust-existing-entry");
        let path = scratch.join(".claude.json");
        let seed = serde_json::json!({
            "projects": {
                WORKTREE: {
                    "hasTrustDialogAccepted": false,
                    "mcpServers": { "x": 1 }
                }
            }
        });
        std::fs::write(&path, serde_json::to_string_pretty(&seed).unwrap()).unwrap();

        assert_eq!(
            ensure_trusted(&path, Path::new(WORKTREE)),
            TrustOutcome::Trusted
        );

        let root = read_json(&path);
        assert!(is_trusted(&root, WORKTREE));
        let entry = root
            .get("projects")
            .and_then(|p| p.get(WORKTREE))
            .unwrap();
        // The unrelated key survives the merge.
        assert_eq!(entry.get("mcpServers"), Some(&serde_json::json!({ "x": 1 })));
    }
}
