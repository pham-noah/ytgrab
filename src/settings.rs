//! User settings, saved as JSON in the platform config directory.

use std::fs;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Debug)]
pub enum Quality {
    Best,
    P1080,
    P720,
    P480,
}

impl Quality {
    pub const ALL: [(Quality, &'static str); 4] = [
        (Quality::Best, "Best"),
        (Quality::P1080, "1080p"),
        (Quality::P720, "720p"),
        (Quality::P480, "480p"),
    ];

    pub fn format(self) -> &'static str {
        match self {
            Quality::Best => "bv*+ba/b",
            Quality::P1080 => "bv*[height<=1080]+ba/b[height<=1080]",
            Quality::P720 => "bv*[height<=720]+ba/b[height<=720]",
            Quality::P480 => "bv*[height<=480]+ba/b[height<=480]",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Debug)]
pub enum Format {
    Mp4,
    Mkv,
    Mp3,
}

impl Format {
    pub const ALL: [(Format, &'static str); 3] =
        [(Format::Mp4, "MP4"), (Format::Mkv, "MKV"), (Format::Mp3, "MP3")];

    /// Container for `--merge-output-format` (None for audio-only).
    pub fn container(self) -> Option<&'static str> {
        match self {
            Format::Mp4 => Some("mp4"),
            Format::Mkv => Some("mkv"),
            Format::Mp3 => None,
        }
    }
}

/// Per-download speed cap (`--limit-rate`); each parallel download gets its own cap.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Debug)]
pub enum RateLimit {
    Off,
    M1,
    M2,
    M5,
    M10,
}

/// Which subtitles yt-dlp is asked for. The old build hard-coded English.
#[derive(Copy, Clone, PartialEq, Serialize, Deserialize, Debug)]
pub enum SubLang {
    English,
    All,
}
impl SubLang {
    pub const ALL: [(SubLang, &'static str); 2] =
        [(SubLang::English, "English"), (SubLang::All, "All languages")];

    pub fn arg(self) -> &'static str {
        match self {
            SubLang::English => "en.*,-live_chat",
            SubLang::All => "all,-live_chat",
        }
    }
}

impl RateLimit {
    pub const ALL: [(RateLimit, &'static str); 5] = [
        (RateLimit::Off, "Off"),
        (RateLimit::M1, "1 MB/s"),
        (RateLimit::M2, "2 MB/s"),
        (RateLimit::M5, "5 MB/s"),
        (RateLimit::M10, "10 MB/s"),
    ];

    pub fn arg(self) -> Option<&'static str> {
        match self {
            RateLimit::Off => None,
            RateLimit::M1 => Some("1M"),
            RateLimit::M2 => Some("2M"),
            RateLimit::M5 => Some("5M"),
            RateLimit::M10 => Some("10M"),
        }
    }
}

/// Which downloader runs a video. `Auto` spends yt-dlp only where it is needed.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Debug)]
pub enum Engine {
    /// Fast engine when the job loses nothing by it, yt-dlp otherwise.
    Auto,
    /// Always yt-dlp: every feature, ~4x slower on large files.
    YtDlp,
    /// Always the fast engine, accepting that tags and thumbnails are not embedded.
    Fast,
}

impl Engine {
    pub const ALL: [(Engine, &'static str); 3] =
        [(Engine::Auto, "Auto"), (Engine::YtDlp, "yt-dlp"), (Engine::Fast, "Fast")];
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Debug)]
pub enum SponsorBlock {
    Off,
    /// Add chapters for sponsor/intro/outro segments (fast, non-destructive).
    Mark,
    /// Cut sponsor, self-promo and interaction-reminder segments out (re-cuts with ffmpeg).
    Remove,
}

impl SponsorBlock {
    pub const ALL: [(SponsorBlock, &'static str); 3] = [
        (SponsorBlock::Off, "Off"),
        (SponsorBlock::Mark, "Mark chapters"),
        (SponsorBlock::Remove, "Remove"),
    ];
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Debug)]
pub enum Browser {
    None,
    Chrome,
    Firefox,
    Edge,
    Brave,
}

impl Browser {
    pub const ALL: [(Browser, &'static str); 5] = [
        (Browser::None, "None"),
        (Browser::Chrome, "Chrome"),
        (Browser::Firefox, "Firefox"),
        (Browser::Edge, "Edge"),
        (Browser::Brave, "Brave"),
    ];

    /// Value for `--cookies-from-browser`.
    pub fn arg(self) -> Option<&'static str> {
        match self {
            Browser::None => None,
            Browser::Chrome => Some("chrome"),
            Browser::Firefox => Some("firefox"),
            Browser::Edge => Some("edge"),
            Browser::Brave => Some("brave"),
        }
    }
}

#[derive(Clone, Serialize, Deserialize, Debug)]
#[serde(default)]
pub struct Settings {
    pub out_dir: PathBuf,
    pub quality: Quality,
    pub format: Format,
    pub parallel: usize,
    pub auto_start: bool,
    pub review_playlists: bool,
    pub subtitles: bool,
    pub sub_langs: SubLang,
    pub embed_meta: bool,
    pub use_archive: bool,
    pub cookies: Browser,
    pub watch_clipboard: bool,
    pub limit: RateLimit,
    pub sponsorblock: SponsorBlock,
    pub notify_done: bool,
    /// Downloader policy; see `Engine`.
    pub engine: Engine,
    /// Motion on/off — the reduced-motion switch. Off draws every animated element in its
    /// end state and stops the per-frame smoothing entirely.
    pub animations: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            out_dir: dirs::download_dir().unwrap_or_else(|| PathBuf::from(".")),
            quality: Quality::Best,
            format: Format::Mp4,
            parallel: 3,
            auto_start: true,
            review_playlists: true,
            subtitles: false,
            sub_langs: SubLang::English,
            embed_meta: true,
            use_archive: false,
            cookies: Browser::None,
            watch_clipboard: true,
            limit: RateLimit::Off,
            sponsorblock: SponsorBlock::Off,
            notify_done: true,
            engine: Engine::Auto,
            animations: true,
        }
    }
}

/// Writes `settings.json` off the UI thread, coalescing bursts: clicking five chips in a row
/// leaves one write on disk instead of five, and a slow or locked disk can never stall a frame.
pub struct Saver {
    tx: std::sync::mpsc::Sender<Settings>,
}

impl Saver {
    pub fn new() -> Self {
        let (tx, rx) = std::sync::mpsc::channel::<Settings>();
        std::thread::spawn(move || {
            while let Ok(mut latest) = rx.recv() {
                // Take whatever queued up behind us; only the newest state matters.
                while let Ok(newer) = rx.try_recv() {
                    latest = newer;
                }
                std::thread::sleep(std::time::Duration::from_millis(120));
                while let Ok(newer) = rx.try_recv() {
                    latest = newer;
                }
                latest.save();
            }
        });
        Self { tx }
    }

    /// Never blocks: the UI thread only hands over a snapshot.
    pub fn submit(&self, s: Settings) {
        let _ = self.tx.send(s);
    }
}

impl Default for Saver {
    fn default() -> Self {
        Self::new()
    }
}

impl Settings {
    fn path() -> PathBuf {
        dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("ytgrab")
            .join("settings.json")
    }

    /// Missing or corrupt files fall back to defaults; unknown fields are ignored.
    pub fn load() -> Self {
        let mut s: Settings = fs::read_to_string(Self::path())
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        s.parallel = s.parallel.clamp(1, 4);
        s
    }

    pub fn save(&self) {
        let path = Self::path();
        if let Some(dir) = path.parent() {
            let _ = fs::create_dir_all(dir);
        }
        if let Ok(json) = serde_json::to_string_pretty(self) {
            // write + rename so a crash never leaves a half-written file
            let tmp = path.with_extension("json.tmp");
            if fs::write(&tmp, json).is_ok() {
                let _ = fs::rename(&tmp, &path);
            }
        }
    }
}
