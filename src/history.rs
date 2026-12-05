//! Download history: one JSON object per line in `<data dir>/ytgrab/history.jsonl`.
//! Appending is O(1); the file is trimmed when it grows large.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::tools;

/// Entries kept in memory and shown in the History tab.
pub const SHOW: usize = 500;
/// Trim the file back to `SHOW` entries once it passes this many lines.
const COMPACT_AT: usize = 2_000;

#[derive(Clone, Serialize, Deserialize)]
pub struct Entry {
    pub id: String,
    pub title: String,
    pub folder: PathBuf,
    /// The file itself, when the engine reported it. Older entries have none.
    #[serde(default)]
    pub path: Option<PathBuf>,
    /// Unix seconds (UTC).
    pub when: u64,
}

impl Entry {
    pub fn url(&self) -> String {
        format!("https://www.youtube.com/watch?v={}", self.id)
    }
}

fn path() -> PathBuf {
    tools::data_dir().join("history.jsonl")
}

/// Newest first, at most `SHOW` entries. Unreadable lines are skipped.
pub fn load() -> Vec<Entry> {
    let Ok(text) = fs::read_to_string(path()) else { return Vec::new() };
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    let mut entries: Vec<Entry> =
        lines.iter().filter_map(|l| serde_json::from_str(l).ok()).collect();
    if lines.len() > COMPACT_AT {
        let keep = entries.len().saturating_sub(SHOW);
        let body: String = entries[keep..]
            .iter()
            .filter_map(|e| serde_json::to_string(e).ok())
            .map(|l| l + "\n")
            .collect();
        let _ = fs::write(path(), body);
    }
    entries.reverse();
    entries.truncate(SHOW);
    entries
}

pub fn append(entry: &Entry) {
    let Ok(line) = serde_json::to_string(entry) else { return };
    let p = path();
    if let Some(dir) = p.parent() {
        let _ = fs::create_dir_all(dir);
    }
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(p) {
        let _ = writeln!(f, "{line}");
    }
}

pub fn clear() {
    let _ = fs::remove_file(path());
}

/// Keep only the newest `keep` entries on disk. Called when a session finishes rather than per
/// row, so a 50-song batch rewrites the file once.
pub fn trim(keep: usize) {
    if keep == 0 {
        return;
    }
    let all = load();
    if all.len() <= keep {
        return;
    }
    let kept: Vec<&Entry> = all.iter().take(keep).collect();
    let mut text = String::new();
    for e in kept {
        if let Ok(line) = serde_json::to_string(e) {
            text.push_str(&line);
            text.push('\n');
        }
    }
    if let Some(dir) = path().parent() {
        let _ = fs::create_dir_all(dir);
    }
    let _ = fs::write(path(), text);
}
