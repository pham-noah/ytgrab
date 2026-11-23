//! Thumbnail cache and on-demand fetching.
//!
//! Rows ask for their picture when they render, so a 1,000-video playlist fetches only the
//! handful of thumbnails that are actually on screen. Results come back keyed by video id,
//! never by row number, so a late fetch can't land on the wrong video.

use std::cell::RefCell;
use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_channel::Receiver;

use crate::tools;

const WORKERS: usize = 3;

/// Upper bound on cached images. A playlist run leaves a few thousand behind, each around
/// 10 KB, so the cache is trimmed back to the newest `KEEP` files once it grows past this.
const MAX_FILES: usize = 4_000;
const KEEP: usize = 2_500;

pub fn path(id: &str) -> Option<PathBuf> {
    // ids end up in a file name: accept only the characters YouTube ids use
    if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        return None;
    }
    Some(tools::cache_dir().join("thumbs").join(format!("{id}.jpg")))
}

/// Drop the oldest images once the cache is far larger than any recent playlist.
fn prune(dir: &std::path::Path) -> Option<()> {
    let mut files: Vec<(std::time::SystemTime, PathBuf)> = fs::read_dir(dir)
        .ok()?
        .filter_map(Result::ok)
        .filter_map(|e| {
            let path = e.path();
            let is_jpg = path.extension().is_some_and(|x| x == "jpg");
            let when = e.metadata().ok()?.modified().ok()?;
            is_jpg.then_some((when, path))
        })
        .collect();
    if files.len() <= MAX_FILES {
        return Some(());
    }
    files.sort_by_key(|f| std::cmp::Reverse(f.0)); // newest first
    for (_, path) in files.into_iter().skip(KEEP) {
        let _ = fs::remove_file(path);
    }
    Some(())
}

/// Cached thumbnail for `id`, downloading it first if needed.
pub fn fetch(id: &str) -> Option<PathBuf> {
    let path = path(id)?;
    if path.is_file() {
        return Some(path);
    }
    fs::create_dir_all(path.parent()?).ok()?;
    let url = format!("https://i.ytimg.com/vi/{id}/mqdefault.jpg");
    let resp = ureq::get(&url).timeout(Duration::from_secs(10)).call().ok()?;
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(&mut resp.into_reader(), &mut bytes).ok()?;
    if bytes.is_empty() {
        return None;
    }
    let tmp = path.with_extension("part");
    fs::write(&tmp, &bytes).ok()?;
    fs::rename(&tmp, &path).ok()?;
    Some(path)
}

/// A tiny worker pool: ask for an id, get `(id, path)` back on the results channel.
pub struct Pool {
    queue: mpsc::Sender<String>,
    results: Receiver<(String, PathBuf)>,
    asked: RefCell<HashSet<String>>,
}

impl Default for Pool {
    fn default() -> Self {
        Self::new()
    }
}

impl Pool {
    pub fn new() -> Self {
        let (queue, rx) = mpsc::channel::<String>();
        let rx = Arc::new(Mutex::new(rx));
        let (out, results) = async_channel::unbounded::<(String, PathBuf)>();
        for _ in 0..WORKERS {
            let rx = rx.clone();
            let out = out.clone();
            std::thread::spawn(move || loop {
                let id = match rx.lock().unwrap_or_else(|e| e.into_inner()).recv() {
                    Ok(id) => id,
                    Err(_) => break, // pool dropped
                };
                if let Some(p) = fetch(&id) {
                    if out.send_blocking((id, p)).is_err() {
                        break;
                    }
                }
            });
        }
        // Trimming runs off the render path, once per launch.
        let thumbs = tools::cache_dir().join("thumbs");
        std::thread::spawn(move || {
            let _ = prune(&thumbs);
        });
        Self { queue, results, asked: RefCell::new(HashSet::new()) }
    }

    pub fn results(&self) -> Receiver<(String, PathBuf)> {
        self.results.clone()
    }

    /// Ask for one thumbnail, at most once per video. Safe to call from render.
    pub fn request(&self, id: &str) {
        if id.is_empty() {
            return;
        }
        let mut asked = self.asked.borrow_mut();
        if asked.contains(id) {
            return;
        }
        if self.queue.send(id.to_string()).is_ok() {
            asked.insert(id.to_string());
        }
    }
}
