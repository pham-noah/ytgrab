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

    /// The same choice in the fast engine's vocabulary: it matches language codes exactly and
    /// understands `all`, so yt-dlp's glob syntax would select nothing.
    pub fn engine_arg(self) -> &'static str {
        match self {
            SubLang::English => "en",
            SubLang::All => "all",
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

/// The one colour that makes the app yours: buttons, progress, selection, focus.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Debug)]
pub enum Accent {
    Teal,
    Mauve,
    Blue,
    Green,
    Amber,
    Rose,
}

impl Accent {
    pub const ALL: [(Accent, &'static str); 6] = [
        (Accent::Teal, "Teal"),
        (Accent::Mauve, "Mauve"),
        (Accent::Blue, "Blue"),
        (Accent::Green, "Green"),
        (Accent::Amber, "Amber"),
        (Accent::Rose, "Rose"),
    ];

    pub fn rgb(self) -> u32 {
        match self {
            Accent::Teal => 0x2dd4bf,
            Accent::Mauve => 0xcba6f7,
            Accent::Blue => 0x89b4fa,
            Accent::Green => 0xa6e3a1,
            Accent::Amber => 0xf9e2af,
            Accent::Rose => 0xf38ba8,
        }
    }
}

/// Dark, light, or whatever Windows is set to.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Debug)]
pub enum Theme {
    Dark,
    Light,
    System,
}

impl Theme {
    pub const ALL: [(Theme, &'static str); 3] =
        [(Theme::Dark, "Dark"), (Theme::Light, "Light"), (Theme::System, "System")];

    /// Whether to draw with the light palette right now.
    pub fn is_light(self) -> bool {
        match self {
            Theme::Dark => false,
            Theme::Light => true,
            Theme::System => system_prefers_light(),
        }
    }
}

/// Windows' "app mode" — light unless the user picked dark for apps.
#[cfg(windows)]
fn system_prefers_light() -> bool {
    use std::os::windows::process::CommandExt;
    // Reading the registry through reg.exe avoids a winapi dependency for one boolean.
    let out = std::process::Command::new("reg")
        .args([
            "query",
            r"HKCU\Software\Microsoft\Windows\CurrentVersion\Themes\Personalize",
            "/v",
            "AppsUseLightTheme",
        ])
        .creation_flags(0x0800_0000)
        .output();
    match out {
        Ok(o) => String::from_utf8_lossy(&o.stdout).contains("0x1"),
        Err(_) => false,
    }
}

#[cfg(not(windows))]
fn system_prefers_light() -> bool {
    false
}

/// How much air each row gets.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Debug)]
pub enum Density {
    Comfy,
    Compact,
}

impl Density {
    pub const ALL: [(Density, &'static str); 2] =
        [(Density::Comfy, "Comfy"), (Density::Compact, "Compact")];

    /// Vertical padding inside a video row.
    pub fn pad(self) -> f32 {
        match self {
            Density::Comfy => 10.0,
            Density::Compact => 5.0,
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
    /// Start downloading the moment a link is pasted or typed. Off by default: a pasted link is
    /// easy to mistype, and starting a download is not something to do by accident.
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
    /// The colour buttons and progress use.
    pub accent: Accent,
    pub theme: Theme,
    pub density: Density,
    /// Open the file in its player when a single-video session finishes.
    pub open_when_done: bool,
    /// Save playlists into their own folder (`<dir>/<playlist>/`).
    pub playlist_folders: bool,
    /// yt-dlp `-o` template, minus the extension.
    pub filename: String,
    /// How many History rows to keep; 0 keeps everything.
    pub history_limit: usize,
    /// Look for a newer ytgrab on GitHub at launch.
    pub check_updates: bool,
    /// How often a watched playlist is re-read, in minutes; 0 pauses watching entirely.
    pub watch_minutes: u32,
    /// Check watched playlists once when the app starts, not just on the timer.
    pub watch_on_launch: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            out_dir: dirs::download_dir().unwrap_or_else(|| PathBuf::from(".")),
            quality: Quality::Best,
            format: Format::Mp4,
            parallel: 3,
            auto_start: false,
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
            accent: Accent::Teal,
            theme: Theme::Dark,
            density: Density::Comfy,
            open_when_done: false,
            playlist_folders: true,
            filename: "%(title)s".into(),
            history_limit: 100,
            check_updates: true,
            watch_minutes: 30,
            watch_on_launch: true,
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
    /// Where `settings.json` lives — the Settings screen shows it so the file is findable.
    pub fn path() -> PathBuf {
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
