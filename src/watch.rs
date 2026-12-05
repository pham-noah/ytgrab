//! Playlists ytgrab keeps an eye on.
//!
//! A watched playlist is re-read on a timer; whatever was not in it last time is queued for
//! download without being asked about. That is the music case — a playlist curated on YouTube,
//! and a music folder that quietly follows it.

use crate::tools;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct Watch {
    /// The playlist URL as it was pasted.
    pub url: String,
    /// Filled in by the first check; the URL is shown until then.
    #[serde(default)]
    pub title: String,
    /// Unix seconds of the last check that finished.
    #[serde(default)]
    pub checked: u64,
    /// Paused watches keep their place and their `seen` list.
    #[serde(default = "on")]
    pub enabled: bool,
    /// Video ids already queued, so a re-check never downloads the same song twice.
    #[serde(default)]
    pub seen: Vec<String>,
}

fn on() -> bool {
    true
}

fn path() -> PathBuf {
    tools::data_dir().join("watched.json")
}

pub fn load() -> Vec<Watch> {
    match std::fs::read_to_string(path()) {
        Ok(text) => serde_json::from_str(&text).unwrap_or_default(),
        Err(_) => Vec::new(),
    }
}

pub fn save(list: &[Watch]) {
    let _ = std::fs::create_dir_all(tools::data_dir());
    if let Ok(text) = serde_json::to_string_pretty(list) {
        let _ = std::fs::write(path(), text);
    }
}

/// Add a playlist. False when it is blank or already being watched.
pub fn add(list: &mut Vec<Watch>, url: &str) -> bool {
    let url = url.trim();
    if url.is_empty() || list.iter().any(|w| w.url == url) {
        return false;
    }
    list.push(Watch {
        url: url.to_string(),
        title: String::new(),
        checked: 0,
        enabled: true,
        seen: Vec::new(),
    });
    true
}

/// Record what a check found: the playlist's name, that it ran, and the ids now accounted for.
pub fn record(list: &mut Vec<Watch>, url: &str, title: &str, ids: &[String], now: u64) {
    if let Some(w) = list.iter_mut().find(|w| w.url == url) {
        if !title.is_empty() {
            w.title = title.to_string();
        }
        w.checked = now;
        for id in ids {
            if !w.seen.iter().any(|s| s == id) {
                w.seen.push(id.clone());
            }
        }
    }
}

/// The playlist to check next: enabled, due, and the one left alone longest.
pub fn due(list: &[Watch], interval_secs: u64, now: u64) -> Option<String> {
    list.iter()
        .filter(|w| w.enabled)
        .filter(|w| now.saturating_sub(w.checked) >= interval_secs)
        .min_by_key(|w| w.checked)
        .map(|w| w.url.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(url: &str) -> Watch {
        Watch {
            url: url.into(),
            title: String::new(),
            checked: 0,
            enabled: true,
            seen: Vec::new(),
        }
    }

    #[test]
    fn the_same_playlist_is_only_watched_once() {
        let mut list = Vec::new();
        assert!(add(&mut list, "https://youtube.com/playlist?list=A"));
        assert!(!add(&mut list, "https://youtube.com/playlist?list=A"));
        assert!(!add(&mut list, "   "));
        assert_eq!(list.len(), 1);
    }

    #[test]
    fn a_watch_never_records_the_same_song_twice() {
        let mut list = vec![sample("p")];
        record(&mut list, "p", "Chill mix", &["a".into(), "b".into()], 100);
        record(&mut list, "p", "", &["b".into(), "c".into()], 200);
        assert_eq!(list[0].title, "Chill mix");
        assert_eq!(list[0].checked, 200);
        assert_eq!(list[0].seen, vec!["a", "b", "c"]);
    }

    #[test]
    fn the_longest_untouched_playlist_goes_next() {
        let mut a = sample("a");
        a.checked = 500;
        let mut b = sample("b");
        b.checked = 100;
        let mut c = sample("c");
        c.enabled = false;
        let list = vec![a, b, c];
        assert_eq!(due(&list, 60, 1000).as_deref(), Some("b"));
        // Nothing is due before the interval has elapsed.
        assert_eq!(due(&list, 10_000, 1000), None);
        // A paused watch is never picked.
        assert_eq!(due(&list, 0, 1000).as_deref(), Some("b"));
    }
}
