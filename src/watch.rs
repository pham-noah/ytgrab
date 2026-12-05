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
    /// The folder this playlist's new songs go into. Empty means the download folder in
    /// Settings, so a watch can be pointed at its own music library.
    #[serde(default)]
    pub dir: Option<String>,
}

fn on() -> bool {
    true
}

fn path() -> PathBuf {
    tools::data_dir().join("watched.json")
}

pub fn load() -> Vec<Watch> {
    let mut list: Vec<Watch> = match std::fs::read_to_string(path()) {
        Ok(text) => serde_json::from_str(&text).unwrap_or_default(),
        Err(_) => Vec::new(),
    };
    // Entries written before `normalize` existed hold the `watch?v=…&list=…` address YouTube
    // gave them, which reads as one video. Move them onto their playlist and fold duplicates.
    let mut fixed: Vec<Watch> = Vec::with_capacity(list.len());
    for mut w in list.drain(..) {
        w.url = normalize(&w.url);
        match fixed.iter_mut().find(|o| o.url == w.url) {
            Some(old) => {
                let mut seen = std::mem::take(&mut old.seen);
                for id in w.seen {
                    if !seen.contains(&id) {
                        seen.push(id);
                    }
                }
                old.seen = seen;
                if old.dir.is_none() {
                    old.dir = w.dir;
                }
                if old.title.is_empty() {
                    old.title = w.title;
                }
            }
            None => fixed.push(w),
        }
    }
    fixed
}

pub fn save(list: &[Watch]) {
    let _ = std::fs::create_dir_all(tools::data_dir());
    if let Ok(text) = serde_json::to_string_pretty(list) {
        let _ = std::fs::write(path(), text);
    }
}

/// The address a watch should actually be checked at.
///
/// YouTube hands out `watch?v=…&list=…` when a song is started from inside a playlist, and that
/// URL makes yt-dlp read one video: a watch added from one recorded nothing and would never see
/// a new song. `list=` is pulled out into the playlist address it belongs to; everything else is
/// left as it was, so a single video can still be watched.
pub fn normalize(url: &str) -> String {
    let url = url.trim();
    let Some(list) = id_param(url, "list") else {
        return url.to_string();
    };
    if list.is_empty() {
        return url.to_string();
    }
    format!("https://www.youtube.com/playlist?list={list}")
}

/// The value of `key=` in a URL's query, whether it looks like a URL or not.
fn id_param(url: &str, key: &str) -> Option<String> {
    let query = url.split_once('?')?.1;
    query
        .split(['&', '#'])
        .find_map(|pair| pair.strip_prefix(key)?.strip_prefix('='))
        .map(|v| v.split('&').next().unwrap_or(v).to_string())
}

/// Add a playlist. False when it is blank or already being watched.
pub fn add(list: &mut Vec<Watch>, url: &str) -> bool {
    let url = normalize(url);
    if url.is_empty() || list.iter().any(|w| w.url == url) {
        return false;
    }
    list.push(Watch {
        url: url.clone(),
        title: String::new(),
        checked: 0,
        enabled: true,
        seen: Vec::new(),
        dir: None,
    });
    true
}

/// Point one watch at a folder of its own (`None` puts it back on the Settings folder).
pub fn set_dir(list: &mut Vec<Watch>, url: &str, dir: Option<&str>) {
    if let Some(w) = list.iter_mut().find(|w| w.url == url) {
        w.dir = dir.map(|d| d.to_string());
    }
}

/// The folder a watch downloads into, or `None` when it follows the Settings folder.
pub fn dir_of(list: &[Watch], url: &str) -> Option<PathBuf> {
    list.iter()
        .find(|w| w.url == url)
        .and_then(|w| w.dir.clone())
        .filter(|d| !d.trim().is_empty())
        .map(PathBuf::from)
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
            dir: None,
        }
    }

    /// The URL YouTube gives when a song is started inside a playlist reads as one video, so a
    /// watch added from one found nothing and never saw a new song. It has to become the
    /// playlist it belongs to; a plain video link is left alone.
    #[test]
    fn a_watch_link_is_turned_into_its_playlist() {
        assert_eq!(
            normalize("https://www.youtube.com/watch?v=npSw6gt4PqI&list=PLD-OCcgcqIwo&index=3"),
            "https://www.youtube.com/playlist?list=PLD-OCcgcqIwo"
        );
        assert_eq!(
            normalize(" https://youtube.com/playlist?list=PLfLwGYP80swY&si=bnb-rztpMhuGytfE "),
            "https://www.youtube.com/playlist?list=PLfLwGYP80swY"
        );
        assert_eq!(
            normalize("https://www.youtube.com/watch?v=npSw6gt4PqI"),
            "https://www.youtube.com/watch?v=npSw6gt4PqI",
            "a single video is a legitimate thing to watch"
        );
        assert_eq!(normalize("https://www.youtube.com/@someone"), "https://www.youtube.com/@someone");
    }

    /// A watch link and its playlist are one watch, not two: adding the second address must not
    /// stack a duplicate beside the first.
    #[test]
    fn the_same_playlist_twice_is_one_watch() {
        let mut list = Vec::new();
        assert!(add(&mut list, "https://www.youtube.com/playlist?list=PLabc&si=xyz"));
        assert!(!add(&mut list, "https://www.youtube.com/watch?v=vid&list=PLabc&index=2"));
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].url, "https://www.youtube.com/playlist?list=PLabc");
    }

    /// A watch can be pointed at its own folder, and back at the Settings one; a blank string
    /// is the same as none, so an empty entry never means "write to the current directory".
    #[test]
    fn a_watch_keeps_the_folder_it_was_given() {
        let mut list = Vec::new();
        add(&mut list, "p");
        assert_eq!(dir_of(&list, "p"), None);
        set_dir(&mut list, "p", Some(r"D:\Music\Chill"));
        assert_eq!(dir_of(&list, "p"), Some(PathBuf::from(r"D:\Music\Chill")));
        set_dir(&mut list, "p", Some("   "));
        assert_eq!(dir_of(&list, "p"), None);
        set_dir(&mut list, "p", Some("/tmp/x"));
        set_dir(&mut list, "p", None);
        assert_eq!(dir_of(&list, "p"), None);
        // An unknown url changes nothing.
        set_dir(&mut list, "nope", Some("/tmp/y"));
        assert_eq!(dir_of(&list, "nope"), None);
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
