#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod anim;
mod engine;
mod grab;
mod history;
mod logfile;
mod notify;
mod settings;
mod textinput;
mod thumbs;
mod tools;
mod util;
mod watch;

use std::collections::HashMap;
use std::fs;
use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{
    div, img, prelude::*, px, relative, rgb, rgba, size, uniform_list, AnyElement, App,
    Application, Bounds, ClipboardItem, Context, Div, Entity, FocusHandle, Focusable, FontWeight,
    KeyBinding, KeyDownEvent, ObjectFit, PathPromptOptions, Stateful, TitlebarOptions,
    UniformListScrollHandle, Window, WindowBounds, WindowOptions,
};

use engine::{Cfg, Control, Envelope, Entry, Item, Job, Msg, Status};
use settings::{
    Accent, Browser, Density, Engine, Format, Quality, RateLimit, Settings, SponsorBlock, SubLang,
    Theme,
};
use textinput::{InputEvent, TextInput};
use tools::{Found, Tool};

// ───────────────────────────── palette ─────────────────────────────

/// Every colour the window draws with. Two settings pick them — the accent, and dark or light —
/// and swapping the whole table is what lets a chip repaint the app without a palette threaded
/// through every render function.
#[derive(Clone, Copy)]
pub struct Pal {
    pub crust: u32,
    pub mantle: u32,
    pub base: u32,
    pub surface0: u32,
    pub surface1: u32,
    pub overlay: u32,
    pub subtext: u32,
    pub text: u32,
    pub accent: u32,
    pub green: u32,
    pub red: u32,
    pub yellow: u32,
}

impl Pal {
    /// Catppuccin Mocha.
    pub const DARK: Pal = Pal {
        crust: 0x11111b,
        mantle: 0x181825,
        base: 0x1e1e2e,
        surface0: 0x313244,
        surface1: 0x45475a,
        overlay: 0x6c7086,
        subtext: 0xa6adc8,
        text: 0xcdd6f4,
        accent: 0x2dd4bf,
        green: 0xa6e3a1,
        red: 0xf38ba8,
        yellow: 0xf9e2af,
    };

    /// Catppuccin Latte.
    pub const LIGHT: Pal = Pal {
        crust: 0xdce0e8,
        mantle: 0xe6e9ef,
        base: 0xeff1f5,
        surface0: 0xccd0da,
        surface1: 0xbcc0cc,
        overlay: 0x8c8fa1,
        subtext: 0x6c6f85,
        text: 0x4c4f69,
        accent: 0x2dd4bf,
        green: 0x40a02b,
        red: 0xd20f39,
        yellow: 0xdf8e1d,
    };
}

static PAL: std::sync::RwLock<Pal> = std::sync::RwLock::new(Pal::DARK);

/// A copy of the live palette; cheap enough to call per element.
fn pal() -> Pal {
    *PAL.read().unwrap_or_else(|e| e.into_inner())
}

/// Recolour the app from settings. Called at boot, and again whenever the accent or theme chip
/// is clicked, before the window is told to redraw.
fn set_palette(s: &Settings) {
    let mut p = if s.theme.is_light() { Pal::LIGHT } else { Pal::DARK };
    p.accent = s.accent.rgb();
    if let Ok(mut w) = PAL.write() {
        *w = p;
    }
}

/// The accent at a given opacity (`0x26` ≈ 15%), for tints that should follow the accent.
fn accent_alpha(a: u32) -> u32 {
    (pal().accent << 8) | (a & 0xff)
}

// ───────────────────────────── state ─────────────────────────────

#[derive(Clone, Copy, PartialEq)]
enum Phase {
    Idle,
    Fetching,
    /// Videos loaded; user is choosing which to download.
    Review,
    Running,
}

#[derive(Clone, Copy, PartialEq)]
enum Tab {
    Downloads,
    History,
    /// Playlists on a timer: new songs land in the music folder by themselves.
    Watching,
    /// Every knob, on its own screen — the queue stays a queue.
    Settings,
}

// Tab switching as real key bindings rather than a key handler: the text input has focus, so a
// handler on the root element never sees Ctrl+H.
gpui::actions!(
    ytgrab,
    [ToggleHistory, ShowDownloads, ShowHistory, ShowWatching, ShowSettings]
);

/// What a watched-playlist check reports back to the UI once its fetch has finished.
enum WatchMsg {
    /// The playlist's name and everything it currently holds.
    Read(Vec<Item>),
    /// The link could not be read.
    Failed(String),
}

enum ToolsState {
    Checking,
    Ready,
    NeedSetup,
    Installing { label: String, p: f32 },
    Failed(String),
}

enum ToolMsg {
    Detected(Found),
    Installing(String, f32),
    Failed(String),
    /// A newer yt-dlp release exists; carries its version.
    Outdated(String),
    /// The update ran; carries yt-dlp's version line. Clears the chip.
    Updated(String),
    /// The update failed; carries the reason. The chip stays so it can be tried again.
    UpdateFailed(String),
}

#[derive(Default, Clone, Copy)]
struct Stats {
    total: usize,
    done: usize,
    failed: usize,
    cancelled: usize,
    overall: f32,
}

struct Downloader {
    input: Entity<TextInput>,
    scroll: UniformListScrollHandle,
    hist_scroll: UniformListScrollHandle,
    settings: Settings,
    show_advanced: bool,
    tab: Tab,

    tools: Found,
    tools_state: ToolsState,
    setup_skipped: bool,

    items: Vec<Item>,
    stats: Stats,
    history: Vec<history::Entry>,

    phase: Phase,
    cancelling: bool,
    fatal: bool,
    status: String,
    ctl: Option<Arc<Control>>,
    fetch_errors: Vec<String>,

    clip_offer: Option<Vec<String>>,
    last_clip: String,
    window_active: bool,

    /// Bumped once per session; anything arriving from an older session is dropped.
    gen: u64,
    /// Output folder the current session was started with. History records this rather than
    /// live settings, which the user can change while a download is running.
    session_dir: PathBuf,
    /// Off-thread, coalesced `settings.json` writer.
    saver: settings::Saver,
    /// Newer yt-dlp version found by the launch-time check, shown on the update chip.
    outdated: Option<String>,
    /// Where each finished video landed, by video id. The engine only knows it at the end, and
    /// "Open folder" needs the file, not the folder it might be in.
    saved: HashMap<String, PathBuf>,
    thumbs: thumbs::Pool,

    /// Playlists checked on a timer: anything new in them is queued without being asked about.
    watches: Vec<watch::Watch>,
    /// The watch whose playlist is being read right now, if any.
    watch_busy: Option<String>,
    /// One line about the last check, shown on the Watching tab.
    watch_note: String,
    /// Set by "Get all": the next read of that playlist queues everything in it.
    watch_all: bool,
    /// The watch whose download is running, so its songs are marked seen as they land.
    watch_active: Option<String>,

    /// When the last frame's smoothing step ran; the step is capped at `anim::MAX_DT`.
    last_frame: Instant,
    /// Eased copy of `stats.overall`, drawn by the summary bar.
    overall_shown: f32,
    /// Hover amount on the main button (0..1), and where it is heading.
    primary_hover: f32,
    primary_hover_target: f32,
}

impl Downloader {
    fn new(cx: &mut Context<Self>) -> Self {
        let input =
            cx.new(|cx| TextInput::new(cx, "Paste one or more YouTube video or playlist links"));
        cx.subscribe(&input, |this, _, ev: &InputEvent, cx| this.on_input_event(ev, cx)).detach();
        let settings = Settings::load();
        set_palette(&settings);
        Self {
            input,
            scroll: UniformListScrollHandle::new(),
            hist_scroll: UniformListScrollHandle::new(),
            session_dir: settings.out_dir.clone(),
            saver: settings::Saver::new(),
            outdated: None,
            saved: HashMap::new(),
            settings,
            show_advanced: false,
            tab: Tab::Downloads,
            tools: Found::default(),
            tools_state: ToolsState::Checking,
            setup_skipped: false,
            items: Vec::new(),
            stats: Stats::default(),
            history: history::load(),
            phase: Phase::Idle,
            cancelling: false,
            fatal: false,
            status: "Paste a video or playlist link.".into(),
            ctl: None,
            fetch_errors: Vec::new(),
            clip_offer: None,
            last_clip: String::new(),
            window_active: true,
            gen: 0,
            thumbs: thumbs::Pool::new(),
            watches: watch::load(),
            watch_busy: None,
            watch_note: String::new(),
            watch_all: false,
            watch_active: None,
            last_frame: Instant::now(),
            overall_shown: 0.0,
            primary_hover: 0.0,
            primary_hover_target: 0.0,
        }
    }

    /// Kick off tool detection and the clipboard watcher.
    fn boot(&mut self, cx: &mut Context<Self>) {
        self.run_detect(cx);
        // Thumbnails arrive one per video, keyed by id, and only for rows actually rendered.
        let thumbs = self.thumbs.results();
        Self::pump(cx, thumbs, Self::on_thumb);
        // Once a day, ask GitHub whether yt-dlp has moved on. Off the UI thread, and skipped
        // entirely until the tool is actually installed.
        let (tx, rx) = async_channel::unbounded();
        std::thread::spawn(move || {
            let now = util::now_secs();
            if let Some(v) = tools::newer_ytdlp(now) {
                let _ = tx.send_blocking(ToolMsg::Outdated(v));
            }
        });
        Self::pump(cx, rx, Self::on_tool_msg);
        cx.spawn(async move |this, cx| loop {
            cx.background_executor().timer(Duration::from_millis(1500)).await;
            if this.update(cx, |this, cx| this.poll_clipboard(cx)).is_err() {
                break;
            }
        })
        .detach();
        // Watched playlists: the launch check runs once the tools are known to be there (the
        // detect result calls back into `check_watches`), and the timer takes it from there.
        cx.spawn(async move |this, cx| loop {
            cx.background_executor().timer(Duration::from_secs(60)).await;
            if this.update(cx, |this, cx| this.check_watches(cx)).is_err() {
                break;
            }
        })
        .detach();
    }

    /// Drain a channel into the UI: one burst of messages = one re-render.
    fn pump<T: Send + 'static>(
        cx: &mut Context<Self>,
        rx: async_channel::Receiver<T>,
        apply: fn(&mut Self, T, &mut Context<Self>),
    ) {
        cx.spawn(async move |this, cx| {
            while let Ok(first) = rx.recv().await {
                let mut batch = vec![first];
                while let Ok(m) = rx.try_recv() {
                    batch.push(m);
                }
                let res = this.update(cx, |this, cx| {
                    for m in batch {
                        apply(this, m, cx);
                    }
                    this.recompute();
                    cx.notify();
                });
                if res.is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    // ── derived state ──

    fn needs_setup(&self) -> bool {
        !matches!(self.tools_state, ToolsState::Ready)
    }

    fn selected_count(&self) -> usize {
        self.items.iter().filter(|i| i.selected).count()
    }

    fn recompute(&mut self) {
        let mut s = Stats::default();
        let mut sum = 0.0f32;
        for it in self.items.iter().filter(|i| i.selected) {
            s.total += 1;
            match it.status {
                Status::Done | Status::Skipped => {
                    s.done += 1;
                    sum += 1.0;
                }
                Status::Failed(_) => s.failed += 1,
                Status::Cancelled => s.cancelled += 1,
                Status::Active | Status::Merging => sum += it.progress,
                Status::Queued => {}
            }
        }
        s.overall = if s.total > 0 { sum / s.total as f32 } else { 0.0 };
        self.stats = s;
    }

    /// Advance every state-based animation by one frame and, if anything is still moving,
    /// ask for the next frame. Called at the top of `render`, before any widget reads
    /// `shown` / `overall_shown` / `primary_hover`.
    ///
    /// The time-based effects (fades, pulses, the sweeping bar) run inside the element tree and
    /// drive themselves; only values that *chase a moving target* need this step.
    fn step_animations(&mut self, window: &mut Window) {
        let now = Instant::now();
        let dt = now.duration_since(self.last_frame).as_secs_f32().min(anim::MAX_DT);
        self.last_frame = now;
        let on = self.settings.animations;
        let mut moving = false;

        for it in &mut self.items {
            let target = bar_target(it);
            it.shown = if on {
                util::smooth(it.shown, target, anim::BAR_TAU, dt)
            } else {
                target
            };
            moving |= (it.shown - target).abs() > 0.001;
        }

        let target = self.stats.overall;
        self.overall_shown =
            if on { util::smooth(self.overall_shown, target, anim::BAR_TAU, dt) } else { target };
        moving |= (self.overall_shown - target).abs() > 0.001;

        let target = self.primary_hover_target;
        self.primary_hover =
            if on { util::smooth(self.primary_hover, target, anim::HOVER_TAU, dt) } else { target };
        moving |= (self.primary_hover - target).abs() > 0.001;

        if moving {
            window.request_animation_frame();
        }
    }

    fn cfg(&self) -> Cfg {
        let st = &self.settings;
        Cfg {
            dir: st.out_dir.clone(),
            quality: st.quality,
            format: st.format,
            parallel: st.parallel,
            subtitles: st.subtitles,
            sub_langs: st.sub_langs,
            embed_meta: st.embed_meta,
            archive: st.use_archive.then(|| tools::data_dir().join("archive.txt")),
            cookies: st.cookies,
            limit: st.limit,
            sponsorblock: st.sponsorblock,
            tools: self.tools.clone(),
            engine: st.engine,
            grab: self.tools.grab.clone(),
        }
    }

    fn entries(&self, keep: impl Fn(&Item) -> bool) -> Vec<Entry> {
        self.items
            .iter()
            .enumerate()
            .filter(|(_, it)| keep(it))
            .map(|(idx, it)| Entry {
                idx,
                id: it.id.clone(),
                title: it.title.clone(),
                // Without playlist folders every video lands in one directory, so the playlist
                // name stops being part of where it goes — but keeps its numbering.
                playlist: if self.settings.playlist_folders {
                    it.playlist.clone()
                } else {
                    None
                },
                pos: it.pos,
                pad: it.pad,
                secs: util::duration_secs(&it.duration),
                force: false,
            })
            .collect()
    }

    /// What "Open folder" shows: the file itself when exactly one video finished, otherwise the
    /// folder they went into. Both come from the session the download ran in, not from settings
    /// the user may have changed since.
    fn result_target(&self) -> PathBuf {
        let done: Vec<&Item> = self
            .items
            .iter()
            .filter(|i| i.selected && matches!(i.status, Status::Done | Status::Skipped))
            .collect();
        if done.len() == 1 {
            if let Some(path) = self.saved.get(&done[0].id) {
                return path.clone();
            }
        }
        let first = done.first().and_then(|i| i.playlist.clone());
        if first.is_some() && done.iter().all(|i| i.playlist == first) {
            engine::target_dir(&self.session_dir, first.as_deref())
        } else {
            self.session_dir.clone()
        }
    }

    /// Change a setting (only between sessions) and persist it.
    fn edit(&mut self, cx: &mut Context<Self>, f: impl FnOnce(&mut Settings)) {
        if !matches!(self.phase, Phase::Idle | Phase::Review) {
            return;
        }
        f(&mut self.settings);
        // The accent and the light/dark switch repaint everything, so the table is rebuilt
        // before the next frame is drawn rather than at the next restart.
        set_palette(&self.settings);
        self.saver.submit(self.settings.clone());
        cx.notify();
    }

    // ── watching playlists ──

    /// Put the playlist in the link box on the watch list.
    fn watch_current(&mut self, cx: &mut Context<Self>) {
        let text = self.input.read(cx).text().to_string();
        let url = util::split_urls(&text)
            .into_iter()
            .find(|u| u.contains("list=") || u.contains("/playlist"));
        let Some(url) = url else {
            self.watch_note = "Paste a playlist link in the box above first.".into();
            cx.notify();
            return;
        };
        if !watch::add(&mut self.watches, &url) {
            self.watch_note = "That playlist is already on the list.".into();
            cx.notify();
            return;
        }
        watch::save(&self.watches);
        self.watch_note = "Saved. Checking what's in it now…".into();
        // Read it straight away so the row gets a real name and a baseline.
        self.watch_all = false;
        self.check_one(&url, cx);
    }

    /// Check every watch whose interval has come round.
    fn check_watches(&mut self, cx: &mut Context<Self>) {
        if self.watch_busy.is_some() || self.phase != Phase::Idle || self.needs_setup() {
            return;
        }
        let mins = self.settings.watch_minutes;
        if mins == 0 {
            return;
        }
        let url = watch::due(&self.watches, u64::from(mins) * 60, util::now_secs());
        if let Some(url) = url {
            self.check_one(&url, cx);
        }
    }

    /// Read one playlist on a thread of its own; the result comes back through `on_watch_msg`.
    fn check_one(&mut self, url: &str, cx: &mut Context<Self>) {
        if self.watch_busy.is_some() || self.needs_setup() {
            return;
        }
        self.watch_busy = Some(url.to_string());
        self.watch_note = format!("Reading {}…", self.watch_label(url));
        let cfg = self.cfg();
        let url = url.to_string();
        let (tx, rx) = async_channel::unbounded();
        std::thread::spawn(move || {
            // The fetch runs on its own channel so a watch check never disturbs a download.
            let (etx, erx) = async_channel::unbounded::<Envelope>();
            let ctl = Arc::new(Control::default());
            let inner = ctl.clone();
            std::thread::spawn(move || engine::run_session(Job::Fetch(vec![url]), cfg, inner, 0, etx));
            let mut items = Vec::new();
            let mut err = None;
            while let Ok(env) = erx.recv_blocking() {
                match env.msg {
                    Msg::Items(mut found) => items.append(&mut found),
                    Msg::FetchError(e) => err = Some(e),
                    Msg::FetchDone => break,
                    _ => {}
                }
            }
            let msg = if items.is_empty() {
                WatchMsg::Failed(err.unwrap_or_else(|| "that playlist looks empty".into()))
            } else {
                WatchMsg::Read(items)
            };
            let _ = tx.send_blocking(msg);
        });
        Self::pump(cx, rx, Self::on_watch_msg);
        cx.notify();
    }

    fn watch_label(&self, url: &str) -> String {
        self.watches
            .iter()
            .find(|w| w.url == url)
            .map(|w| {
                if w.title.is_empty() {
                    url.to_string()
                } else {
                    w.title.clone()
                }
            })
            .unwrap_or_else(|| url.to_string())
    }

    fn on_watch_msg(&mut self, msg: WatchMsg, cx: &mut Context<Self>) {
        let Some(url) = self.watch_busy.take() else { return };
        let now = util::now_secs();
        let label = self.watch_label(&url);
        match msg {
            WatchMsg::Failed(e) => {
                // Checked anyway: a broken link should not be retried every minute.
                watch::record(&mut self.watches, &url, "", &[], now);
                watch::save(&self.watches);
                self.watch_note = format!("{label}: {e}");
            }
            WatchMsg::Read(items) => {
                let title = items.iter().find_map(|i| i.playlist.clone()).unwrap_or_default();
                let ids: Vec<String> = items.iter().map(|i| i.id.clone()).collect();
                let (seen, untouched) = self
                    .watches
                    .iter()
                    .find(|w| w.url == url)
                    .map(|w| (w.seen.clone(), w.checked == 0 && w.seen.is_empty()))
                    .unwrap_or_default();
                let want_all = std::mem::replace(&mut self.watch_all, false);
                // The first read only notes what is already there, unless the user asked for it
                // all: a playlist someone has been curating for years is not 900 downloads.
                let baseline = untouched && !want_all;
                let mut fresh: Vec<Item> = items
                    .into_iter()
                    .filter(|i| baseline || !seen.contains(&i.id))
                    .collect();
                if baseline {
                    watch::record(&mut self.watches, &url, &title, &ids, now);
                    watch::save(&self.watches);
                    self.watch_note = format!(
                        "{}: {} song{} on the list from now on. Nothing queued yet.",
                        if title.is_empty() { &label } else { &title },
                        ids.len(),
                        if ids.len() == 1 { "" } else { "s" }
                    );
                } else if fresh.is_empty() {
                    watch::record(&mut self.watches, &url, &title, &[], now);
                    watch::save(&self.watches);
                    self.watch_note = format!(
                        "{}: nothing new.",
                        if title.is_empty() { &label } else { &title }
                    );
                } else {
                    watch::record(&mut self.watches, &url, &title, &[], now);
                    watch::save(&self.watches);
                    self.watch_note = format!(
                        "{}: {} new — downloading.",
                        if title.is_empty() { &label } else { &title },
                        fresh.len()
                    );
                    for it in &mut fresh {
                        it.selected = true;
                        it.status = Status::Queued;
                    }
                    self.items = fresh;
                    self.stats = Stats::default();
                    self.saved.clear();
                    self.tab = Tab::Downloads;
                    // Recorded per song once it lands, so a failure is retried next check.
                    self.watch_active = Some(url);
                    self.begin_download(cx);
                }
            }
        }
        cx.notify();
    }

    /// Queue everything a watch already holds — the deliberate "give me the whole playlist".
    fn watch_get_all(&mut self, url: &str, cx: &mut Context<Self>) {
        if let Some(w) = self.watches.iter_mut().find(|w| w.url == url) {
            w.seen.clear();
            w.checked = 0;
        }
        self.watch_all = true;
        self.check_one(url, cx);
    }

    fn watch_remove(&mut self, url: &str, cx: &mut Context<Self>) {
        self.watches.retain(|w| w.url != url);
        watch::save(&self.watches);
        self.watch_note = "Removed. Its songs stay where they are.".into();
        cx.notify();
    }

    fn watch_pause(&mut self, url: &str, cx: &mut Context<Self>) {
        if let Some(w) = self.watches.iter_mut().find(|w| w.url == url) {
            w.enabled = !w.enabled;
        }
        watch::save(&self.watches);
        cx.notify();
    }

    /// Delete half-finished files from the partials folder.
    fn sweep_partials(&mut self, cx: &mut Context<Self>) {
        let root = self.settings.out_dir.clone();
        let (files, bytes) = std::thread::spawn(move || engine::clean_partials(&root))
            .join()
            .unwrap_or((0, 0));
        self.status = if files == 0 {
            "No leftover files to clean up.".into()
        } else {
            format!(
                "Cleaned up {files} leftover file{} ({:.1} MB).",
                if files == 1 { "" } else { "s" },
                bytes as f64 / 1_048_576.0
            )
        };
        cx.notify();
    }

    fn run_detect(&mut self, cx: &mut Context<Self>) {
        self.tools_state = ToolsState::Checking;
        let (tx, rx) = async_channel::unbounded();
        std::thread::spawn(move || {
            let _ = tx.send_blocking(ToolMsg::Detected(tools::detect()));
        });
        Self::pump(cx, rx, Self::on_tool_msg);
    }

    fn run_install(&mut self, cx: &mut Context<Self>) {
        let missing = self.tools.missing();
        if missing.is_empty() {
            return;
        }
        self.tools_state = ToolsState::Installing { label: "Starting…".into(), p: 0.0 };
        let (tx, rx) = async_channel::unbounded();
        std::thread::spawn(move || {
            let n = missing.len();
            for (i, tool) in missing.iter().enumerate() {
                let label = format!("Downloading {} ({}/{})", tool.label(), i + 1, n);
                let last = std::cell::Cell::new(-1.0f32);
                let report = |p: f32| {
                    if p - last.get() >= 0.01 || p >= 1.0 {
                        last.set(p);
                        let _ = tx.send_blocking(ToolMsg::Installing(label.clone(), p));
                    }
                };
                if let Err(e) = tools::install(*tool, &report) {
                    let _ = tx.send_blocking(ToolMsg::Failed(format!("{}: {e}", tool.label())));
                    return;
                }
            }
            let _ = tx.send_blocking(ToolMsg::Detected(tools::detect()));
        });
        Self::pump(cx, rx, Self::on_tool_msg);
    }

    fn run_update(&mut self, cx: &mut Context<Self>) {
        self.status = "Updating yt-dlp…".into();
        self.fatal = false;
        let found = self.tools.clone();
        let (tx, rx) = async_channel::unbounded();
        std::thread::spawn(move || match tools::update_ytdlp(&found) {
            Ok(line) => {
                let _ = tx.send_blocking(ToolMsg::Updated(line));
                // Re-detect so the version the app reports is the one on disk.
                let _ = tx.send_blocking(ToolMsg::Detected(tools::detect()));
            }
            Err(line) => {
                let _ = tx.send_blocking(ToolMsg::UpdateFailed(line));
            }
        });
        Self::pump(cx, rx, Self::on_tool_msg);
        cx.notify();
    }

    fn on_tool_msg(&mut self, msg: ToolMsg, cx: &mut Context<Self>) {
        match msg {
            ToolMsg::Detected(found) => {
                let ok = found.ready() && (found.deno.is_some() || self.setup_skipped);
                self.tools = found;
                self.tools_state = if ok { ToolsState::Ready } else { ToolsState::NeedSetup };
                // Tools are known now, which is what a watch check was waiting for.
                if ok && !self.watches.is_empty() {
                    if self.settings.watch_on_launch {
                        self.check_watches(cx);
                    }
                }
            }
            ToolMsg::Installing(label, p) => self.tools_state = ToolsState::Installing { label, p },
            ToolMsg::Failed(e) => self.tools_state = ToolsState::Failed(e),
            ToolMsg::Outdated(v) => {
                logfile::line(&format!("update: yt-dlp {v} available"));
                self.outdated = Some(v);
            }
            ToolMsg::Updated(line) => {
                logfile::line(&format!("update: yt-dlp updated ({line})"));
                self.outdated = None;
            }
            ToolMsg::UpdateFailed(line) => {
                logfile::line(&format!("update: failed ({line})"));
            }
        }
    }

    // ── input + clipboard ──

    fn on_input_event(&mut self, ev: &InputEvent, cx: &mut Context<Self>) {
        match ev {
            InputEvent::Submit => match self.phase {
                Phase::Idle => self.start(cx),
                Phase::Review => self.begin_download(cx),
                _ => {}
            },
            InputEvent::Changed => {
                self.clip_offer = None;
                cx.notify();
            }
            InputEvent::Pasted => {
                let text = self.input.read(cx).text().to_string();
                if self.settings.auto_start && self.phase == Phase::Idle && util::only_urls(&text) {
                    self.start(cx);
                }
            }
        }
    }

    fn set_input(&mut self, text: &str, cx: &mut Context<Self>) {
        self.input.update(cx, |input, cx| input.set_text(text, cx));
    }

    fn poll_clipboard(&mut self, cx: &mut Context<Self>) {
        if !self.settings.watch_clipboard
            || self.phase != Phase::Idle
            || self.tab != Tab::Downloads
            || self.needs_setup()
        {
            return;
        }
        let Some(text) = cx.read_from_clipboard().and_then(|i| i.text()) else { return };
        let text = text.trim().to_string();
        if text == self.last_clip {
            return;
        }
        self.last_clip = text.clone();
        let urls = util::split_urls(&text);
        let all_youtube = !urls.is_empty() && urls.iter().all(|u| util::is_youtube(u));
        let current = self.input.read(cx).text().to_string();
        if all_youtube && util::only_urls(&text) && util::split_urls(&current) != urls {
            self.clip_offer = Some(urls);
            cx.notify();
        }
    }

    fn accept_offer(&mut self, cx: &mut Context<Self>) {
        if let Some(urls) = self.clip_offer.take() {
            self.set_input(&urls.join(" "), cx);
            self.start(cx);
        }
    }

    /// The Paste button: replace the whole field with the clipboard.
    fn paste_button(&mut self, cx: &mut Context<Self>) {
        if self.phase != Phase::Idle {
            return;
        }
        let Some(text) = cx.read_from_clipboard().and_then(|i| i.text()) else { return };
        self.last_clip = text.trim().to_string();
        self.clip_offer = None;
        self.set_input(&text, cx);
        if self.settings.auto_start && util::only_urls(&text) {
            self.start(cx);
        }
    }

    // ── sessions ──

    fn launch(&mut self, job: Job, phase: Phase, cx: &mut Context<Self>) {
        let ctl = Arc::new(Control::default());
        self.ctl = Some(ctl.clone());
        self.phase = phase;
        self.cancelling = false;
        self.fatal = false;
        if self.settings.use_archive {
            let _ = fs::create_dir_all(tools::data_dir());
        }
        let cfg = self.cfg();
        self.session_dir = cfg.dir.clone();
        // A fresh session id: anything the previous session still has in flight is ignored.
        self.gen += 1;
        let session = self.gen;
        engine::track(&ctl);
        let (tx, rx) = async_channel::unbounded::<Envelope>();
        std::thread::spawn(move || engine::run_session(job, cfg, ctl, session, tx));
        Self::pump(cx, rx, Self::on_engine_msg);
        cx.notify();
    }

    fn start(&mut self, cx: &mut Context<Self>) {
        if self.phase != Phase::Idle || self.needs_setup() {
            return;
        }
        let text = self.input.read(cx).text().to_string();
        let urls = util::split_urls(&text);
        if urls.is_empty() {
            self.fatal = !text.trim().is_empty();
            self.status = if self.fatal {
                "That doesn't look like a link.".into()
            } else {
                "Paste a link first.".into()
            };
            cx.notify();
            return;
        }
        self.clip_offer = None;
        self.items.clear();
        self.stats = Stats::default();
        self.fetch_errors.clear();
        self.status = if urls.len() > 1 {
            format!("Fetching info for {} links…", urls.len())
        } else {
            "Fetching info…".into()
        };
        self.launch(Job::Fetch(urls), Phase::Fetching, cx);
    }

    fn begin_download(&mut self, cx: &mut Context<Self>) {
        let entries = self.entries(|it| it.selected);
        if entries.is_empty() {
            self.status = "Select at least one video.".into();
            cx.notify();
            return;
        }
        for e in &entries {
            let it = &mut self.items[e.idx];
            it.status = Status::Queued;
            it.progress = 0.0;
        }
        self.status = format!(
            "Downloading {} video{}…",
            entries.len(),
            if entries.len() == 1 { "" } else { "s" }
        );
        self.recompute();
        self.launch(Job::Download(entries), Phase::Running, cx);
    }

    fn cancel(&mut self, cx: &mut Context<Self>) {
        if let Some(ctl) = &self.ctl {
            self.cancelling = true;
            self.status = "Cancelling…".into();
            ctl.cancel();
            cx.notify();
        }
    }

    /// Leave the review screen without downloading.
    fn discard(&mut self, cx: &mut Context<Self>) {
        if let Some(ctl) = &self.ctl {
            ctl.cancel(); // stops anything a session still has in flight
        }
        self.items.clear();
        self.stats = Stats::default();
        self.phase = Phase::Idle;
        self.status = "Paste a video or playlist link.".into();
        cx.notify();
    }

    fn retry(&mut self, cx: &mut Context<Self>) {
        if self.phase != Phase::Idle {
            return;
        }
        let entries = self.entries(|it| {
            it.selected && matches!(it.status, Status::Failed(_) | Status::Cancelled)
        });
        if entries.is_empty() {
            return;
        }
        for e in &entries {
            let it = &mut self.items[e.idx];
            it.status = Status::Queued;
            it.progress = 0.0;
        }
        self.status = "Retrying…".into();
        self.recompute();
        self.launch(Job::Download(entries), Phase::Running, cx);
    }

    /// One row, retried on its own.
    fn retry_one(&mut self, ix: usize, cx: &mut Context<Self>) {
        if self.phase != Phase::Idle {
            return;
        }
        let Some(mut entry) = self.item_entry(ix) else { return };
        entry.force = true;
        let it = &mut self.items[ix];
        it.status = Status::Queued;
        it.progress = 0.0;
        self.status = if self.settings.use_archive {
            "Retrying — skip-downloaded is ignored for this one.".into()
        } else {
            "Retrying…".into()
        };
        self.recompute();
        self.launch(Job::Download(vec![entry]), Phase::Running, cx);
    }

    /// Drop one row. Only between sessions: the engine addresses rows by index.
    fn remove_item(&mut self, ix: usize, cx: &mut Context<Self>) {
        if self.phase != Phase::Idle || ix >= self.items.len() {
            return;
        }
        self.items.remove(ix);
        self.recompute();
        self.status = if self.items.is_empty() {
            "Paste a video or playlist link.".into()
        } else {
            format!("{} video{} in the queue.", self.items.len(), if self.items.len() == 1 { "" } else { "s" })
        };
        cx.notify();
    }

    fn item_entry(&self, ix: usize) -> Option<Entry> {
        self.items.get(ix).map(|it| Entry {
            idx: ix,
            id: it.id.clone(),
            title: it.title.clone(),
            playlist: it.playlist.clone(),
            pos: it.pos,
            pad: it.pad,
            secs: util::duration_secs(&it.duration),
            force: false,
        })
    }

    /// Everything a bug report needs, on the clipboard: versions, tool paths, the log tail.
    fn copy_diagnostics(&mut self, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(diagnostics(&self.tools, &self.settings)));
        self.status = format!("Diagnostics copied (log: {}).", logfile::path().display());
        cx.notify();
    }

    fn on_thumb(&mut self, (id, path): (String, PathBuf), _cx: &mut Context<Self>) {
        if let Some(it) = self.items.iter_mut().find(|it| it.id == id) {
            it.thumb = Some(path);
        }
    }

    fn on_engine_msg(&mut self, env: Envelope, cx: &mut Context<Self>) {
        if env.session != self.gen {
            return; // a session that has since been replaced
        }
        match env.msg {
            Msg::Items(items) => {
                self.items.extend(items);
                self.status = format!("Found {} videos…", self.items.len());
            }
            Msg::FetchError(e) => self.fetch_errors.push(e),
            Msg::FetchDone => {
                if self.cancelling {
                    self.phase = Phase::Idle;
                    self.items.clear();
                    self.status = "Cancelled.".into();
                    return;
                }
                if self.items.is_empty() {
                    self.phase = Phase::Idle;
                    self.fatal = true;
                    self.status = self
                        .fetch_errors
                        .last()
                        .cloned()
                        .unwrap_or_else(|| "No videos found at that link.".into());
                    return;
                }
                let failed = self.fetch_errors.len();
                if self.items.len() == 1 || !self.settings.review_playlists {
                    self.begin_download(cx);
                } else {
                    self.phase = Phase::Review;
                    self.status = "Choose what to download.".into();
                }
                if failed > 0 {
                    self.status.push_str(&format!(
                        "  ({} link{} couldn't be read: {})",
                        failed,
                        if failed == 1 { "" } else { "s" },
                        self.fetch_errors.last().cloned().unwrap_or_default()
                    ));
                }
            }
            Msg::Status(i, st) => {
                let mut record: Option<history::Entry> = None;
                // Read before the mutable borrow below: the engine sends `Saved` first, so the
                // file is already known by the time the row reaches Done.
                let saved = self
                    .items
                    .get(i)
                    .map(|it| it.id.clone())
                    .and_then(|id| self.saved.get(&id).cloned());
                if let Some(it) = self.items.get_mut(i) {
                    match &st {
                        Status::Done | Status::Skipped => it.progress = 1.0,
                        Status::Merging => it.progress = 0.99,
                        Status::Active => {
                            it.progress = 0.0;
                            it.speed.clear();
                            it.eta.clear();
                        }
                        _ => {}
                    }
                    if st == Status::Done {
                        record = Some(history::Entry {
                            id: it.id.clone(),
                            title: it.title.clone(),
                            folder: engine::target_dir(
                                &self.session_dir,
                                if self.settings.playlist_folders {
                                    it.playlist.as_deref()
                                } else {
                                    None
                                },
                            ),
                            path: saved,
                            when: util::now_secs(),
                        });
                    }
                    it.status = st;
                }
                if let Some(e) = record {
                    history::append(&e);
                    self.history.insert(0, e);
                    self.history.truncate(history::SHOW);
                }
            }
            Msg::Note(idx, note) => {
                if let Some(it) = self.items.get_mut(idx) {
                    it.note = note;
                }
            }
            Msg::Saved { idx, path } => {
                if let Some(id) = self.items.get(idx).map(|it| it.id.clone()) {
                    self.saved.insert(id, path);
                }
            }
            Msg::Progress { idx, p, speed, eta } => {
                if let Some(it) = self.items.get_mut(idx) {
                    if it.status != Status::Merging {
                        it.progress = p;
                        it.speed = speed;
                        it.eta = eta;
                    }
                }
            }
            Msg::Finished => {
                self.phase = Phase::Idle;
                if self.cancelling {
                    for it in &mut self.items {
                        if it.selected
                            && matches!(it.status, Status::Queued | Status::Active | Status::Merging)
                        {
                            it.status = Status::Cancelled;
                        }
                    }
                }
                self.recompute();
                let skipped =
                    self.items.iter().filter(|i| i.selected && i.status == Status::Skipped).count();
                self.status = if self.cancelling {
                    "Cancelled. Partial downloads resume if you retry.".into()
                } else if self.stats.failed > 0 {
                    self.fatal = true;
                    format!("Finished: {} done, {} failed.", self.stats.done, self.stats.failed)
                } else if skipped > 0 {
                    format!(
                        "Done. {} downloaded, {} already in archive.",
                        self.stats.done - skipped,
                        skipped
                    )
                } else {
                    format!("All done. Saved to {}", self.settings.out_dir.display())
                };
                if self.settings.notify_done && !self.window_active && !self.cancelling {
                    notify::send("ytgrab: downloads finished", &self.status);
                }
                // Only now is the history file worth rewriting.
                history::trim(self.settings.history_limit);
                // A watched playlist counts a song as delivered only once it has landed, so a
                // failure is picked up again by the next check.
                if let Some(url) = self.watch_active.take() {
                    let ids: Vec<String> = self
                        .items
                        .iter()
                        .filter(|i| matches!(i.status, Status::Done | Status::Skipped))
                        .map(|i| i.id.clone())
                        .collect();
                    watch::record(&mut self.watches, &url, "", &ids, util::now_secs());
                    watch::save(&self.watches);
                }
                if self.settings.open_when_done && !self.cancelling && self.stats.failed == 0 {
                    let done = self
                        .items
                        .iter()
                        .filter(|i| i.selected && matches!(i.status, Status::Done | Status::Skipped))
                        .count();
                    if done > 0 {
                        util::open_file(&self.result_target());
                    }
                }
            }
        }
    }

    fn toggle_item(&mut self, ix: usize, cx: &mut Context<Self>) {
        if self.phase != Phase::Review {
            return;
        }
        if let Some(it) = self.items.get_mut(ix) {
            it.selected = !it.selected;
            cx.notify();
        }
    }

    fn select_all(&mut self, on: bool, cx: &mut Context<Self>) {
        for it in &mut self.items {
            it.selected = on;
        }
        cx.notify();
    }

    fn pick_folder(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: None,
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = rx.await {
                if let Some(p) = paths.into_iter().next() {
                    this.update(cx, |this, cx| this.edit(cx, |s| s.out_dir = p)).ok();
                }
            }
        })
        .detach();
    }

    fn reset_archive(&mut self, cx: &mut Context<Self>) {
        let path = tools::data_dir().join("archive.txt");
        self.status = match fs::remove_file(&path) {
            Ok(()) => "Download archive cleared: everything can be downloaded again.".into(),
            Err(_) => "The download archive is already empty.".into(),
        };
        cx.notify();
    }

    fn redownload(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(entry) = self.history.get(ix) else { return };
        let url = entry.url();
        self.tab = Tab::Downloads;
        if self.phase != Phase::Idle {
            self.status = "Wait for the current session to finish first.".into();
            cx.notify();
            return;
        }
        self.set_input(&url, cx);
        self.start(cx);
        if self.settings.use_archive {
            // yt-dlp consults the archive and quietly skips, so say so up front instead of
            // letting the button look broken.
            self.status.push_str(
                "  Skip-downloaded is on: a video you already have will be skipped. \
                 Turn it off under More options to force a fresh copy.",
            );
        }
        cx.notify();
    }

    /// Switch tabs. History is re-read from disk on entry so entries written by an earlier run
    /// show up without a restart.
    fn set_tab(&mut self, tab: Tab, cx: &mut Context<Self>) {
        if tab == Tab::History {
            self.history = history::load();
        }
        self.tab = tab;
        cx.notify();
    }

    fn clear_history(&mut self, cx: &mut Context<Self>) {
        history::clear();
        self.history.clear();
        cx.notify();
    }

    /// Escape cancels a running session or leaves the review screen. Tab switching is bound as
    /// actions (`ToggleHistory`, `ShowDownloads`, `ShowHistory`) because the text input holds
    /// focus and swallows key handlers on the root element.
    fn on_key(&mut self, ev: &KeyDownEvent, cx: &mut Context<Self>) {
        if self.needs_setup() || ev.keystroke.key != "escape" {
            return;
        }
        match self.phase {
            Phase::Fetching | Phase::Running => self.cancel(cx),
            Phase::Review => self.discard(cx),
            Phase::Idle => {}
        }
    }
}

impl Focusable for Downloader {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.input.read(cx).focus_handle.clone()
    }
}

impl Drop for Downloader {
    fn drop(&mut self) {
        if let Some(ctl) = &self.ctl {
            ctl.cancel();
        }
    }
}

// ───────────────────────────── view helpers ─────────────────────────────

fn chip(id: (&'static str, usize), label: &str, active: bool) -> Stateful<Div> {
    div()
        .id(id)
        .px_3()
        .py_1()
        .rounded_md()
        .text_sm()
        .cursor_pointer()
        .border_1()
        .border_color(if active { rgb(pal().accent) } else { rgb(pal().surface1) })
        .bg(if active { rgba(accent_alpha(0x26)) } else { rgb(pal().crust) })
        .text_color(if active { rgb(pal().accent) } else { rgb(pal().subtext) })
        .hover(|s| s.bg(rgb(pal().surface0)))
        .child(label.to_string())
}

/// An accent chip carries its colour on itself — a dot and the label in that colour, so the row
/// demonstrates what picking it does rather than describing it.
fn accent_chip(id: (&'static str, usize), a: Accent, active: bool) -> Stateful<Div> {
    div()
        .id(id)
        .flex()
        .items_center()
        .gap_2()
        .px_3()
        .py_1()
        .rounded_md()
        .text_sm()
        .cursor_pointer()
        .border_1()
        .border_color(if active { rgb(a.rgb()) } else { rgb(pal().surface1) })
        .bg(if active { rgba((a.rgb() << 8) | 0x26) } else { rgb(pal().crust) })
        .text_color(rgb(a.rgb()))
        .hover(|s| s.bg(rgb(pal().surface0)))
        .child(div().child("●"))
        .child(
            Accent::ALL
                .iter()
                .find(|(v, _)| *v == a)
                .map(|(_, name)| name.to_string())
                .unwrap_or_default(),
        )
}

fn group(label: &str, chips: Vec<Stateful<Div>>) -> Div {
    div()
        .flex()
        .items_center()
        .gap_2()
        .child(div().text_xs().text_color(rgb(pal().overlay)).child(label.to_string()))
        .children(chips)
}

fn card() -> Div {
    div().rounded_xl().bg(rgb(pal().base)).border_1().border_color(rgb(pal().surface0))
}

fn checkbox(on: bool) -> Div {
    div()
        .w(px(18.))
        .h(px(18.))
        .flex_none()
        .rounded_md()
        .border_1()
        .border_color(if on { rgb(pal().accent) } else { rgb(pal().surface1) })
        .bg(if on { rgb(pal().accent) } else { rgb(pal().crust) })
        .text_color(rgb(pal().crust))
        .text_xs()
        .flex()
        .items_center()
        .justify_center()
        .child(if on { "✓" } else { "" })
}

/// The fraction a row's bar is heading for; `Item::shown` eases toward this. Kept next to the
/// row that draws it so the two can never disagree about what "done" and "failed" mean.
fn bar_target(it: &Item) -> f32 {
    match it.status {
        Status::Done | Status::Skipped | Status::Failed(_) => 1.0,
        Status::Active | Status::Merging => it.progress.clamp(0.0, 1.0),
        _ => 0.0,
    }
}

fn progress_bar(frac: f32, color: u32, height: f32) -> Div {
    div()
        .h(px(height))
        .w_full()
        .rounded_full()
        .bg(rgb(pal().surface0))
        .child(div().h_full().w(relative(frac.clamp(0.0, 1.0))).rounded_full().bg(rgb(color)))
}

/// The text behind "Copy diagnostics".
fn diagnostics(found: &Found, settings: &Settings) -> String {
    let mut s = format!(
        "ytgrab {}\n{} {}\nlog: {}\n\n",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH,
        logfile::path().display()
    );
    for t in Tool::ALL {
        match found.get(t) {
            Some(p) => s.push_str(&format!("{}: {}\n", t.label(), p.display())),
            None => s.push_str(&format!("{}: not found\n", t.label())),
        }
    }
    s.push_str(&format!("settings: {settings:?}\n\n--- log (last 200 lines) ---\n"));
    let tail = logfile::tail(200);
    s.push_str(if tail.is_empty() { "(empty)" } else { &tail });
    s
}

fn primary_button(id: &'static str, label: String, color: u32) -> Stateful<Div> {
    // No `.hover()` here: the dim is animated from `primary_hover` by the caller, and a static
    // hover style would fight it (two opacity sources, one frame apart).
    div()
        .id(id)
        .px_4()
        .py_2()
        .rounded_lg()
        .font_weight(FontWeight::BOLD)
        .text_color(rgb(pal().crust))
        .bg(rgb(color))
        .cursor_pointer()
        .child(label)
}

impl Downloader {
    /// A group of chips for one setting. `set` writes the chosen value into Settings.
    fn opt<T: Copy + PartialEq + 'static>(
        &self,
        cx: &mut Context<Self>,
        id: &'static str,
        choices: &[(T, &'static str)],
        current: T,
        set: fn(&mut Settings, T),
    ) -> Vec<Stateful<Div>> {
        choices
            .iter()
            .enumerate()
            .map(|(i, &(value, label))| {
                chip((id, i), label, current == value).on_click(cx.listener(
                    move |this, _, _, cx| this.edit(cx, |s| set(s, value)),
                ))
            })
            .collect()
    }

    fn header(&self, cx: &mut Context<Self>) -> Div {
        let tabs = !self.needs_setup();
        div()
            .flex()
            .items_center()
            .justify_between()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(
                        img(logo_path()).w(px(36.)).h(px(36.)),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .child(div().text_xl().font_weight(FontWeight::BOLD).child("ytgrab"))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(pal().overlay))
                                    .child("Paste a link. Get the video."),
                            ),
                    ),
            )
            .when(tabs, |d| {
                d.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(chip(("tab", 0), "Downloads", self.tab == Tab::Downloads).on_click(
                            cx.listener(|this, _, _, cx| this.set_tab(Tab::Downloads, cx)),
                        ))
                        .child(
                            chip(
                                ("tab", 1),
                                &format!("History ({})", self.history.len()),
                                self.tab == Tab::History,
                            )
                            .on_click(cx.listener(|this, _, _, cx| this.set_tab(Tab::History, cx))),
                        )
                        .child(
                            chip(
                                ("tab", 2),
                                &if self.watches.is_empty() {
                                    "Watching".to_string()
                                } else {
                                    format!("Watching ({})", self.watches.len())
                                },
                                self.tab == Tab::Watching,
                            )
                            .on_click(cx.listener(|this, _, _, cx| this.set_tab(Tab::Watching, cx))),
                        )
                        .child(
                            chip(("tab", 3), "Settings", self.tab == Tab::Settings)
                                .on_click(cx.listener(|this, _, _, cx| this.set_tab(Tab::Settings, cx))),
                        )
                        .when(self.phase == Phase::Idle, |d| {
                            let label = match &self.outdated {
                                Some(v) => format!("Update yt-dlp → {v}"),
                                None => "Update yt-dlp".to_string(),
                            };
                            d.child(chip(("update", 0), &label, self.outdated.is_some()).on_click(
                                cx.listener(|this, _, _, cx| this.run_update(cx)),
                            ))
                        }),
                )
            })
    }

    fn setup_card(&self, cx: &mut Context<Self>) -> Div {
        let (headline, body) = match &self.tools_state {
            ToolsState::Checking => ("Checking your setup…", String::new()),
            ToolsState::Installing { label, .. } => ("Setting things up…", label.clone()),
            ToolsState::Failed(e) => ("Setup hit a problem", e.clone()),
            _ => (
                "One-time setup",
                "ytgrab drives a few small helper programs. They get downloaded into its own \
                 folder, nothing is installed system-wide."
                    .to_string(),
            ),
        };
        let busy = matches!(self.tools_state, ToolsState::Checking | ToolsState::Installing { .. });
        let failed = matches!(self.tools_state, ToolsState::Failed(_));

        let rows = Tool::ALL.into_iter().map(|t| {
            let found = self.tools.get(t);
            let (glyph, col) = match (found.is_some(), t.required()) {
                (true, _) => ("✓", pal().green),
                (false, true) => ("✕", pal().red),
                (false, false) => ("!", pal().yellow),
            };
            let where_ = match found {
                Some(p) if p.starts_with(tools::bin_dir()) => "managed by ytgrab".to_string(),
                Some(_) => "found on your system".to_string(),
                None if t.required() => "missing".to_string(),
                None => "missing (recommended)".to_string(),
            };
            div()
                .flex()
                .items_center()
                .gap_3()
                .py_2()
                .child(div().w(px(18.)).text_color(rgb(col)).child(glyph))
                .child(
                    div()
                        .flex_1()
                        .flex()
                        .flex_col()
                        .child(div().font_weight(FontWeight::SEMIBOLD).child(t.label()))
                        .child(div().text_xs().text_color(rgb(pal().overlay)).child(t.purpose())),
                )
                .child(div().text_xs().text_color(rgb(pal().subtext)).child(where_))
        });

        let progress = match &self.tools_state {
            ToolsState::Installing { p, .. } => *p,
            _ => 0.0,
        };

        card()
            .flex()
            .flex_col()
            .gap_3()
            .p_6()
            .child(div().text_lg().font_weight(FontWeight::BOLD).child(headline))
            .when(!body.is_empty(), |d| {
                d.child(
                    div().text_sm().text_color(rgb(if failed { pal().red } else { pal().subtext })).child(body),
                )
            })
            .child(div().flex().flex_col().children(rows))
            .when(matches!(self.tools_state, ToolsState::Installing { .. }), |d| {
                d.child(progress_bar(progress, pal().accent, 8.0))
            })
            .when(!busy, |d| {
                d.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            primary_button(
                                "setup",
                                if failed { "Try again" } else { "Set up" }.into(),
                                pal().accent,
                            )
                            .on_click(cx.listener(|this, _, _, cx| this.run_install(cx))),
                        )
                        .child(chip(("recheck", 0), "Re-check", false).on_click(cx.listener(
                            |this, _, _, cx| {
                                this.run_detect(cx);
                                cx.notify();
                            },
                        )))
                        .when(self.tools.ready(), |d| {
                            d.child(chip(("skip", 0), "Skip Deno", false).on_click(cx.listener(
                                |this, _, _, cx| {
                                    this.setup_skipped = true;
                                    this.tools_state = ToolsState::Ready;
                                    cx.notify();
                                },
                            )))
                        }),
                )
            })
    }

    fn clip_banner(&self, urls: &[String], cx: &mut Context<Self>) -> Div {
        let first = urls.first().cloned().unwrap_or_default();
        let more = urls.len().saturating_sub(1);
        div()
            .flex()
            .items_center()
            .gap_3()
            .px_4()
            .py_2()
            .rounded_xl()
            .bg(rgba(accent_alpha(0x1a)))
            .border_1()
            .border_color(rgb(pal().accent))
            .child(div().text_sm().text_color(rgb(pal().accent)).child(if more > 0 {
                format!("{} YouTube links on your clipboard", urls.len())
            } else {
                "YouTube link on your clipboard".to_string()
            }))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_sm()
                    .text_color(rgb(pal().subtext))
                    .child(first),
            )
            .child(
                primary_button("offer-go", "Download".into(), pal().accent)
                    .py_1()
                    .text_sm()
                    .on_click(cx.listener(|this, _, _, cx| this.accept_offer(cx))),
            )
            .child(chip(("offer-no", 0), "Dismiss", false).on_click(cx.listener(
                |this, _, _, cx| {
                    this.clip_offer = None;
                    cx.notify();
                },
            )))
    }

    fn input_card(&self, window: &Window, cx: &mut Context<Self>) -> Div {
        let editable = self.phase == Phase::Idle;
        let focused = self.input.read(cx).focus_handle.is_focused(window);
        let links = util::split_urls(self.input.read(cx).text()).len();

        let (label, color) = match self.phase {
            Phase::Idle => ("Download".to_string(), pal().accent),
            Phase::Review => (format!("Download {}", self.selected_count()), pal().accent),
            Phase::Fetching | Phase::Running => ("Cancel".to_string(), pal().red),
        };

        card()
            .flex()
            .items_center()
            .gap_2()
            .p_2()
            .border_color(rgb(pal().surface1))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .py_2()
                    .rounded_lg()
                    .bg(rgb(pal().crust))
                    .border_1()
                    .border_color(if focused && editable { rgb(pal().accent) } else { rgb(pal().surface1) })
                    .overflow_hidden()
                    .child(self.input.clone())
                    .when(links > 1, |d| {
                        d.child(
                            div()
                                .flex_none()
                                .text_xs()
                                .text_color(rgb(pal().accent))
                                .child(format!("{links} links")),
                        )
                    }),
            )
            .when(editable, |d| {
                d.child(
                    div()
                        .id("paste")
                        .px_3()
                        .py_2()
                        .rounded_lg()
                        .bg(rgb(pal().surface0))
                        .cursor_pointer()
                        .hover(|s| s.bg(rgb(pal().surface1)))
                        .on_click(cx.listener(|this, _, _, cx| this.paste_button(cx)))
                        .child("Paste"),
                )
            })
            .child(
                primary_button("primary", label, color)
                    .opacity(1.0 - anim::HOVER_DIM * self.primary_hover)
                    .on_hover(cx.listener(|this, hovered: &bool, _window, cx| {
                        this.primary_hover_target = if *hovered { 1.0 } else { 0.0 };
                        // The smoothing step in `render` does the travel; this starts the frames.
                        cx.notify();
                    }))
                    .on_click(cx.listener(|this, _, _, cx| match this.phase {
                        Phase::Idle => this.start(cx),
                        Phase::Review => this.begin_download(cx),
                        Phase::Fetching | Phase::Running => this.cancel(cx),
                    })),
            )
    }

    /// The Settings screen: every knob in one card, then where the files live. Options apply as
    /// they are clicked — the absence of a Save button is the point.
    fn settings_view(&self, cx: &mut Context<Self>) -> Div {
        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(self.options_card(cx, false))
            .child(
                card()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .px_4()
                    .py_3()
                    .child(div().font_weight(FontWeight::SEMIBOLD).child("Where things live"))
                    .child(self.path_row("Downloads", &self.settings.out_dir, cx))
                    .child(self.path_row("Settings", &Settings::path(), cx))
                    .child(self.path_row("Data", &tools::data_dir(), cx))
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(pal().overlay))
                            .child("Picks save themselves. yt-dlp updates live in Data/bin."),
                    ),
            )
    }

    fn path_row(&self, label: &str, path: &std::path::Path, cx: &mut Context<Self>) -> Div {
        let target = path.to_path_buf();
        let shown = path.display().to_string();
        div()
            .flex()
            .items_center()
            .gap_2()
            .child(
                div()
                    .w(px(90.))
                    .text_xs()
                    .text_color(rgb(pal().overlay))
                    .child(label.to_string()),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_sm()
                    .text_color(rgb(pal().subtext))
                    .child(shown),
            )
            .child(
                chip(("pr", label.len()), "Open", false).on_click(
                    cx.listener(move |_, _, _, _| util::reveal(&target)),
                ),
            )
    }

    /// Every option, on the Settings screen; `only_basics` gives the single row of choices the
    /// download screen also carries — same chips, same position, one source.
    fn options_card(&self, cx: &mut Context<Self>, only_basics: bool) -> Div {
        let st = self.settings.clone();
        let on_off = [(true, "On"), (false, "Off")];

        let format = self.opt(cx, "fmt", &Format::ALL, st.format, |s, v| s.format = v);
        let engine = self.opt(cx, "eng", &Engine::ALL, st.engine, |s, v| s.engine = v);
        let grab_missing = self.tools.grab.is_none();
        let quality = self.opt(cx, "q", &Quality::ALL, st.quality, |s, v| s.quality = v);
        let parallel = self.opt(
            cx,
            "par",
            &[(1usize, "1"), (2, "2"), (3, "3"), (4, "4")],
            st.parallel,
            |s, v| s.parallel = v,
        );
        let accent: Vec<Stateful<Div>> = Accent::ALL
            .iter()
            .enumerate()
            .map(|(i, &(a, _))| {
                accent_chip(("acc", i), a, st.accent == a)
                    .on_click(cx.listener(move |this, _, _, cx| this.edit(cx, |s| s.accent = a)))
            })
            .collect();
        let theme = self.opt(cx, "theme", &Theme::ALL, st.theme, |s, v| s.theme = v);
        let density = self.opt(cx, "dens", &Density::ALL, st.density, |s, v| s.density = v);
        let appearance = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_x_5()
            .gap_y_2()
            .pt_2()
            .child(group("Accent", accent))
            .child(group("Theme", theme))
            .child(group("Density", density));

        let basics = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_x_5()
            .gap_y_2()
            .child(group("Format", format))
            .child(group("Engine", engine))
            .when(grab_missing, |d| {
                d.child(
                    div()
                        .text_xs()
                        .text_color(rgb(pal().overlay))
                        .child("Fast engine not found — put ytgrab in %APPDATA%\\ytgrab\\bin"),
                )
            })
            .when(st.format != Format::Mp3, |d| d.child(group("Quality", quality)))
            .child(group("Parallel", parallel))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().text_xs().text_color(rgb(pal().overlay)).child("Save to"))
                    .child(
                        div()
                            .max_w(px(260.))
                            .truncate()
                            .text_sm()
                            .text_color(rgb(pal().subtext))
                            .child(st.out_dir.display().to_string()),
                    )
                    .child(chip(("folder", 0), "Change", false).on_click(
                        cx.listener(|this, _, _, cx| this.pick_folder(cx)),
                    ))
                    .child(chip(("folder", 1), "Open", false).on_click(
                        cx.listener(|this, _, _, _| util::reveal(&this.settings.out_dir)),
                    ))
                    .when(self.tab != Tab::Settings, |d| {
                        d.child(
                            chip(("adv", 0), "All settings", false).on_click(
                                cx.listener(|this, _, _, cx| this.set_tab(Tab::Settings, cx)),
                            ),
                        )
                    }),
            );

        // The download screen carries this one row and nothing else; the Settings screen is the
        // full page, so it is the default home for everything below.
        if only_basics {
            return card().px_4().py_3().child(basics);
        }

        // The Settings screen is where options live, so everything is open there and the toggle
        // only exists on the download screen's compact card.
        let wide = self.tab == Tab::Settings || self.show_advanced;
        let advanced = wide.then(|| {
            let subs = self.opt(cx, "subs", &on_off, st.subtitles, |s, v| s.subtitles = v);
            let sub_lang = self.opt(cx, "slang", &SubLang::ALL, st.sub_langs, |s, v| s.sub_langs = v);
            let meta = self.opt(cx, "meta", &on_off, st.embed_meta, |s, v| s.embed_meta = v);
            let archive = self.opt(cx, "arch", &on_off, st.use_archive, |s, v| s.use_archive = v);
            let cookies = self.opt(cx, "cook", &Browser::ALL, st.cookies, |s, v| s.cookies = v);
            let limit = self.opt(cx, "lim", &RateLimit::ALL, st.limit, |s, v| s.limit = v);
            let sponsor =
                self.opt(cx, "sb", &SponsorBlock::ALL, st.sponsorblock, |s, v| s.sponsorblock = v);
            let paste = self.opt(
                cx,
                "paste",
                &[(true, "Start"), (false, "Wait")],
                st.auto_start,
                |s, v| s.auto_start = v,
            );
            let review = self.opt(
                cx,
                "rev",
                &[(true, "Review"), (false, "Download all")],
                st.review_playlists,
                |s, v| s.review_playlists = v,
            );
            let clip = self.opt(
                cx,
                "clip",
                &[(true, "Watch"), (false, "Ignore")],
                st.watch_clipboard,
                |s, v| s.watch_clipboard = v,
            );
            let notify = self.opt(cx, "note", &on_off, st.notify_done, |s, v| s.notify_done = v);
            let motion = self.opt(cx, "anim", &on_off, st.animations, |s, v| s.animations = v);
            let open_done = self.opt(
                cx,
                "opendone",
                &on_off,
                st.open_when_done,
                |s, v| s.open_when_done = v,
            );
            let pl_folders = self.opt(
                cx,
                "plfold",
                &on_off,
                st.playlist_folders,
                |s, v| s.playlist_folders = v,
            );
            let history_limit = self.opt(
                cx,
                "hist",
                &[(50usize, "50"), (100, "100"), (200, "200"), (0, "All")],
                st.history_limit,
                |s, v| s.history_limit = v,
            );

            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_x_5()
                .gap_y_2()
                .pt_3()
                .mt_1()
                .border_t_1()
                .border_color(rgb(pal().surface0))
                .child(group("Subtitles", subs))
                .child(group("Subtitle languages", sub_lang))
                .child(group("Cover + tags", meta))
                .child(
                    group("Skip downloaded", archive).child(
                        chip(("arch-reset", 0), "Reset", false)
                            .on_click(cx.listener(|this, _, _, cx| this.reset_archive(cx))),
                    ),
                )
                .child(group("Browser cookies", cookies))
                .child(group("Speed limit", limit))
                .child(group("SponsorBlock", sponsor))
                .child(group("On paste", paste))
                .child(group("Playlists", review))
                .child(group("Clipboard", clip))
                .child(group("Notify when done", notify))
                .child(group("Animations", motion))
                .child(group("Open when done", open_done))
                .child(group("Playlist folders", pl_folders))
                .child(group("History size", history_limit))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(div().text_xs().text_color(rgb(pal().overlay)).child("Leftovers?"))
                        .child(chip(("sweep", 0), "Clean temp files", false).on_click(
                            cx.listener(|this, _, _, cx| this.sweep_partials(cx)),
                        )),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(div().text_xs().text_color(rgb(pal().overlay)).child("Trouble?"))
                        .child(chip(("diag", 0), "Copy diagnostics", false).on_click(
                            cx.listener(|this, _, _, cx| this.copy_diagnostics(cx)),
                        )),
                )
        });

        card()
            .flex()
            .flex_col()
            .gap_2()
            .px_4()
            .py_3()
            .child(basics)
            .child(appearance)
            .when_some(advanced, |d, a| d.child(a))
    }

    fn summary_card(&self, cx: &mut Context<Self>) -> Div {
        let running = self.phase == Phase::Running;
        if self.phase == Phase::Review {
            let sel = self.selected_count();
            return card()
                .flex()
                .items_center()
                .justify_between()
                .px_4()
                .py_3()
                .child(
                    div()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(format!("{} of {} selected", sel, self.items.len())),
                )
                .child(
                    div()
                        .flex()
                        .gap_2()
                        .child(chip(("sel", 0), "All", false).on_click(
                            cx.listener(|this, _, _, cx| this.select_all(true, cx)),
                        ))
                        .child(chip(("sel", 1), "None", false).on_click(
                            cx.listener(|this, _, _, cx| this.select_all(false, cx)),
                        ))
                        .child(chip(("sel", 2), "Discard", false).on_click(
                            cx.listener(|this, _, _, cx| this.discard(cx)),
                        )),
                );
        }

        let stats = self.stats;
        let retry_count = stats.failed + stats.cancelled;
        let finished = !running && stats.total > 0 && stats.done == stats.total;
        let idle = self.phase == Phase::Idle;
        card()
            .flex()
            .flex_col()
            .gap_2()
            .px_4()
            .py_3()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(format!("{} of {} done", stats.done, stats.total)),
                            )
                            .when(stats.failed > 0, |d| {
                                d.child(
                                    div()
                                        .text_sm()
                                        .text_color(rgb(pal().red))
                                        .child(format!("· {} failed", stats.failed)),
                                )
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .text_sm()
                            .text_color(rgb(pal().subtext))
                            .child(format!("{:.0}%", stats.overall * 100.0))
                            .when(retry_count > 0 && idle, |d| {
                                d.child(
                                    chip(("retry", 0), &format!("Retry {retry_count}"), false)
                                        .on_click(cx.listener(|this, _, _, cx| this.retry(cx))),
                                )
                            })
                            .when(stats.done > 0 && idle, |d| {
                                d.child(chip(("open-result", 0), "Open folder", false).on_click(
                                    cx.listener(|this, _, _, _| {
                                        util::reveal(&this.result_target())
                                    }),
                                ))
                            }),
                    ),
            )
            .child(progress_bar(self.overall_shown, if finished { pal().green } else { pal().accent }, 8.0))
    }

    fn row(&self, ix: usize, cx: &mut Context<Self>) -> AnyElement {
        let it = &self.items[ix];
        let review = self.phase == Phase::Review;
        let dim = !it.selected && !review;

        let (glyph, glyph_col) = match &it.status {
            Status::Queued => ("·", pal().overlay),
            Status::Active => ("↓", pal().accent),
            Status::Merging => ("…", pal().yellow),
            Status::Done => ("✓", pal().green),
            Status::Skipped => ("=", pal().subtext),
            Status::Failed(_) => ("✕", pal().red),
            Status::Cancelled => ("–", pal().overlay),
        };
        // The bar draws the eased value; `bar_col` still follows the real status.
        let bar_col = match &it.status {
            Status::Done | Status::Skipped => pal().green,
            Status::Failed(_) => pal().red,
            Status::Active | Status::Merging => pal().accent,
            _ => pal().surface1,
        };
        let meta = if dim {
            "Not selected".to_string()
        } else {
            match &it.status {
                Status::Queued => it.duration.clone(),
                Status::Active => {
                    let mut m = format!("{:.0}%", it.progress * 100.0);
                    if !it.speed.is_empty() {
                        m.push_str(&format!("  {}", it.speed));
                    }
                    if !it.eta.is_empty() {
                        m.push_str(&format!("  ETA {}", it.eta));
                    }
                    m
                }
                Status::Merging => "Processing…".into(),
                Status::Done => "Done".into(),
                Status::Skipped => "Already downloaded".into(),
                Status::Failed(e) => e.clone(),
                Status::Cancelled => "Cancelled".into(),
            }
        };
        let meta_col = if matches!(it.status, Status::Failed(_)) { pal().red } else { pal().subtext };

        let lead: AnyElement = if review {
            checkbox(it.selected).into_any_element()
        } else {
            div().w(px(18.)).flex_none().text_color(rgb(glyph_col)).child(glyph).into_any_element()
        };

        // Only rows that actually render ask for a picture, so a 1,000-video playlist
        // fetches the handful on screen instead of all 1,000.
        if it.thumb.is_none() {
            self.thumbs.request(&it.id);
        }

        let thumb: AnyElement = match &it.thumb {
            Some(path) => img(path.clone())
                .w(px(64.))
                .h(px(36.))
                .flex_none()
                .rounded_md()
                .object_fit(ObjectFit::Cover)
                .into_any_element(),
            None => div()
                .w(px(64.))
                .h(px(36.))
                .flex_none()
                .rounded_md()
                .bg(rgb(pal().surface0))
                .into_any_element(),
        };

        // playlist name under the title helps when several links were pasted
        // Under the title: the playlist it came from, and which engine is fetching it.
        let subtitle = [it.playlist.clone().unwrap_or_default(), it.note.clone()]
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(" · ");

        let row = div()
            .id(("row", ix))
            .h(px(60.0 * self.settings.density.pad()))
            .w_full()
            .px_4()
            .flex()
            .items_center()
            .gap_3()
            .border_b_1()
            .border_color(rgb(pal().surface0))
            .when(dim, |d| d.opacity(0.45))
            .hover(|s| s.bg(rgba(0xffffff08)))
            .when(review, |d| {
                d.cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| this.toggle_item(ix, cx)))
            })
            .child(lead)
            .child(thumb)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(div().truncate().text_sm().child(it.title.clone()))
                    .child(progress_bar(it.shown, bar_col, 3.0))
                    .when(!subtitle.is_empty(), |d| {
                        d.child(div().truncate().text_xs().text_color(rgb(pal().overlay)).child(subtitle))
                    }),
            )
            .child(
                div()
                    .w(px(190.))
                    .flex()
                    .justify_end()
                    .overflow_hidden()
                    .text_xs()
                    .text_color(rgb(meta_col))
                    .child(div().truncate().child(meta)),
            )
            .when(
                self.phase == Phase::Idle && matches!(it.status, Status::Failed(_) | Status::Cancelled),
                |d| {
                    d.child(chip(("again", ix), "Retry", false).on_click(cx.listener(
                        move |this, _, _, cx| this.retry_one(ix, cx),
                    )))
                },
            )
            .when(self.phase == Phase::Idle, |d| {
                d.child(chip(("rm", ix), "✕", false).on_click(cx.listener(
                    move |this, _, _, cx| this.remove_item(ix, cx),
                )))
            });

        anim::fade(row, ("row-in", ix), self.settings.animations, 1.0, anim::SLIDE_PX)
    }

    fn queue_view(&self, cx: &mut Context<Self>) -> AnyElement {
        if self.items.is_empty() {
            let fetching = self.phase == Phase::Fetching;
            let on = self.settings.animations;
            let headline: AnyElement = if fetching {
                anim::pulse(div().text_lg().child("Fetching video info…"), "fetch-pulse", on)
            } else {
                div().text_lg().child("Queue is empty").into_any_element()
            };
            return anim::fade(
                div()
                    .size_full()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap_2()
                    .text_color(rgb(pal().overlay))
                    .child(headline)
                    .when(fetching, |d| {
                        d.child(div().w(px(220.)).child(anim::indeterminate_bar(on, pal().accent)))
                    })
                    .child(
                        div()
                            .text_sm()
                            .child("Paste several links at once to queue them together."),
                    ),
                "empty-in",
                on,
                1.0,
                anim::SLIDE_PX,
            );
        }
        uniform_list(
            "queue",
            self.items.len(),
            cx.processor(|this, range: Range<usize>, _window, cx| {
                range.map(|ix| this.row(ix, cx)).collect::<Vec<_>>()
            }),
        )
        .track_scroll(self.scroll.clone())
        .size_full()
        .into_any_element()
    }

    fn history_row(&self, ix: usize, cx: &mut Context<Self>) -> Stateful<Div> {
        let e = &self.history[ix];
        let folder = e
            .folder
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| e.folder.display().to_string());
        div()
            .id(("hrow", ix))
            .h(px(56.))
            .w_full()
            .px_4()
            .flex()
            .items_center()
            .gap_3()
            .border_b_1()
            .border_color(rgb(pal().surface0))
            .hover(|s| s.bg(rgba(0xffffff08)))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(div().truncate().text_sm().child(e.title.clone()))
                    .child(
                        div()
                            .truncate()
                            .text_xs()
                            .text_color(rgb(pal().overlay))
                            .child(format!("{} · {}", util::format_local(e.when), folder)),
                    ),
            )
            .child(chip(("h-open", ix), "Open", false).on_click(cx.listener(
                move |this, _, _, _| {
                    // The file when it is known and still there, else the folder it went into.
                    if let Some(e) = this.history.get(ix) {
                        util::reveal(e.path.as_deref().unwrap_or(&e.folder));
                    }
                },
            )))
            .child(chip(("h-again", ix), "Download again", false).on_click(cx.listener(
                move |this, _, _, cx| this.redownload(ix, cx),
            )))
    }

    /// The Watching tab: the playlists on a timer, and the knobs for the timer itself.
    fn watching_view(&self, cx: &mut Context<Self>) -> Div {
        let rows: Vec<Div> = self
            .watches
            .iter()
            .map(|w| {
                let url = w.url.clone();
                let name = if w.title.is_empty() { w.url.clone() } else { w.title.clone() };
                let last = if w.checked == 0 {
                    "not checked yet".to_string()
                } else {
                    format!("checked {}", util::ago(w.checked))
                };
                let paused = !w.enabled;
                let busy = self.watch_busy.as_deref() == Some(w.url.as_str());
                let url_for_get = url.clone();
                let url_for_now = url.clone();
                let url_for_pause = url.clone();
                let url_for_remove = url.clone();
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .px_4()
                    .py_3()
                    .border_b_1()
                    .border_color(rgb(pal().surface0))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .gap_0p5()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(if paused { pal().overlay } else { pal().text }))
                                    .truncate()
                                    .child(name),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(pal().overlay))
                                    .child(format!(
                                        "{}{}{}",
                                        last,
                                        if paused { " · paused" } else { "" },
                                        if w.seen.is_empty() {
                                            String::new()
                                        } else {
                                            format!(" · {} known", w.seen.len())
                                        }
                                    )),
                            ),
                    )
                    .child(
                        chip(("w-now", w.url.len()), "Check now", false).on_click(
                            cx.listener(move |this, _, _, cx| {
                                this.watch_all = false;
                                this.check_one(&url_for_now, cx)
                            }),
                        ),
                    )
                    .child(
                        chip(("w-get", w.url.len()), "Get all", false).on_click(cx.listener(
                            move |this, _, _, cx| this.watch_get_all(&url_for_get, cx),
                        )),
                    )
                    .child(
                        chip(
                            ("w-pause", w.url.len()),
                            if paused { "Resume" } else { "Pause" },
                            paused,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.watch_pause(&url_for_pause, cx)
                        })),
                    )
                    .child(
                        chip(("w-rm", w.url.len()), "✕", false)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.watch_remove(&url_for_remove, cx)
                            })),
                    )
                    .when(busy, |d| d.opacity(0.6))
            })
            .collect();

        let body: AnyElement = if self.watches.is_empty() {
            div()
                .size_full()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap_1()
                .text_color(rgb(pal().overlay))
                .child(div().text_lg().child("Nothing on watch"))
                .child(div().text_sm().child("Paste a playlist link, then press Watch this playlist."))
                .child(div().text_sm().child("New songs in it download on their own."))
                .into_any_element()
        } else {
            div()
                .id("watches")
                .size_full()
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .children(rows)
                .into_any_element()
        };

        let intervals: [(u32, &str); 4] = [(0, "Off"), (15, "15m"), (30, "30m"), (60, "1h")];
        let current = if intervals.iter().any(|(m, _)| *m == self.settings.watch_minutes) {
            self.settings.watch_minutes
        } else {
            30
        };

        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                card()
                    .flex()
                    .items_center()
                    .justify_between()
                    .px_4()
                    .py_3()
                    .child(div().font_weight(FontWeight::SEMIBOLD).child(if self.watches.len() == 1 {
                        "1 playlist on watch".to_string()
                    } else {
                        format!("{} playlists on watch", self.watches.len())
                    }))
                    .child(
                        chip(("w-add", 0), "Watch this playlist", false).on_click(
                            cx.listener(|this, _, _, cx| this.watch_current(cx)),
                        ),
                    ),
            )
            .when(!self.watch_note.is_empty(), |d| {
                d.child(
                    div()
                        .px_1()
                        .text_xs()
                        .text_color(rgb(if self.watch_busy.is_some() {
                            pal().accent
                        } else {
                            pal().subtext
                        }))
                        .child(self.watch_note.clone()),
                )
            })
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .rounded_xl()
                    .bg(rgb(pal().base))
                    .border_1()
                    .border_color(rgb(pal().surface0))
                    .overflow_hidden()
                    .child(body),
            )
            .child(
                card()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .px_4()
                    .py_3()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(pal().overlay))
                                    .child("Check for new songs"),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .children(self.opt(
                                        cx,
                                        "w-int",
                                        &intervals,
                                        current,
                                        |s, m| s.watch_minutes = m,
                                    ))
                                    .child(
                                        chip(
                                            ("w-launch", 0),
                                            "On launch",
                                            self.settings.watch_on_launch,
                                        )
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.edit(cx, |s| s.watch_on_launch = !s.watch_on_launch)
                                        })),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(pal().overlay))
                            .child("Only checks while ytgrab is open, and never during a download."),
                    ),
            )
    }

    fn history_view(&self, cx: &mut Context<Self>) -> Div {
        let body: AnyElement = if self.history.is_empty() {
            div()
                .size_full()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap_1()
                .text_color(rgb(pal().overlay))
                .child(div().text_lg().child("No downloads yet"))
                .child(div().text_sm().child("Finished downloads are listed here."))
                .into_any_element()
        } else {
            uniform_list(
                "history",
                self.history.len(),
                cx.processor(|this, range: Range<usize>, _window, cx| {
                    range.map(|ix| this.history_row(ix, cx)).collect::<Vec<_>>()
                }),
            )
            .track_scroll(self.hist_scroll.clone())
            .size_full()
            .into_any_element()
        };

        let count = self.history.len();
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                card()
                    .flex()
                    .items_center()
                    .justify_between()
                    .px_4()
                    .py_3()
                    .child(div().font_weight(FontWeight::SEMIBOLD).child(format!(
                        "{} download{}",
                        count,
                        if count == 1 { "" } else { "s" }
                    )))
                    .child(chip(("h-clear", 0), "Clear history", false).on_click(
                        cx.listener(|this, _, _, cx| this.clear_history(cx)),
                    )),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .rounded_xl()
                    .bg(rgb(pal().base))
                    .border_1()
                    .border_color(rgb(pal().surface0))
                    .overflow_hidden()
                    .child(body),
            )
    }
}

// ───────────────────────────── render ─────────────────────────────

impl Render for Downloader {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.step_animations(window);
        self.window_active = window.is_window_active();
        let editable = self.phase == Phase::Idle;
        self.input.update(cx, |input, _| input.enabled = editable);
        let on = self.settings.animations;

        let mut root = div()
            .id("root")
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, _window, cx| this.on_key(ev, cx)))
            .on_action(cx.listener(|this, _: &ToggleHistory, _window, cx| {
                let next = if this.tab == Tab::History { Tab::Downloads } else { Tab::History };
                this.set_tab(next, cx);
            }))
            .on_action(cx.listener(|this, _: &ShowDownloads, _window, cx| {
                this.set_tab(Tab::Downloads, cx)
            }))
            .on_action(
                cx.listener(|this, _: &ShowHistory, _window, cx| this.set_tab(Tab::History, cx)),
            )
            .on_action(
                cx.listener(|this, _: &ShowWatching, _window, cx| this.set_tab(Tab::Watching, cx)),
            )
            .on_action(
                cx.listener(|this, _: &ShowSettings, _window, cx| this.set_tab(Tab::Settings, cx)),
            )
            .size_full()
            .flex()
            .flex_col()
            .gap_3()
            .p_6()
            .bg(rgb(pal().mantle))
            .text_color(rgb(pal().text))
            .child(self.header(cx));

        if self.needs_setup() {
            return root.child(anim::fade(
                self.setup_card(cx),
                "setup-in",
                on,
                1.0,
                anim::SLIDE_PX,
            ));
        }

        if self.tab == Tab::History {
            return root.child(anim::fade(
                self.history_view(cx),
                "history-in",
                on,
                1.0,
                anim::SLIDE_PX,
            ));
        }

        if self.tab == Tab::Watching {
            return root.child(anim::fade(
                self.watching_view(cx),
                "watching-in",
                on,
                1.0,
                anim::SLIDE_PX,
            ));
        }

        if self.tab == Tab::Settings {
            return root.child(anim::fade(
                div()
                    .id("settings")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .child(self.settings_view(cx)),
                "settings-in",
                on,
                1.0,
                anim::SLIDE_PX,
            ));
        }

        if let Some(urls) = self.clip_offer.clone() {
            root = root.child(anim::fade(
                self.clip_banner(&urls, cx),
                "banner-in",
                on,
                1.0,
                anim::SLIDE_PX,
            ));
        }
        root = root
            .child(self.input_card(window, cx))
            // The same basics row as the Settings screen, so format/quality/folder are still one
            // click while downloading; everything else stays behind the Settings tab.
            .child(anim::fade(
                self.options_card(cx, true),
                "options-in",
                on,
                1.0,
                anim::SLIDE_PX,
            ));
        if !self.items.is_empty() {
            root = root.child(anim::fade(
                self.summary_card(cx),
                "summary-in",
                on,
                1.0,
                anim::SLIDE_PX,
            ));
        }

        root.child(
            div()
                .flex_1()
                .min_h_0()
                .rounded_xl()
                .bg(rgb(pal().base))
                .border_1()
                .border_color(rgb(pal().surface0))
                .overflow_hidden()
                .child(self.queue_view(cx)),
        )
        .child(
            div()
                .text_xs()
                .text_color(if self.fatal { rgb(pal().red) } else { rgb(pal().overlay) })
                .child(self.status.clone()),
        )
    }
}

/// The icon in the header is the same mark as the one in the taskbar, so it is the shipped PNG
/// written next to the data files once: GPUI's `img` reads images from disk, not from `include_bytes!`.
fn logo_path() -> PathBuf {
    let dir = tools::data_dir();
    let path = dir.join("icon.png");
    if !path.is_file() {
        let _ = fs::create_dir_all(&dir);
        let _ = fs::write(&path, include_bytes!("../assets/icon.png"));
    }
    path
}

fn main() {
    // Release builds abort on panic, so `Drop` handlers never run: stop yt-dlp from the hook.
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        logfile::line(&format!("panic: {info}"));
        engine::cancel_all();
        previous(info);
    }));

    Application::new().run(|cx: &mut App| {
        cx.on_window_closed(|cx| {
            engine::cancel_all(); // never leave yt-dlp running behind a closed window
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();

        textinput::bind_keys(cx);
        cx.bind_keys([
            KeyBinding::new("ctrl-h", ToggleHistory, None),
            KeyBinding::new("ctrl-1", ShowDownloads, None),
            KeyBinding::new("ctrl-2", ShowHistory, None),
        ]);

        let bounds = Bounds::centered(None, size(px(980.), px(800.)), cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some("ytgrab".into()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            |window, cx| {
                let view = cx.new(|cx| {
                    let mut app = Downloader::new(cx);
                    app.boot(cx);
                    app
                });
                window.focus(&view.focus_handle(cx));
                // Track activation as it happens: deciding from render state means a
                // notification can still be suppressed by a window the user has come back to.
                view.update(cx, |this, cx| {
                    this.window_active = window.is_window_active();
                    cx.observe_window_activation(window, |this, window, _cx| {
                        this.window_active = window.is_window_active();
                    })
                    .detach();
                });
                view
            },
        )
        .unwrap();
        cx.activate(true);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The row bar eases toward `bar_target`, so this mapping *is* what the bar shows. A failed
    /// or finished row must be full even though the engine leaves `progress` at 0.0 on a failure.
    #[test]
    fn bars_head_for_the_status_they_report() {
        let mut it = Item {
            id: "x".into(),
            title: "x".into(),
            duration: String::new(),
            status: Status::Queued,
            progress: 0.0,
            shown: 0.0,
            speed: String::new(),
            eta: String::new(),
            selected: true,
            thumb: None,
            playlist: None,
            pos: 1,
            pad: 1,
            note: String::new(),
        };
        assert_eq!(bar_target(&it), 0.0);
        it.status = Status::Active;
        it.progress = 0.42;
        assert_eq!(bar_target(&it), 0.42);
        it.status = Status::Merging;
        it.progress = 0.99;
        assert_eq!(bar_target(&it), 0.99);
        for done in [Status::Done, Status::Skipped, Status::Failed("403".into())] {
            it.status = done;
            it.progress = 0.0;
            assert_eq!(bar_target(&it), 1.0);
        }
        it.status = Status::Cancelled;
        assert_eq!(bar_target(&it), 0.0);
    }
}
