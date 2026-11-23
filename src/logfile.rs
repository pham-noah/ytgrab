//! Append-only log at `<data dir>/ytgrab/ytgrab.log`.
//!
//! Failures used to surface as one yt-dlp error line and nothing else, which is not enough
//! to diagnose anything. Every command we run, its full stderr and its exit status go here;
//! the app's "Copy diagnostics" button hands the tail of this file to the clipboard.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::tools;
use crate::util;

/// Rotate to `ytgrab.log.old` past this size, so the file can't grow without bound.
const MAX_BYTES: u64 = 2 * 1024 * 1024;

static LOCK: Mutex<()> = Mutex::new(());

pub fn path() -> PathBuf {
    tools::data_dir().join("ytgrab.log")
}

/// Append one timestamped line. Never fails loudly: logging must not break a download.
pub fn line(msg: &str) {
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let p = path();
    if let Some(dir) = p.parent() {
        let _ = fs::create_dir_all(dir);
    }
    rotate(&p);
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&p) {
        let _ = writeln!(f, "{} {msg}", util::format_local(util::now_secs()));
    }
}

fn rotate(p: &Path) {
    if fs::metadata(p).map(|m| m.len() > MAX_BYTES).unwrap_or(false) {
        let _ = fs::rename(p, p.with_extension("log.old"));
    }
}

/// The last `max_lines` lines, oldest first.
pub fn tail(max_lines: usize) -> String {
    let text = fs::read_to_string(path()).unwrap_or_default();
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(max_lines)..].join("\n")
}
