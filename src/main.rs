// No console window, in any build: this is a windowed app, so the only place a terminal used to
// come from was the dev profile. `test` keeps the console, because the test harness prints its
// results there and a GUI-subsystem test binary would silently swallow them.
#![cfg_attr(all(windows, not(test)), windows_subsystem = "windows")]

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
mod update;
mod util;
mod window_state;
mod watch;

use std::collections::HashMap;
use std::fs;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{
    div, ease_out_quint, img, linear_color_stop, linear_gradient, list, prelude::*, px, relative,
    rgb, rgba, size, uniform_list, Animation, AnimationExt, AnyElement, App, Application, Bounds,
    ClipboardItem, Context, Div, Entity, ExternalPaths, FocusHandle, Focusable, FontWeight, KeyBinding,
    KeyDownEvent, ListAlignment, ListState, ObjectFit, PathPromptOptions, Point, SharedString, Stateful,
    TitlebarOptions, UniformListScrollHandle, Window, WindowBounds, WindowOptions,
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
    /// Which table this is. Colour alone cannot answer it — `accent` is the same hex in both —
    /// and a few widgets need to know (a pastel label reads on Mocha and vanishes on Latte).
    pub light: bool,
}

impl Pal {
    /// Catppuccin Mocha.
    pub const DARK: Pal = Pal {
        crust: 0x11111b,
        mantle: 0x181825,
        base: 0x1e1e2e,
        surface0: 0x313244,
        surface1: 0x45475a,
        overlay: 0x8a90ab, // lifted from Mocha's 0x6c7086 (3.4:1) to 5.2:1 on `base`
        subtext: 0xa6adc8,
        text: 0xcdd6f4,
        accent: 0x2dd4bf,
        green: 0xa6e3a1,
        red: 0xf38ba8,
        yellow: 0xf9e2af,
        light: false,
    };

    /// Catppuccin Latte.
    pub const LIGHT: Pal = Pal {
        crust: 0xdce0e8,
        mantle: 0xe6e9ef,
        base: 0xeff1f5,
        surface0: 0xccd0da,
        surface1: 0xbcc0cc,
        overlay: 0x646779, // darkened from Latte's 0x8c8fa1 (2.8:1) to 4.9:1 on `base`
        subtext: 0x585b72,
        text: 0x4c4f69,
        accent: 0x2dd4bf,
        green: 0x40a02b,
        red: 0xd20f39,
        yellow: 0xdf8e1d,
        light: true,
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
    // The declarative helpers (fades, pops, rings, confetti) read this rather than take a
    // `settings` argument at every call site.
    anim::set_motion(s.animations);
}

/// Ink for text and glyphs drawn *on* an accent fill. Fixed to the dark palette's crust: the
/// light palette's crust is pale grey, which on teal is 1.4:1, while this is ~10:1 on every accent.
fn on_accent() -> u32 {
    Pal::DARK.crust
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

impl Tab {
    /// Position in the header strip. The sliding indicator is simply `this * TAB_W`.
    fn slot(self) -> f32 {
        match self {
            Tab::Downloads => 0.0,
            Tab::History => 1.0,
            Tab::Watching => 2.0,
            Tab::Settings => 3.0,
        }
    }
}

/// One line of the queue: either a playlist band, or a video.
#[derive(Clone, PartialEq, Debug)]
enum QueueRow {
    /// The playlist's name and how many of its videos are queued under it.
    Head { title: String, count: usize },
    /// Index into `Downloader::items`.
    Item(usize),
}

/// A result from the clipboard-preview worker.
enum ClipMsg {
    /// Title and cached picture for the offered link. `gen` is checked so a slow lookup about an
    /// older clipboard link is dropped instead of overwriting the banner.
    Ready { gen: u64, title: Option<String>, thumb: Option<PathBuf> },
}

// Tab switching as real key bindings rather than a key handler: the text input has focus, so a
// handler on the root element never sees Ctrl+H.
gpui::actions!(
    ytgrab,
    [
        ToggleHistory,
        ShowDownloads,
        ShowHistory,
        ShowWatching,
        ShowSettings,
        FocusFilter,
        ToggleShortcuts,
        OpenFolder
    ]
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

/// The optional fast engine is a convenience download from our own release, not one of the
/// required tools, so it reports through its own message instead of the setup screen's state.
enum FastMsg {
    Progress(f32),
    Done(Result<(), String>),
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
    /// Type-to-narrow on the History tab. Lives beside the list rather than in it so a repaint
    /// keeps the query, and Ctrl+F jumps into it from anywhere.
    hist_filter: Entity<TextInput>,
    hist_scroll: UniformListScrollHandle,
    settings: Settings,
    /// Kept for the saved layout; the sectioned Settings screen no longer needs it.
    #[allow(dead_code)]
    show_advanced: bool,
    /// Which Settings section is open (not persisted).
    settings_page: usize,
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
    /// Newer ytgrab found by its own launch check, shown beside the yt-dlp chip.
    newer: Option<String>,
    /// Type-to-narrow on the Downloads queue, laid out like the History filter.
    queue_filter: Entity<TextInput>,
    queue_scroll: UniformListScrollHandle,
    /// The keyboard sheet is open over the tab content.
    shortcuts: bool,
    /// The window's last bounds and when they were written, so a resize or a move lands on disk
    /// about once a second instead of on every frame.
    bounds_now: Option<(f32, f32, f32, f32)>,
    bounds_saved_at: u64,
    /// Progress of the optional fast-engine download (0..1), while it is being fetched from our
    /// own release. `None` when nothing is in flight.
    grab_install: Option<f32>,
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
    /// The title currently on the window, so it is only rewritten when the percentage moves.
    window_title: String,
    /// Restore-defaults has been pressed once; the second press replaces every setting.
    defaults_armed: bool,
    /// The add-form on the Watching tab: the link for the next playlist to watch.
    watch_input: Entity<TextInput>,
    /// The folder the next added watch will use. `None` follows the Settings download folder.
    watch_dir: Option<PathBuf>,
    /// Clear-history has been pressed once and is waiting for the second press. A single click
    /// on a destructive chip is too easy to make by accident.
    clear_armed: bool,
    /// Set by "Get all": the next read of that playlist queues everything in it.
    watch_all: bool,
    /// Set with `watch_all`: land on the review screen instead of starting the whole playlist.
    watch_review: bool,
    /// The watch whose download is running, so its songs are marked seen as they land.
    watch_active: Option<String>,

    /// When the last frame's smoothing step ran; the step is capped at `anim::MAX_DT`.
    last_frame: Instant,
    /// Eased copy of `stats.overall`, drawn by the summary bar.
    overall_shown: f32,
    /// How far the whole queue had got, sampled while it runs: `(ms, sum of row fractions)`.
    /// The summary reads its ETA off the slope of these instead of guessing at file sizes.
    pace: std::collections::VecDeque<(u64, f32)>,
    /// When the last pace sample was taken (ms), so samples are ~a second apart.
    pace_at: u64,
    /// Hover amount on the main button (0..1), and where it is heading.
    primary_hover: f32,
    primary_hover_target: f32,

    /// Where the sliding tab indicator is, and where the active tab says it should be. Eased in
    /// `step_animations` rather than with a fixed curve: it chases a target that can change
    /// mid-flight, which `with_animation` (always 0→1) cannot do.
    tab_x: f32,
    tab_x_target: f32,

    /// When each video reached Done, by id. The completion ring is keyed by this, so it fires
    /// once per completion instead of every time the row repaints.
    done_at: HashMap<String, u64>,
    /// When this session finished cleanly (ms since the epoch), for the green wash and confetti.
    finished_ms: Option<u64>,
    /// When the confetti started.
    party_at: Option<u64>,

    /// The flattened queue: playlist bands interleaved with rows. Rebuilt when items change,
    /// because a list that measures variable heights wants a stable index → element mapping.
    queue_rows: Vec<QueueRow>,
    /// Variable-height list state: a playlist band is shorter than a row, which `uniform_list`
    /// cannot express.
    queue_state: ListState,

    /// Title and picture for the "link on your clipboard" banner.
    clip_title: Option<String>,
    clip_thumb: Option<PathBuf>,
    /// Bumped per preview fetch, so a slow reply about an older clipboard link is dropped.
    clip_gen: u64,
}

impl Downloader {
    fn new(cx: &mut Context<Self>) -> Self {
        let input =
            cx.new(|cx| TextInput::new(cx, "Paste one or more YouTube video or playlist links"));
        cx.subscribe(&input, |this, _, ev: &InputEvent, cx| this.on_input_event(ev, cx)).detach();
        let watch_input = cx.new(|cx| TextInput::new(cx, "Playlist link"));
        cx.subscribe(&watch_input, |this, _, ev: &InputEvent, cx| this.on_watch_input(ev, cx))
            .detach();
        let hist_filter = cx.new(|cx| TextInput::new(cx, "Title or folder"));
        cx.subscribe(&hist_filter, |this, _, ev: &InputEvent, cx| this.on_hist_filter(ev, cx))
            .detach();
        let queue_filter = cx.new(|cx| TextInput::new(cx, "Title or playlist"));
        cx.subscribe(&queue_filter, |this, _, ev: &InputEvent, cx| this.on_queue_filter(ev, cx))
            .detach();
        let settings = Settings::load();
        set_palette(&settings);
        Self {
            input,
            watch_input,
            hist_filter,
            queue_filter,
            queue_scroll: UniformListScrollHandle::new(),
            hist_scroll: UniformListScrollHandle::new(),
            session_dir: settings.out_dir.clone(),
            saver: settings::Saver::new(),
            outdated: None,
            newer: None,
            shortcuts: false,
            bounds_now: None,
            bounds_saved_at: 0,
            grab_install: None,
            saved: HashMap::new(),
            settings,
            show_advanced: false,
            settings_page: 0,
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
            watch_dir: None,
            window_title: String::new(),
            defaults_armed: false,
            clear_armed: false,
            watch_all: false,
            watch_review: false,
            watch_active: None,
            last_frame: Instant::now(),
            overall_shown: 0.0,
            pace: std::collections::VecDeque::new(),
            pace_at: 0,
            primary_hover: 0.0,
            primary_hover_target: 0.0,
            tab_x: 0.0,
            tab_x_target: 0.0,
            done_at: HashMap::new(),
            finished_ms: None,
            party_at: None,
            queue_rows: Vec::new(),
            queue_state: ListState::new(0, ListAlignment::Top, px(600.)),
            clip_title: None,
            clip_thumb: None,
            clip_gen: 0,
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
        // And once a day, the app itself: a yt-dlp chip cannot tell you the interface has moved
        // on, and a downloader that needs a fix is exactly when the user needs to hear about it.
        if self.settings.check_updates {
            let (tx, rx) = async_channel::unbounded();
            std::thread::spawn(move || {
                if let Some(v) = update::check(util::now_secs(), env!("CARGO_PKG_VERSION")) {
                    let _ = tx.send_blocking(v);
                }
            });
            Self::pump(cx, rx, Self::on_newer);
        }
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

        // The tab indicator travels to the active tab. Snapping when motion is off keeps the
        // pill honest to the tab that is actually selected.
        self.tab_x_target = self.tab.slot() * TAB_W;
        self.tab_x = if on {
            util::smooth(self.tab_x, self.tab_x_target, anim::TAB_TAU, dt)
        } else {
            self.tab_x_target
        };
        moving |= (self.tab_x - self.tab_x_target).abs() > 0.25;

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
                dir: it.dir.clone(),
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
        self.watch_text(&text, cx);
    }

    /// The ✕ beside the History filter: empty the query and put the full list back at the top.
    fn clear_hist_filter(&mut self, cx: &mut Context<Self>) {
        self.hist_filter.update(cx, |input, cx| {
            input.set_text("", cx);
            cx.notify();
        });
        self.hist_scroll = UniformListScrollHandle::new();
        cx.notify();
    }

    /// Typing in the History filter repaints the list and parks it at the top: the first match
    /// is what the user is looking at, not wherever the scroll happened to be before.
    fn on_hist_filter(&mut self, ev: &InputEvent, cx: &mut Context<Self>) {
        if matches!(ev, InputEvent::Changed | InputEvent::Submit) {
            self.hist_scroll = UniformListScrollHandle::new();
            cx.notify();
        }
    }

    /// The ✕ beside the queue filter.
    fn clear_queue_filter(&mut self, cx: &mut Context<Self>) {
        self.queue_filter.update(cx, |input, cx| {
            input.set_text("", cx);
            cx.notify();
        });
        self.queue_scroll = UniformListScrollHandle::new();
        cx.notify();
    }

    fn on_queue_filter(&mut self, ev: &InputEvent, cx: &mut Context<Self>) {
        if matches!(ev, InputEvent::Changed | InputEvent::Submit) {
            self.queue_scroll = UniformListScrollHandle::new();
            cx.notify();
        }
    }

    /// Ctrl+F puts the caret in whichever list is on screen. The tabs that have no list land on
    /// Downloads, which has one.
    fn focus_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let handle = match self.tab {
            Tab::History => self.hist_filter.read(cx).focus_handle.clone(),
            _ => {
                self.tab = Tab::Downloads;
                self.queue_filter.read(cx).focus_handle.clone()
            }
        };
        cx.notify();
        window.focus(&handle);
    }

    fn toggle_shortcuts(&mut self, cx: &mut Context<Self>) {
        self.shortcuts = !self.shortcuts;
        cx.notify();
    }

    /// The launch check found a later release.
    fn on_newer(&mut self, v: String, cx: &mut Context<Self>) {
        self.newer = Some(v);
        cx.notify();
    }

    fn open_folder(&mut self, cx: &mut Context<Self>) {
        util::reveal(&self.session_dir);
        cx.notify();
    }

    /// Keep the last bounds on disk so the next launch reopens here: written when they change,
    /// at most once a second, and not at all while the window sits still.
    fn note_bounds(&mut self, window: &mut Window) {
        // `window_bounds()` is the rectangle the next launch hands straight back to
        // `WindowOptions`. The drawable bounds are a different rectangle — the title bar is taller
        // than the side borders — and saving those while restoring a `WindowBounds` walked the
        // window 12 px down the screen on every launch.
        let (b, max) = match window.window_bounds() {
            WindowBounds::Windowed(b) => (b, false),
            WindowBounds::Maximized(b) => (b, true),
            // A fullscreen rectangle says nothing about where the user wants the window.
            WindowBounds::Fullscreen(_) => return,
        };
        let now = (
            f32::from(b.origin.x),
            f32::from(b.origin.y),
            f32::from(b.size.width),
            f32::from(b.size.height),
        );
        if self.bounds_now == Some(now) {
            return;
        }
        let secs = util::now_secs();
        if secs == self.bounds_saved_at {
            // Wait for the next frame rather than losing the drag: `bounds_now` still holds the
            // old values, so the difference is seen again.
            return;
        }
        self.bounds_now = Some(now);
        self.bounds_saved_at = secs;
        window_state::WinState {
            x: now.0,
            y: now.1,
            w: now.2,
            h: now.3,
            max,
        }
        .save();
    }

    /// Links dropped on the window do what a paste does: fill the field and wait for Enter, or
    /// start straight away when the user has asked for that.
    fn on_drop(&mut self, paths: &ExternalPaths, cx: &mut Context<Self>) {
        let links = util::links_from_paths(paths.paths());
        if links.is_empty() {
            self.status = "That drop had no links in it.".into();
            cx.notify();
            return;
        }
        let text = links.join("\n");
        self.set_input(&text, cx);
        self.status = if links.len() == 1 {
            "Link dropped — press Enter or ⬇ to download it.".to_string()
        } else {
            format!("{} links dropped — press Enter or ⬇ to queue them.", links.len())
        };
        if self.settings.auto_start && self.phase == Phase::Idle {
            self.start(cx);
        }
        cx.notify();
    }

    /// The keyboard sheet: the keys the app actually binds, on screen instead of in folklore.
    fn shortcuts_card(&self, cx: &mut Context<Self>) -> Div {
        let keys: [(&str, &str); 9] = [
            ("Ctrl 1", "Downloads"),
            ("Ctrl 2", "History"),
            ("Ctrl 3", "Watching"),
            ("Ctrl 4", "Settings"),
            ("Ctrl H", "flip between Downloads and History"),
            ("Ctrl F", "narrow the list on screen"),
            ("Ctrl O", "open the download folder"),
            ("Ctrl /", "this sheet"),
            ("Esc", "close this, or stop what is running"),
        ];
        let mut card = div()
            .flex()
            .flex_col()
            .gap_1()
            .p_5()
            .rounded_xl()
            .bg(rgb(pal().base))
            .border_1()
            .border_color(rgb(pal().surface0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .pb_2()
                    .child(
                        div()
                            .text_lg()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Keyboard"),
                    )
                    .child(div().flex_1())
                    .child(
                        chip(("shortcuts-close", 0), "✕", false).on_click(
                            cx.listener(|this, _, _, cx| this.toggle_shortcuts(cx)),
                        ),
                    ),
            );
        for (key, what) in keys {
            card = card.child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .py_1()
                    .child(
                        div()
                            .flex_none()
                            .w(px(64.))
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .bg(rgb(pal().crust))
                            .border_1()
                            .border_color(rgb(pal().surface1))
                            .text_xs()
                            .text_color(rgb(pal().text))
                            .child(key),
                    )
                    .child(
                        div()
                            .text_sm()
                            .text_color(rgb(pal().subtext))
                            .child(what),
                    ),
            );
        }
        card
    }

    /// Enter in the Watching tab's own field adds the watch; nothing else on that field does.
    fn on_watch_input(&mut self, ev: &InputEvent, cx: &mut Context<Self>) {
        if matches!(ev, InputEvent::Submit) {
            self.add_watch(cx);
        }
    }

    /// The add form: the link in the Watching tab's field, the folder chosen beside it.
    fn add_watch(&mut self, cx: &mut Context<Self>) {
        let text = self.watch_input.read(cx).text().to_string();
        if self.watch_text(&text, cx) {
            self.watch_input.update(cx, |input, cx| {
                input.set_text("", cx);
                cx.notify();
            });
        }
    }

    /// Pick the folder for the playlist about to be added.
    fn pick_watch_dir(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: None,
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = rx.await {
                if let Some(p) = paths.into_iter().next() {
                    this.update(cx, |this, cx| {
                        this.watch_dir = Some(p);
                        cx.notify();
                    })
                    .ok();
                }
            }
        })
        .detach();
    }

    /// Give an existing watch a folder of its own (or put it back on the Settings folder by
    /// picking that same folder, which is what people try first).
    fn pick_watch_folder(&mut self, url: String, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: None,
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = rx.await {
                if let Some(p) = paths.into_iter().next() {
                    this.update(cx, |this, cx| {
                        let shown = p.display().to_string();
                        watch::set_dir(&mut this.watches, &url, Some(&shown));
                        watch::save(&this.watches);
                        this.watch_note = format!("New songs now go to {shown}.");
                        cx.notify();
                    })
                    .ok();
                }
            }
        })
        .detach();
    }

    /// Put a playlist on the watch list from whatever text holds it — the link box or the
    /// clipboard. The Watching tab can act by itself now, instead of sending people back to
    /// Downloads to fetch a link first. Returns true when the playlist was added.
    fn watch_text(&mut self, text: &str, cx: &mut Context<Self>) -> bool {
        let url = util::split_urls(text)
            .into_iter()
            .find(|u| u.contains("list=") || u.contains("/playlist"));
        let Some(url) = url else {
            self.watch_note = "No playlist link in that text — it needs list= or /playlist.".into();
            cx.notify();
            return false;
        };
        if !watch::add(&mut self.watches, &url) {
            self.watch_note = "That playlist is already on the list.".into();
            cx.notify();
            return false;
        }
        // The folder picked in the add form is this playlist's, from now on.
        if let Some(dir) = self.watch_dir.clone() {
            watch::set_dir(&mut self.watches, &url, Some(&dir.display().to_string()));
        }
        watch::save(&self.watches);
        self.watch_note = "Saved. Checking what's in it now…".into();
        // Read it straight away so the row gets a real name and a baseline.
        self.watch_all = false;
        self.check_one(&url, cx);
        true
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
                    // Nothing recorded means nothing has ever been baseline'd for this watch,
                    // including one whose first read failed: the next good read must note the
                    // playlist rather than queue all of it. Only "Get all" downloads wholesale.
                    .map(|w| (w.seen.clone(), w.seen.is_empty()))
                    .unwrap_or_default();
                let want_all = std::mem::replace(&mut self.watch_all, false);
                let review = std::mem::replace(&mut self.watch_review, false);
                // The first read only notes what is already there, unless the user asked for it
                // all: a playlist someone has been curating for years is not 900 downloads.
                let baseline = untouched && !want_all;
                // What the folder already holds. Only "Get all" consults it: the file names carry
                // the playlist position, and a song added at the top of the playlist shifts every
                // position below it, so the number under a file is no longer the number of the
                // song it holds. A check asks the id question instead -- "have I seen this song?"
                // -- which the shift cannot break.
                let folder = match watch::dir_of(&self.watches, &url) {
                    Some(d) => d,
                    None => engine::target_dir(
                        &self.settings.out_dir,
                        (!title.is_empty()).then_some(title.as_str()),
                    ),
                };
                let on_disk = numbers_on_disk(&folder);
                // "Get all" mirrors the folder: every song the playlist holds that is not there,
                // noted or not, which is what makes the button safe to press twice. A check queues
                // only ids it has never seen.
                // A song added at the top of a playlist takes the number of a file that is already
                // there. It goes to the end of the folder instead: arrival order is what the numbers
                // mean once the playlist starts moving, and nothing already downloaded is renamed.
                let mut spare = on_disk.iter().max().copied().unwrap_or(0) + 1;
                let mut fresh: Vec<Item> = items
                    .into_iter()
                    .filter(|i| if want_all { !on_disk.contains(&i.pos) } else { !seen.contains(&i.id) })
                    .map(|mut i| {
                        if !want_all && on_disk.contains(&i.pos) {
                            i.pos = spare;
                            spare += 1;
                        }
                        i
                    })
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
                    let name = if title.is_empty() { label.clone() } else { title.clone() };
                    self.watch_note = if want_all {
                        format!("{name}: all {} are already downloaded.", ids.len())
                    } else {
                        format!("{name}: nothing new.")
                    };
                } else {
                    watch::record(&mut self.watches, &url, &title, &[], now);
                    watch::save(&self.watches);
                    let name = if title.is_empty() { label.clone() } else { title.clone() };
                    self.watch_note = if review {
                        format!("{name}: {} ready to pick.", fresh.len())
                    } else {
                        format!("{name}: {} new — downloading.", fresh.len())
                    };
                    for it in &mut fresh {
                        it.selected = true;
                        it.status = Status::Queued;
                        // Each song carries the watch's own folder: a check can queue songs for
                        // several playlists at once, so the destination cannot live on the
                        // session the way it does for a pasted link.
                        it.dir = watch::dir_of(&self.watches, &url);
                    }
                    self.items = fresh;
                    self.stats = Stats::default();
                    self.saved.clear();
                    self.tab = Tab::Downloads;
                    // Recorded per song once it lands, so a failure is retried next check.
                    self.watch_active = Some(url);
                    if review {
                        self.phase = Phase::Review;
                        self.status = format!(
                            "{} video{} from {name}. Untick what you do not want, then press Download.",
                            self.items.len(),
                            if self.items.len() == 1 { "" } else { "s" }
                        );
                    } else {
                        self.begin_download(cx);
                    }
                }
            }
        }
        cx.notify();
    }

    /// Open everything a watch already holds — the deliberate "give me the whole playlist".
    ///
    /// It lands on the review screen rather than starting, so the format, the quality and the
    /// folder are visible and one click can never begin 182 downloads. `seen` is left alone, so
    /// backing out of the review costs the watch nothing.
    fn watch_get_all(&mut self, url: &str, cx: &mut Context<Self>) {
        self.watch_all = true;
        self.watch_review = true;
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

    /// Fetch the optional fast engine into the managed bin folder. It is the one download that
    /// is a convenience rather than a requirement, so it never takes the screen over: its own
    /// chip carries the percentage, and the log keeps the record.
    fn run_get_fast(&mut self, cx: &mut Context<Self>) {
        if self.grab_install.is_some() || self.tools.grab.is_some() {
            return;
        }
        self.grab_install = Some(0.0);
        let (tx, rx) = async_channel::unbounded();
        std::thread::spawn(move || {
            let last = std::cell::Cell::new(-1.0f32);
            let report = |p: f32| {
                if p - last.get() >= 0.01 || p >= 1.0 {
                    last.set(p);
                    let _ = tx.send_blocking(FastMsg::Progress(p));
                }
            };
            let done = tools::install_fast(&report);
            let _ = tx.send_blocking(FastMsg::Done(done));
        });
        Self::pump(cx, rx, Self::on_fast_msg);
        cx.notify();
    }

    fn on_fast_msg(&mut self, msg: FastMsg, cx: &mut Context<Self>) {
        match msg {
            FastMsg::Progress(p) => self.grab_install = Some(p),
            FastMsg::Done(done) => {
                self.grab_install = None;
                match done {
                    Ok(()) => {
                        // Re-detect rather than assume: the row disappears only if the binary
                        // really is where `find_grab` looks.
                        self.tools = tools::detect();
                        self.status = format!("Fast engine {} ready.", tools::FAST_VERSION);
                    }
                    Err(e) => self.status = format!("Fast engine: {e}"),
                }
                cx.notify();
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
            self.clip_offer = Some(urls.clone());
            // Forget the previous link's preview, and look up this one's: a banner that shows the
            // picture and title is a much better "is this the right video?" than a bare URL.
            self.clip_title = None;
            self.clip_thumb = None;
            self.clip_gen += 1;
            let gen = self.clip_gen;
            if let Some(id) = urls.first().and_then(|u| video_id(u)) {
                let url = urls[0].clone();
                let (tx, rx) = async_channel::unbounded::<ClipMsg>();
                std::thread::spawn(move || {
                    // Both are best-effort: no network just means the banner stays text-only.
                    let thumb = thumbs::fetch(&id);
                    let title = oembed_title(&url);
                    let _ = tx.send_blocking(ClipMsg::Ready { gen, title, thumb });
                });
                Self::pump(cx, rx, Self::on_clip_msg);
            }
            cx.notify();
        }
    }

    /// A preview arrived for the link on the clipboard. Ignored if the clipboard has moved on.
    fn on_clip_msg(&mut self, msg: ClipMsg, cx: &mut Context<Self>) {
        match msg {
            ClipMsg::Ready { gen, title, thumb } => {
                if gen != self.clip_gen {
                    return;
                }
                self.clip_title = title;
                self.clip_thumb = thumb;
                cx.notify();
            }
        }
    }

    fn accept_offer(&mut self, cx: &mut Context<Self>) {
        if let Some(urls) = self.clip_offer.take() {
            self.clip_title = None;
            self.clip_thumb = None;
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
        self.pace.clear();
        self.pace_at = 0;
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
            dir: it.dir.clone(),
        })
    }

    /// Everything a bug report needs, on the clipboard: versions, tool paths, the log tail.
    fn copy_diagnostics(&mut self, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(diagnostics(&self.tools, &self.settings)));
        self.status = format!("Diagnostics copied (log: {}).", logfile::path().display());
        cx.notify();
    }

    fn on_thumb(&mut self, (id, path): (String, PathBuf), cx: &mut Context<Self>) {
        if let Some(it) = self.items.iter_mut().find(|it| it.id == id) {
            it.thumb = Some(path.clone());
        }
        // History rows read the same cache by video id, so a fresh picture has to repaint them
        // too — nothing sets a field on those, the file itself is the state.
        cx.notify();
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
                            folder: match &it.dir {
                                Some(d) => d.clone(),
                                None => engine::target_dir(
                                    &self.session_dir,
                                    if self.settings.playlist_folders {
                                        it.playlist.as_deref()
                                    } else {
                                        None
                                    },
                                ),
                            },
                            path: saved,
                            when: util::now_secs(),
                        });
                    }
                    if matches!(st, Status::Done) {
                        // Stamp the completion: the ring around the ✓ is keyed by this, so it
                        // fires once for this finish instead of every repaint.
                        self.done_at.insert(it.id.clone(), util::now_secs() * 1000);
                        self.done_at.retain(|_, at| {
                            util::now_secs().saturating_mul(1000).saturating_sub(*at) < 60_000
                        });
                    }
                    it.status = st;
                }
                if let Some(e) = record {
                    history::append(&e);
                    // Same video twice = one row: the new download takes the old one's place at
                    // the top instead of stacking a duplicate beneath it.
                    self.history.retain(|old| old.id != e.id);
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
                    self.saved.insert(id.clone(), path);
                    // Delivered is delivered, even if the app is closed halfway through a
                    // playlist: only recording at the end of the session lost everything already
                    // sitting on disk, and the next check then counted it as new.
                    if let Some(url) = self.watch_active.clone() {
                        watch::record(
                            &mut self.watches,
                            &url,
                            "",
                            std::slice::from_ref(&id),
                            util::now_secs(),
                        );
                        watch::save(&self.watches);
                    }
                }
            }
            Msg::Progress { idx, p, speed, eta } => {
                if let Some(it) = self.items.get_mut(idx) {
                    // Six videos share one yt-dlp, so the engine never sends `Active` for the
                    // rows inside a batch — only progress for them. Without this their bars sat
                    // at zero and a moving playlist looked like a stuck one.
                    if matches!(it.status, Status::Queued) {
                        it.status = Status::Active;
                    }
                    if it.status != Status::Merging {
                        it.progress = p;
                        it.speed = speed;
                        it.eta = eta;
                    }
                }
                self.sample_pace();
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
                // Clean finishes get the wash and the confetti; a cancelled or failed run does
                // not pretend to be a celebration.
                if !self.cancelling && self.stats.total > 0 && self.stats.failed == 0 {
                    let now = util::now_secs() * 1000;
                    self.finished_ms = Some(now);
                    self.party_at = Some(now);
                }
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
        // Leaving History disarms the clear chip, so coming back never finds it half-pressed.
        self.clear_armed = false;
        // A tab click is a way out of the keyboard sheet too.
        self.shortcuts = false;
        self.tab = tab;
        cx.notify();
    }

    /// Clearing History asks twice: the first press arms the chip, the second one empties it.
    fn clear_history(&mut self, cx: &mut Context<Self>) {
        if !self.clear_armed {
            self.clear_armed = true;
            cx.notify();
            return;
        }
        history::clear();
        self.history.clear();
        self.clear_armed = false;
        cx.notify();
    }

    /// Back to the shipped settings, twice-pressed: everything on the Appearance page changes
    /// colour and density, so a stray click should not repaint the app.
    fn restore_defaults(&mut self, cx: &mut Context<Self>) {
        if !self.defaults_armed {
            self.defaults_armed = true;
            cx.notify();
            return;
        }
        self.defaults_armed = false;
        self.settings = Settings::default();
        set_palette(&self.settings);
        self.saver.submit(self.settings.clone());
        cx.notify();
    }

    /// Escape cancels a running session or leaves the review screen. Tab switching is bound as
    /// actions (`ToggleHistory`, `ShowDownloads`, `ShowHistory`) because the text input holds
    /// focus and swallows key handlers on the root element.
    fn on_key(&mut self, ev: &KeyDownEvent, cx: &mut Context<Self>) {
        if self.needs_setup() || ev.keystroke.key != "escape" {
            return;
        }
        // The sheet is the newest thing on screen, so it closes first.
        if self.shortcuts {
            self.shortcuts = false;
            cx.notify();
            return;
        }
        // The clipboard offer is the newest thing on screen, so it goes first: Escape should
        // take back the last thing that appeared, not something three sessions ago.
        if self.clip_offer.is_some() {
            self.clip_offer = None;
            self.clip_title = None;
            self.clip_thumb = None;
            cx.notify();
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

/// Blend `c` toward `to` (0..1). Plain arithmetic on palette values, so accent/theme switching
/// keeps working and no new hex is introduced (0xffffff, here and in `switch`, is the one exception).
fn mix(c: u32, to: u32, t: f32) -> u32 {
    let ch = |s: u32| {
        let a = ((c >> s) & 0xff) as f32;
        let b = ((to >> s) & 0xff) as f32;
        (a + (b - a) * t).round() as u32
    };
    (ch(16) << 16) | (ch(8) << 8) | ch(0)
}

/// A vertical sheen for a filled accent surface: lighter on top, a touch deeper at the bottom.
/// A macro so the call site never has to name GPUI's fill type.
macro_rules! sheen {
    ($c:expr) => {{
        let c: u32 = $c;
        linear_gradient(
            180.,
            linear_color_stop(rgb(mix(c, 0xffffff, 0.16)), 0.),
            linear_color_stop(rgb(mix(c, on_accent(), 0.14)), 1.),
        )
    }};
}

/// A faint accent wash across the top of the window. Absolute, so it takes no layout space, and
/// painted first so everything else sits on top of it. Keyed by the accent colour, so choosing a
/// new one makes the new wash bloom in rather than swap in a single frame.
fn aurora() -> AnyElement {
    let wash = div().absolute().top_0().left_0().w_full().h(px(260.)).bg(linear_gradient(
        180.,
        linear_color_stop(rgba(accent_alpha(0x1c)), 0.),
        linear_color_stop(rgba(pal().accent << 8), 1.), // same colour, alpha 0
    ));
    if !anim::motion() {
        return wash.into_any_element();
    }
    wash.with_animation(
        SharedString::from(format!("aurora-{:06x}", pal().accent)),
        Animation::new(Duration::from_millis(700)).with_easing(ease_out_quint()),
        |d, t| d.opacity(t),
    )
    .into_any_element()
}

/// A pill-shaped chip: accent fill and dark text when it is the chosen one, quiet otherwise.
/// Same id shape as `chip`.
fn tab_pill(id: (&'static str, usize), label: &str, active: bool) -> Stateful<Div> {
    // The accent fill is the chip's own background, not a plate child: a child wrapped for
    // animation stops being absolutely positioned (the wrapper is what the parent lays out), so
    // a faded plate pushed the label out of the pill instead of sitting behind it.
    div()
        .id(id)
        .flex()
        .items_center()
        .px_4()
        .py_1p5()
        .rounded_full()
        .text_sm()
        .font_weight(if active { FontWeight::SEMIBOLD } else { FontWeight::NORMAL })
        .cursor_pointer()
        .text_color(if active { rgb(on_accent()) } else { rgb(pal().subtext) })
        .when(active, |d| d.bg(rgb(pal().accent)))
        .when(!active, |d| d.hover(|s| s.bg(rgb(pal().surface0)).text_color(rgb(pal().text))))
        .child(label.to_string())
}

/// A tinted capsule carrying a status, in the colour of that status. `key` must change when the
/// status does: that is what makes it pop once per change and stay still otherwise.
fn status_pill(key: String, text: String, col: u32) -> AnyElement {
    let pill = div()
        .flex_none()
        .max_w(px(200.))
        .truncate()
        .px_2()
        .py_0p5()
        .rounded_full()
        .text_xs()
        .font_weight(FontWeight::MEDIUM)
        .text_color(rgb(col))
        .bg(rgba((col << 8) | 0x22))
        .child(text);
    anim::pop(pill, SharedString::from(format!("pill-{key}")), anim::motion())
}

/// A centred empty state: an accent badge, a title and a few quiet lines. `pulsing` breathes the
/// badge (used while fetching); pass `settings.animations && fetching`.
fn empty_state(glyph: &str, title: &str, lines: &[&str], pulsing: bool) -> Div {
    let badge = div()
        .w(px(72.))
        .h(px(72.))
        .mb_2()
        .rounded_full()
        .flex()
        .items_center()
        .justify_center()
        .text_3xl()
        .text_color(rgb(pal().accent))
        .bg(rgba(accent_alpha(0x1f)))
        .border_1()
        .border_color(rgba(accent_alpha(0x55)))
        .child(glyph.to_string());
    div()
        .size_full()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap_2()
        .child(if pulsing {
            anim::pulse(badge, "empty-pulse", true)
        } else {
            // Idle, so it drifts instead of breathing — alive, but not claiming to be working.
            anim::bob(badge, "empty-bob", true)
        })
        .child(div().text_xl().font_weight(FontWeight::BOLD).child(title.to_string()))
        .children(
            lines
                .iter()
                .map(|l| div().text_sm().text_color(rgb(pal().overlay)).child(l.to_string())),
        )
}

/// An on/off switch: a track with a knob that sits left (off) or right (on).
///
/// The knob's animation id carries `on`, so flipping the switch replays a slide from the far side
/// to its new home — a state-keyed animation with no per-frame bookkeeping. The one side effect
/// is that the same slide also plays when a Settings page opens with the switch already on;
/// that reads as the page settling in, so it is left in.
fn switch(id: (&'static str, usize), on: bool) -> Stateful<Div> {
    let knob = div().w(px(18.)).h(px(18.)).rounded_full().bg(rgb(0xffffff));
    let knob: AnyElement = if anim::motion() {
        knob
            .with_animation(
                SharedString::from(format!("knob-{}-{}-{}", id.0, id.1, on)),
                Animation::new(anim::KNOB).with_easing(ease_out_quint()),
                move |k, t| {
                    // `relative().left` shifts the drawing for this frame only; the flex position
                    // still has the knob where it belongs, so the layout never jumps.
                    k.relative().left(px(if on { -18.0 * (1.0 - t) } else { 18.0 * (1.0 - t) }))
                },
            )
            .into_any_element()
    } else {
        knob.into_any_element()
    };
    div()
        .id(id)
        .w(px(40.))
        .h(px(22.))
        .flex_none()
        .px_0p5()
        .rounded_full()
        .flex()
        .items_center()
        .cursor_pointer()
        .when(on, |d| d.justify_end().bg(sheen!(pal().accent)))
        .when(!on, |d| {
            d.justify_start().bg(rgb(pal().surface1)).hover(|s| s.bg(rgb(pal().overlay)))
        })
        .child(knob)
}

/// One segment of a joined control: a tighter `tab_pill`.
fn seg(id: (&'static str, usize), label: &str, active: bool) -> Stateful<Div> {
    tab_pill(id, label, active).px_3().py_1()
}

/// What the engine choice actually means, in the row that offers it. `grab_missing` outranks the
/// choice: a selection that cannot run is the thing worth saying.
fn engine_hint(engine: Engine, grab_missing: bool) -> &'static str {
    if grab_missing {
        return if tools::fast_available() {
            "Optional: press Download to fetch it"
        } else {
            "Not available for this system"
        };
    }
    match engine {
        Engine::Auto => "yt-dlp only where it is needed",
        Engine::YtDlp => "Always the command line: every feature, slower",
        Engine::Fast => "Always the bundled one: fastest; audio at 192k, subs as files",
    }
}

/// A label and a joined track of segments.
fn segmented(label: &str, chips: Vec<Stateful<Div>>) -> Div {
    div()
        .flex()
        .items_center()
        .gap_2()
        .child(div().text_xs().text_color(rgb(pal().overlay)).child(label.to_string()))
        .child(
            div()
                .flex()
                .items_center()
                .gap_0p5()
                .p_0p5()
                .rounded_full()
                .bg(rgb(pal().crust))
                .border_1()
                .border_color(rgb(pal().surface0))
                .children(chips),
        )
}

/// One setting on the Settings screen: label and hint on the left, its chips on the right.
fn setting_row(label: &str, hint: &str, chips: Vec<Stateful<Div>>) -> Div {
    div()
        .flex()
        .items_center()
        .justify_between()
        .gap_4()
        .py_2p5()
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap_0p5()
                .child(div().text_sm().child(label.to_string()))
                .child(
                    div()
                        .truncate()
                        .text_xs()
                        .text_color(rgb(pal().overlay))
                        .child(hint.to_string()),
                ),
        )
        .child(
            div()
                .flex_none()
                .max_w(px(520.))
                .flex()
                .flex_wrap()
                .justify_end()
                .gap_1p5()
                .children(chips),
        )
}

/// A titled group of `setting_row`s in one card, with hairlines between rows.
fn section(title: &str, rows: Vec<Div>) -> Div {
    let last = rows.len().saturating_sub(1);
    div()
        .flex()
        .flex_col()
        .gap_2()
        .child(
            div()
                .px_1()
                .text_xs()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(rgb(pal().accent))
                .child(title.to_uppercase()),
        )
        .child(card().px_4().flex().flex_col().children(rows.into_iter().enumerate().map(
            |(i, r)| {
                if i < last {
                    r.border_b_1().border_color(rgb(pal().surface0))
                } else {
                    r
                }
            },
        )))
}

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
        .active(|s| s.bg(rgba(accent_alpha(0x40))))
        .child(label.to_string())
}

/// An accent chip carries its colour on itself — a dot and the label in that colour, so the row
/// demonstrates what picking it does rather than describing it. The label only wears the accent on
/// the dark table: those pastels are tuned for Mocha, and on Latte's pale crust Mauve is 1.9:1 and
/// Amber 1.2:1, so there the dot alone carries the colour and the label stays legible.
fn accent_chip(id: (&'static str, usize), a: Accent, active: bool) -> Stateful<Div> {
    let p = pal();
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
        .border_color(if active { rgb(a.rgb()) } else { rgb(p.surface1) })
        .bg(if active { rgba((a.rgb() << 8) | 0x26) } else { rgb(p.crust) })
        .text_color(rgb(if p.light { p.text } else { a.rgb() }))
        .hover(|s| s.bg(rgb(pal().surface0)))
        .child(
            div()
                .w(px(10.))
                .h(px(10.))
                .flex_none()
                .rounded_full()
                .bg(rgb(a.rgb()))
                // A pastel dot on Latte's pale crust has nothing to sit against; a hairline
                // in the surface colour gives it an edge without inventing a new hex.
                .when(p.light, |d| d.border_1().border_color(rgb(p.surface1))),
        )
        .child(
            Accent::ALL
                .iter()
                .find(|(v, _)| *v == a)
                .map(|(_, name)| name.to_string())
                .unwrap_or_default(),
        )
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
        .text_color(rgb(on_accent()))
        .text_xs()
        .flex()
        .items_center()
        .justify_center()
        .child(if on { "✓" } else { "" })
}

/// The picture in a queue row, by density. One source for both the image and the row it sits in,
/// so the two cannot drift apart.
fn thumb_size(d: Density) -> (f32, f32) {
    match d {
        Density::Comfy => (96.0, 54.0),
        Density::Compact => (64.0, 36.0),
    }
}

/// The queue rows a filter keeps: only videos, and only those whose title or playlist answers to
/// `query` (lowercased by the caller). Playlist bands step aside — a heading with nothing under
/// it is a heading that lies.
fn hit_rows(rows: &[QueueRow], items: &[engine::Item], query: &str) -> Vec<usize> {
    rows.iter()
        .enumerate()
        .filter(|(_, r)| match r {
            QueueRow::Item(i) => items.get(*i).is_some_and(|it| {
                it.title.to_lowercase().contains(query)
                    || it
                        .playlist
                        .as_deref()
                        .is_some_and(|p| p.to_lowercase().contains(query))
            }),
            QueueRow::Head { .. } => false,
        })
        .map(|(ix, _)| ix)
        .collect()
}

/// Height of one queue row. `uniform_list` needs it identical for every row, so it is derived from
/// the setting rather than measured: the thumbnail, plus the air `Density` asks for on both sides
/// (`Density::pad`), plus the wrapper's half-pixel padding at top and bottom. Comfy stays at the
/// 76 px this row was drawn at before; Compact genuinely tightens instead of only shrinking the
/// picture.
fn row_height(d: Density) -> f32 {
    thumb_size(d).1 + 2.0 * d.pad() + 2.0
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

/// The numbers already sitting in a folder, read from the names the engine writes.
///
/// A watch that holds most of its playlist must not walk the songs it already has: each one
/// costs a YouTube lookup only to be told the file is there. The file-name prefix is the record
/// of it -- `007 - Title.ext` means position 7 is home -- so this is one directory read instead
/// of two hundred round trips.
fn numbers_on_disk(dir: &std::path::Path) -> std::collections::HashSet<usize> {
    let mut have = std::collections::HashSet::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return have;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let digits: String = name.chars().take_while(|c| c.is_ascii_digit()).collect();
        let rest = &name[digits.len()..];
        // `NNN - Title` only: a song whose own name starts with a year is not item 1985.
        if digits.is_empty() || digits.len() > 4 || !rest.starts_with(" - ") {
            continue;
        }
        if let Ok(n) = digits.parse::<usize>() {
            have.insert(n);
        }
    }
    have
}

/// Seconds left for a whole queue, from a window of `(ms, sum of row fractions)` samples.
/// Deliberately simple: the slope of what has actually moved beats a guess at file sizes, and
/// it needs no extra network call before the first byte.
fn eta_from(pace: &std::collections::VecDeque<(u64, f32)>, remaining: f32) -> Option<u64> {
    let (first, last) = (pace.front()?, pace.back()?);
    let secs = last.0.saturating_sub(first.0) as f32 / 1000.0;
    let gained = last.1 - first.1;
    // A window shorter than a few seconds, or a queue that has not moved, says nothing.
    if secs < 3.0 || gained <= 0.0 || remaining <= 0.0 {
        return None;
    }
    let left = remaining / gained * secs;
    (left.is_finite() && left < 86_400.0).then(|| left.round() as u64)
}

/// "~40 sec left" / "~6 min left" / "~1 h 20 min left". Rounded to whatever reads naturally
/// at that distance: nobody wants seconds on an hour-long job.
fn fmt_left(secs: u64) -> Option<String> {
    match secs {
        0..=2 => None,
        3..=90 => Some(format!("~{secs} sec left")),
        91..=3_599 => Some(format!("~{} min left", (secs + 30) / 60)),
        _ => Some(format!("~{} h {} min left", secs / 3600, secs % 3600 / 60)),
    }
}

/// Width of one tab slot in the header. Fixed, because the sliding indicator behind them is
/// positioned as `index * TAB_W` — a strip that sized itself to its labels would need measurement
/// on every repaint just to know where to draw a pill.
const TAB_W: f32 = 96.0;

/// Height of a playlist band in the queue.
const GROUP_H: f32 = 34.0;

/// Flatten the queue into lines: a playlist band above each run of two or more videos from the
/// same playlist, then the videos. Single videos get no band — a header over one row is noise.
fn build_queue_rows(items: &[Item]) -> Vec<QueueRow> {
    let mut out = Vec::with_capacity(items.len());
    let mut i = 0;
    while i < items.len() {
        let group = items[i].playlist.clone();
        let mut j = i + 1;
        while j < items.len() && items[j].playlist == group {
            j += 1;
        }
        if let Some(name) = group.as_ref() {
            if j - i >= 2 {
                out.push(QueueRow::Head { title: name.clone(), count: j - i });
            }
        }
        for k in i..j {
            out.push(QueueRow::Item(k));
        }
        i = j;
    }
    out
}

/// A short, stable tag for a status. Animation ids embed it, so it must change exactly when the
/// status does — that is what gives each transition its own entrance.
fn status_key(s: &Status) -> &'static str {
    match s {
        Status::Queued => "queued",
        Status::Active => "active",
        Status::Merging => "merging",
        Status::Done => "done",
        Status::Skipped => "skipped",
        Status::Failed(_) => "failed",
        Status::Cancelled => "cancelled",
    }
}

/// " 12.34MiB/s" → bytes per second. yt-dlp prints MiB/s, KiB/s and GiB/s; the fast engine prints
/// the short forms. Anything unparseable (an empty string between updates) is simply not counted.
fn parse_speed(s: &str) -> Option<f64> {
    let s = s.trim();
    let cut = s.find(|c: char| !(c.is_ascii_digit() || c == '.'))?;
    let (num, rest) = s.split_at(cut);
    let v: f64 = num.parse().ok()?;
    let unit = rest.trim().trim_end_matches("/s").trim();
    let mult = match unit {
        "B" => 1.0,
        "KiB" | "K" => 1024.0,
        "MiB" | "M" => 1024.0 * 1024.0,
        "GiB" | "G" => 1024.0 * 1024.0 * 1024.0,
        _ => return None,
    };
    Some(v * mult)
}

/// Bytes per second in the compact form the summary line has room for.
fn human_speed(bps: f64) -> String {
    const MB: f64 = 1024.0 * 1024.0;
    if bps >= MB {
        format!("{:.1} MB/s", bps / MB)
    } else if bps >= 1024.0 {
        format!("{:.0} KB/s", bps / 1024.0)
    } else {
        format!("{:.0} B/s", bps)
    }
}

/// The 11-character video id in a YouTube URL, if it points at a single video. Playlist links
/// have no oEmbed preview, so they return None and the banner stays text-only.
fn video_id(url: &str) -> Option<String> {
    fn take(s: &str) -> Option<String> {
        let id: String = s
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
            .take(11)
            .collect();
        (id.len() == 11).then_some(id)
    }
    if let Some(rest) = url.split("v=").nth(1) {
        if let Some(id) = take(rest) {
            return Some(id);
        }
    }
    for pat in ["youtu.be/", "/shorts/", "/embed/", "/live/"] {
        if let Some(rest) = url.split(pat).nth(1) {
            if let Some(id) = take(rest) {
                return Some(id);
            }
        }
    }
    None
}

/// Percent-encode everything except the unreserved characters, for use in a query string.
fn pct(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 16);
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The video's title from YouTube's oEmbed endpoint — public, keyless, and it answers in one
/// request without fetching any of the video.
fn oembed_title(url: &str) -> Option<String> {
    let endpoint = format!("https://www.youtube.com/oembed?format=json&url={}", pct(url));
    let body = ureq::get(&endpoint)
        .timeout(std::time::Duration::from_secs(6))
        .call()
        .ok()?
        .into_string()
        .ok()?;
    let v: serde_json::Value = serde_json::from_str(&body).ok()?;
    v.get("title")?.as_str().map(|s| s.to_string())
}

/// Fourteen dots thrown out of the finished card, each with its own angle, reach and colour.
/// Absolutely positioned, so nothing in the card moves while they fly.
fn confetti(seed: u64) -> Vec<AnyElement> {
    if !anim::motion() {
        return Vec::new();
    }
    let colors = [pal().accent, pal().green, pal().yellow];
    (0..anim::PARTY_DOTS)
        .map(|i| {
            let angle = i as f32 * std::f32::consts::TAU / anim::PARTY_DOTS as f32 + 0.4;
            let reach = 90.0 + (i % 4) as f32 * 22.0;
            let dx = angle.cos() * reach;
            // Biased downward: they should fall, not hover.
            let dy = angle.sin() * reach * 0.55 + 34.0;
            let col = colors[i % colors.len()];
            div()
                .absolute()
                // Out of the ✓ badge, not the middle of the card: the tick is what they celebrate.
                .left(px(54.))
                .top(relative(0.5))
                .w(px(6.))
                .h(px(6.))
                .rounded_full()
                .bg(rgb(col))
                .with_animation(
                    SharedString::from(format!("party-{seed}-{i}")),
                    Animation::new(anim::PARTY).with_easing(ease_out_quint()),
                    move |d, t| d.ml(px(dx * t)).mt(px(dy * t)).opacity(1.0 - t),
                )
                .into_any_element()
        })
        .collect()
}

/// A progress track. `alive` adds the travelling shine: only bars that are actually working get
/// it, so a finished green bar sits still.
fn progress_bar(frac: f32, color: u32, height: f32, alive: bool) -> Div {
    let fill = div()
        .h_full()
        .w(relative(frac.clamp(0.0, 1.0)))
        .rounded_full()
        .overflow_hidden()
        .bg(sheen!(color))
        .when(alive, |d| d.child(anim::shine(true)));
    div()
        .h(px(height))
        .w_full()
        .rounded_full()
        .overflow_hidden()
        .bg(rgb(pal().surface0))
        .child(fill)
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
        .px_5()
        .py_2p5()
        .rounded_xl()
        .font_weight(FontWeight::BOLD)
        .text_color(rgb(on_accent()))
        .bg(sheen!(color))
        .cursor_pointer()
        .active(|s| s.opacity(0.8))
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

    /// Like `opt`, but drawn as a joined segmented control.
    fn opt_seg<T: Copy + PartialEq + 'static>(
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
                seg((id, i), label, current == value).on_click(cx.listener(
                    move |this, _, _, cx| this.edit(cx, |s| set(s, value)),
                ))
            })
            .collect()
    }

    /// A boolean setting as a switch; clicking writes the opposite value.
    fn toggle(
        &self,
        cx: &mut Context<Self>,
        id: &'static str,
        current: bool,
        set: fn(&mut Settings, bool),
    ) -> Vec<Stateful<Div>> {
        vec![switch((id, 0), current).on_click(cx.listener(
            move |this, _, _, cx| this.edit(cx, |s| set(s, !current)),
        ))]
    }

    /// The four tabs, with one accent pill sliding behind the active one.
    ///
    /// The pill is a single element whose `left` comes from `tab_x` (eased in `step_animations`),
    /// not four backgrounds swapping — that is what makes it slide. Each slot is a fixed `TAB_W`
    /// wide so the pill's position is arithmetic instead of measurement.
    fn tab_strip(&self, cx: &mut Context<Self>) -> Div {
        let labels: [String; 4] = [
            "Downloads".to_string(),
            if self.history.is_empty() {
                "History".to_string()
            } else {
                format!("History ({})", self.history.len())
            },
            if self.watches.is_empty() {
                "Watching".to_string()
            } else {
                format!("Watching ({})", self.watches.len())
            },
            "Settings".to_string(),
        ];
        let tabs = [Tab::Downloads, Tab::History, Tab::Watching, Tab::Settings];
        let active = self.tab;
        div()
            .relative()
            .flex()
            .items_center()
            .h(px(30.))
            .child(
                div()
                    .absolute()
                    .top(px(0.))
                    .left(px(self.tab_x))
                    .h_full()
                    .w(px(TAB_W))
                    .rounded_full()
                    .bg(sheen!(pal().accent)),
            )
            .children(labels.iter().zip(tabs).enumerate().map(|(i, (label, tab))| {
                let is_active = tab == active;
                div()
                    .id(("slot", i))
                    .w(px(TAB_W))
                    .h_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .truncate()
                    .cursor_pointer()
                    .text_sm()
                    .font_weight(if is_active { FontWeight::SEMIBOLD } else { FontWeight::NORMAL })
                    .text_color(if is_active { rgb(on_accent()) } else { rgb(pal().subtext) })
                    .when(!is_active, |d| d.hover(|s| s.text_color(rgb(pal().text))))
                    .child(label.clone())
                    .on_click(cx.listener(move |this, _, _, cx| this.set_tab(tab, cx)))
            }))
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
                    .child(img(logo_path()).w(px(40.)).h(px(40.)))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .child(div().text_xl().font_weight(FontWeight::BOLD).child("ytgrab")),
                    ),
            )
            .when(tabs, |d| {
                d.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_3()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_1()
                                .p_1()
                                .rounded_full()
                                .bg(rgb(pal().crust))
                                .border_1()
                                .border_color(rgb(pal().surface0))
                                .child(self.tab_strip(cx)),
                        )
                        .children(self.newer.clone().map(|v| {
                            // The chip is the whole feature: it says a newer build exists and
                            // where to get it. Swapping the exe needs a signed chain, not a chip.
                            chip(("app-update", 0), &format!("↑ ytgrab {v}"), true).on_click(
                                cx.listener(move |_, _, _, _| util::open_url(&update::url(&v))),
                            )
                        }))
                        .when(self.phase == Phase::Idle, |d| {
                            let label = match &self.outdated {
                                Some(v) => format!("Update yt-dlp → {v}"),
                                None => "Update yt-dlp".to_string(),
                            };
                            d.child(chip(("update", 0), &label, self.outdated.is_some()).on_click(
                                cx.listener(|this, _, _, cx| this.run_update(cx)),
                            ))
                        })
                        .child(
                            chip(("shortcuts", 0), "?", self.shortcuts).on_click(
                                cx.listener(|this, _, _, cx| this.toggle_shortcuts(cx)),
                            ),
                        ),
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
                d.child(progress_bar(progress, pal().accent, 8.0, true))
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
        // With a preview, the video's own title is the headline and the URL drops to a caption.
        let heading = if more > 0 {
            format!("{} YouTube links on your clipboard", urls.len())
        } else {
            "YouTube link on your clipboard".to_string()
        };
        let headline = self.clip_title.clone().unwrap_or(heading);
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
            .when_some(self.clip_thumb.clone(), |d, path| {
                d.child(
                    img(path)
                        .w(px(72.))
                        .h(px(40.))
                        .flex_none()
                        .rounded_md()
                        .border_1()
                        .border_color(rgb(pal().surface1))
                        .object_fit(ObjectFit::Cover),
                )
            })
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .truncate()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(pal().text))
                            .child(headline),
                    )
                    .child(div().truncate().text_xs().text_color(rgb(pal().overlay)).child(first)),
            )
            .child(
                primary_button("offer-go", "⬇".into(), pal().accent)
                    .px_4()
                    .py_1()
                    .text_base()
                    .on_click(cx.listener(|this, _, _, cx| this.accept_offer(cx))),
            )
            .child(chip(("offer-no", 0), "✕", false).on_click(cx.listener(
                |this, _, _, cx| {
                    this.clip_offer = None;
                    this.clip_title = None;
                    this.clip_thumb = None;
                    cx.notify();
                },
            )))
    }

    fn input_card(&self, window: &Window, cx: &mut Context<Self>) -> Div {
        let editable = self.phase == Phase::Idle;
        let focused = self.input.read(cx).focus_handle.is_focused(window);
        let links = util::split_urls(self.input.read(cx).text()).len();

        let (label, color) = match self.phase {
            Phase::Idle => ("⬇".to_string(), pal().accent),
            Phase::Review => (format!("⬇ {}", self.selected_count()), pal().accent),
            Phase::Fetching | Phase::Running => ("✕".to_string(), pal().red),
        };

        card()
            .flex()
            .items_center()
            .gap_3()
            .p_3()
            .rounded_2xl()
            .shadow_md()
            .border_color(if focused && editable { rgba(accent_alpha(0x80)) } else { rgb(pal().surface1) })
            .child({
                let field = div()
                    .flex_1()
                    .min_w_0()
                    .h(px(48.))
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_4()
                    .rounded_xl()
                    .bg(rgb(pal().crust))
                    .border_1()
                    .border_color(if focused && editable { rgb(pal().accent) } else { rgb(pal().surface0) })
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
                    });
                // The focus ring fades between its two colours rather than snapping: focus is a
                // state, so the animation id carries it.
                field
                    .with_animation(
                        SharedString::from(format!("field-{}", focused && editable)),
                        Animation::new(anim::KNOB).with_easing(ease_out_quint()),
                        move |d, t| {
                            let hot = focused && editable;
                            let c = if hot {
                                mix(pal().surface0, pal().accent, t)
                            } else {
                                mix(pal().accent, pal().surface0, t)
                            };
                            d.border_color(rgb(c))
                        },
                    )
                    .into_any_element()
            })
            .when(editable, |d| {
                d.child(
                    div()
                        .id("paste")
                        .h(px(48.))
                        .flex()
                        .items_center()
                        .px_4()
                        .rounded_xl()
                        .bg(rgb(pal().surface0))
                        .cursor_pointer()
                        .hover(|s| s.bg(rgb(pal().surface1)))
                        .active(|s| s.bg(rgba(accent_alpha(0x40))))
                        .on_click(cx.listener(|this, _, _, cx| this.paste_button(cx)))
                        .child("⧉"),
                )
            })
            .child(
                // A tinted ring behind the button: a glow without the shadow API. It follows the
                // button's colour, so it turns red while the button says Cancel. With a link
                // waiting and nothing running it also breathes — it is the only thing to press.
                anim::pulse(
                    div()
                    .p_1()
                    .rounded_2xl()
                    .bg(rgba((color << 8) | 0x2e))
                    .child(
                        primary_button("primary", label, color)
                            .h(px(42.))
                            .flex()
                            .items_center()
                            // The label is an icon now: a fixed width keeps the button the same
                            // target as ⇩ → ⇩ 12 → ✕, and a larger size keeps it legible.
                            .text_xl()
                            .min_w(px(76.))
                            .justify_center()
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
                    ),
                    "primary-halo",
                    editable && links > 0,
                ),
            )
    }

    /// The Settings screen: a sidebar of sections on the left, the open section on the right.
    /// Options apply as they are clicked; the absence of a Save button is the point.
    fn settings_view(&self, cx: &mut Context<Self>) -> Div {
        const PAGES: [&str; 5] = ["Download", "Content", "Behaviour", "Appearance", "Data"];
        let page = self.settings_page.min(PAGES.len() - 1);

        let nav: Vec<Stateful<Div>> = PAGES
            .iter()
            .enumerate()
            .map(|(i, name)| {
                div()
                    .id(("snav", i))
                    .px_3()
                    .py_2()
                    .rounded_xl()
                    .text_sm()
                    .cursor_pointer()
                    .font_weight(if page == i { FontWeight::SEMIBOLD } else { FontWeight::NORMAL })
                    .text_color(if page == i { rgb(on_accent()) } else { rgb(pal().subtext) })
                    .when(page == i, |d| d.bg(sheen!(pal().accent)))
                    .when(page != i, |d| {
                        d.hover(|s| s.bg(rgb(pal().surface0)).text_color(rgb(pal().text)))
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.settings_page = i;
                        // A half-pressed destructive chip should not follow you to another page.
                        this.defaults_armed = false;
                        cx.notify();
                    }))
                    .child(name.to_string())
            })
            .collect();

        let mut content = div().flex().flex_col().gap_3().pb_4().child(self.options_card(cx, false));
        if page == PAGES.len() - 1 {
            content = content.child(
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
            );
        }

        div()
            .flex_1()
            .min_h_0()
            .flex()
            .gap_6()
            .child(
                div()
                    .w(px(176.))
                    .flex_none()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .children(nav),
            )
            .child(
                div()
                    .id("settings")
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(content),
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
                chip(("pr", label.len()), "↗", false).on_click(
                    cx.listener(move |_, _, _, _| util::reveal(&target)),
                ),
            )
    }

    /// The download screen's one row of choices (`only_basics`), or the open Settings section.
    /// Same fields and click handlers as ever; the Settings page is grouped into sections and the
    /// sidebar in `settings_view` picks which one shows.
    fn options_card(&self, cx: &mut Context<Self>, only_basics: bool) -> Div {
        let st = self.settings.clone();
        let grab_missing = self.tools.grab.is_none();

        if only_basics {
            let format = self.opt_seg(cx, "fmt", &Format::ALL, st.format, |s, v| s.format = v);
            let quality = self.opt_seg(cx, "q", &Quality::ALL, st.quality, |s, v| s.quality = v);
            return card().px_4().py_3().child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_x_5()
                    .gap_y_2()
                    .child(segmented("Format", format))
                    .when(st.format != Format::Mp3, |d| d.child(segmented("Quality", quality)))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .id("save-to")
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .px_3()
                                    .py_1()
                                    .rounded_full()
                                    .bg(rgb(pal().crust))
                                    .border_1()
                                    .border_color(rgb(pal().surface0))
                                    .cursor_pointer()
                                    .hover(|s| s.bg(rgb(pal().surface0)))
                                    .active(|s| s.bg(rgba(accent_alpha(0x40))))
                                    .on_click(cx.listener(|this, _, _, cx| this.pick_folder(cx)))
                                    .child(div().text_xs().text_color(rgb(pal().overlay)).child("Save to"))
                                    .child(
                                        div()
                                            .max_w(px(260.))
                                            .truncate()
                                            .text_sm()
                                            .text_color(rgb(pal().subtext))
                                            .child(st.out_dir.display().to_string()),
                                    ),
                            )
                            .child(chip(("folder", 1), "↗", false).on_click(
                                cx.listener(|this, _, _, _| util::reveal(&this.settings.out_dir)),
                            )),
                    )
                    .when(grab_missing && tools::fast_available(), |d| {
                        d.child(
                            div()
                                .text_xs()
                                .text_color(rgb(pal().yellow))
                                .child("Fast engine: optional, available in Settings"),
                        )
                    }),
            );
        }

        let format = self.opt(cx, "fmt", &Format::ALL, st.format, |s, v| s.format = v);
        let engine = self.opt(cx, "eng", &Engine::ALL, st.engine, |s, v| s.engine = v);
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
        let subs = self.toggle(cx, "subs", st.subtitles, |s, v| s.subtitles = v);
        let sub_lang = self.opt(cx, "slang", &SubLang::ALL, st.sub_langs, |s, v| s.sub_langs = v);
        let meta = self.toggle(cx, "meta", st.embed_meta, |s, v| s.embed_meta = v);
        let mut archive = self.toggle(cx, "arch", st.use_archive, |s, v| s.use_archive = v);
        // "Reset" left people guessing what it resets; the list is what it forgets.
        archive.push(
            chip(("arch-reset", 0), "Forget", false)
                .on_click(cx.listener(|this, _, _, cx| this.reset_archive(cx))),
        );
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
        let clip = self.toggle(cx, "clip", st.watch_clipboard, |s, v| s.watch_clipboard = v);
        let notify = self.toggle(cx, "note", st.notify_done, |s, v| s.notify_done = v);
        let motion = self.toggle(cx, "anim", st.animations, |s, v| s.animations = v);
        let open_done = self.toggle(cx, "opendone", st.open_when_done, |s, v| s.open_when_done = v);
        let pl_folders = self.toggle(cx, "plfold", st.playlist_folders, |s, v| s.playlist_folders = v);
        let history_limit = self.opt(
            cx,
            "hist",
            &[(50usize, "50"), (100, "100"), (200, "200"), (0, "All")],
            st.history_limit,
            |s, v| s.history_limit = v,
        );
        let save_to = vec![
            chip(("folder", 0), "Change", false)
                .on_click(cx.listener(|this, _, _, cx| this.pick_folder(cx))),
            chip(("folder", 1), "↗", false)
                .on_click(cx.listener(|this, _, _, _| util::reveal(&this.settings.out_dir))),
        ];
        let sweep = vec![chip(("sweep", 0), "Clean temp files", false)
            .on_click(cx.listener(|this, _, _, cx| this.sweep_partials(cx)))];
        let diag = vec![chip(("diag", 0), "Copy diagnostics", false)
            .on_click(cx.listener(|this, _, _, cx| this.copy_diagnostics(cx)))];

        let out_dir_text = st.out_dir.display().to_string();
        // The hint describes the engine that is actually chosen, not whichever one leads the
        // list: a row reading "Auto …" under a Fast selection is telling a small lie.
        let hint = engine_hint(st.engine, grab_missing);

        let mut download = vec![setting_row("Format", "Container for finished files", format)];
        if st.format != Format::Mp3 {
            download.push(setting_row("Quality", "Tallest video to fetch", quality));
        }
        download.push(setting_row("Engine", hint, engine));
        // The fast engine is the app's own download: upstream's Linux tarball lacks the cookie
        // fix, so both the Windows and the Linux binary come from our release. The row exists
        // only while it is missing.
        if grab_missing && tools::fast_available() {
            let control = match self.grab_install {
                // The percentage on an active chip is the whole message; the ⧗ glyph is not in
                // the bundled font and came out as a box.
                Some(p) => chip(("grab", 0), &format!("{:.0}%", p * 100.0), true),
                None => chip(("grab", 0), "Download", false)
                    .on_click(cx.listener(|this, _, _, cx| this.run_get_fast(cx))),
            };
            download.push(setting_row(
                "Fast engine",
                "Optional, ~12 MB: 2–3× faster on the videos it can take",
                vec![control],
            ));
        }
        download.push(setting_row("Parallel", "Downloads running at once", parallel));
        download.push(setting_row("Speed limit", "Cap applies to each download", limit));
        download.push(setting_row("Skip downloaded", "Remember what was already fetched", archive));
        download.push(setting_row("Playlist folders", "Save each playlist in its own folder", pl_folders));
        download.push(setting_row("Save to", &out_dir_text, save_to));

        let sections: Vec<Div> = vec![
            section("Download", download),
            section(
                "Content",
                vec![
                    setting_row("Subtitles", "Download subtitle files", subs),
                    setting_row("Subtitle languages", "Which tracks to ask for", sub_lang),
                    setting_row("Cover + tags", "Embed thumbnail and metadata", meta),
                    setting_row("SponsorBlock", "Mark or cut sponsor segments", sponsor),
                    setting_row("Browser cookies", "For age-gated or private videos", cookies),
                ],
            ),
            section(
                "Behaviour",
                vec![
                    setting_row("On paste", "Start the moment a link lands, or wait", paste),
                    setting_row("Playlists", "Review the list first, or download everything", review),
                    setting_row("Clipboard", "Offer YouTube links you copy", clip),
                    setting_row("Notify when done", "Desktop notification at the end", notify),
                    setting_row("Open when done", "Play the file when a single video finishes", open_done),
                ],
            ),
            section(
                "Appearance",
                vec![
                    setting_row("Accent", "Buttons, progress and selection", accent),
                    setting_row("Theme", "Dark, light, or follow Windows", theme),
                    setting_row("Density", "How much air each row gets", density),
                    setting_row("Animations", "Off is the reduced-motion switch", motion),
                ],
            ),
            section(
                "Data",
                vec![
                    setting_row("History size", "Rows to keep in History", history_limit),
                    setting_row("Leftovers?", "Remove half-finished temp files", sweep),
                    setting_row("Trouble?", "Copy a report to paste into a bug", diag),
                    setting_row(
                        "Settings",
                        "Put every option back the way it shipped",
                        if self.defaults_armed {
                            vec![chip(("defs", 1), "Replace every setting?", false)
                                .text_color(rgb(pal().red))
                                .on_click(cx.listener(|this, _, _, cx| this.restore_defaults(cx)))]
                        } else {
                            vec![chip(("defs", 0), "Restore defaults", false)
                                .on_click(cx.listener(|this, _, _, cx| this.restore_defaults(cx)))]
                        },
                    ),
                ],
            ),
        ];
        let last = sections.len() - 1;
        sections.into_iter().nth(self.settings_page.min(last)).unwrap_or_else(div)
    }

    /// Milliseconds since a stored moment. `None` when the moment never happened.
    fn since(&self, at: Option<u64>) -> Option<u64> {
        let at = at?;
        Some(util::now_secs().saturating_mul(1000).saturating_sub(at))
    }

    /// Total throughput of the rows that are actually downloading, e.g. "↓ 12.4 MB/s · 3 active".
    /// Summed from the per-row speed strings rather than tracked separately: yt-dlp already
    /// reports them and a second counter would be a second source of truth.
    fn active_speed(&self) -> Option<String> {
        let mut bps = 0.0;
        let mut n = 0;
        for it in &self.items {
            if matches!(it.status, Status::Active | Status::Merging) {
                if let Some(v) = parse_speed(&it.speed) {
                    bps += v;
                    n += 1;
                }
            }
        }
        (n > 0).then(|| format!("↓ {}  ·  {n} active", human_speed(bps)))
    }

    /// Note how far the whole queue has got. Called from every batch of progress messages, but
    /// kept to one sample a second: at that spacing the slope is a real rate rather than jitter.
    fn sample_pace(&mut self) {
        let now = util::now_secs().saturating_mul(1000);
        if now.saturating_sub(self.pace_at) < 900 {
            return;
        }
        self.pace_at = now;
        let done: f32 = self.items.iter().filter(|i| i.selected).map(bar_target).sum();
        self.pace.push_back((now, done));
        while self.pace.len() > 30 {
            self.pace.pop_front();
        }
    }

    /// Time left for the whole queue, while a playlist is running. A single video already shows
    /// its own ETA on its row, so this only speaks up when there is something to add up.
    fn eta_text(&self) -> Option<String> {
        if self.phase != Phase::Running || self.stats.total < 2 {
            return None;
        }
        let remaining = self.stats.total as f32 - self.pace.back()?.1;
        fmt_left(eta_from(&self.pace, remaining)?)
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
                        .child(chip(("sel", 2), "✕", false).on_click(
                            cx.listener(|this, _, _, cx| this.discard(cx)),
                        )),
                );
        }

        let stats = self.stats;
        let retry_count = stats.failed + stats.cancelled;
        let finished = !running && stats.total > 0 && stats.done == stats.total;
        let idle = self.phase == Phase::Idle;
        if finished && idle {
            let done_card = card()
                .flex()
                .items_center()
                .justify_between()
                .gap_3()
                .px_4()
                .py_3()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_3()
                        .child(
                            div()
                                .w(px(36.))
                                .h(px(36.))
                                .flex_none()
                                .rounded_full()
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_lg()
                                .font_weight(FontWeight::BOLD)
                                .text_color(rgb(on_accent()))
                                .bg(sheen!(pal().green))
                                .child("✓"),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .child(div().text_lg().font_weight(FontWeight::BOLD).child(
                                    if stats.total == 1 {
                                        "Downloaded".to_string()
                                    } else {
                                        format!("All {} downloaded", stats.total)
                                    },
                                ))
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(rgb(pal().overlay))
                                        .child("Saved and ready to open."),
                                ),
                        ),
                )
                .child(
                    primary_button("open-result", "↗".into(), pal().accent).on_click(
                        cx.listener(|this, _, _, _| util::reveal(&this.result_target())),
                    ),
                );
            // The card flushes green once, keyed by the finish time, and confetti flies out of
            // its badge. Tinting the card's own background rather than laying a wash over the
            // top keeps the text and the tick at full contrast while it flashes.
            let seed = self.finished_ms.unwrap_or(0);
            let mut wrap = div().relative();
            if anim::motion() {
                wrap = wrap.child(done_card.with_animation(
                    SharedString::from(format!("flash-{seed}")),
                    Animation::new(anim::FLASH).with_easing(ease_out_quint()),
                    |d, t| d.bg(rgb(mix(pal().base, pal().green, 0.22 * (1.0 - t)))),
                ));
            } else {
                wrap = wrap.child(done_card);
            }
            if let Some(age) = self.since(self.party_at) {
                if age < anim::PARTY.as_millis() as u64 {
                    wrap = wrap.children(confetti(self.party_at.unwrap_or(0)));
                }
            }
            return wrap;
        }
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
                            .child(
                                div()
                                    .text_2xl()
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(rgb(if finished { pal().green } else { pal().accent }))
                                    .child(format!("{:.0}%", self.overall_shown * 100.0)),
                            )
                            .when(retry_count > 0 && idle, |d| {
                                d.child(
                                    chip(("retry", 0), &format!("↻ {retry_count}"), false)
                                        .on_click(cx.listener(|this, _, _, cx| this.retry(cx))),
                                )
                            })
                            .when(stats.done > 0 && idle, |d| {
                                d.child(chip(("open-result", 0), "↗", false).on_click(
                                    cx.listener(|this, _, _, _| {
                                        util::reveal(&this.result_target())
                                    }),
                                ))
                            }),
                    ),
            )
            .child(progress_bar(
                self.overall_shown,
                if finished { pal().green } else { pal().accent },
                6.0,
                running,
            ))
            .when_some(self.active_speed(), |d, speed| {
                d.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .text_xs()
                        .child(div().text_color(rgb(pal().green)).child(speed))
                        .when_some(self.eta_text(), |d, left| {
                            d.child(
                                div()
                                    .text_color(rgb(pal().subtext))
                                    .child(format!("· {left}")),
                            )
                        }),
                )
            })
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
                Status::Queued => {
                    if self.settings.density == Density::Comfy && !it.duration.is_empty() {
                        "Queued".to_string() // the duration is badged on the thumbnail
                    } else {
                        it.duration.clone()
                    }
                }
                Status::Active => {
                    let mut m = format!("{:.0}%", it.shown * 100.0);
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

        let lead: AnyElement = if review {
            checkbox(it.selected).into_any_element()
        } else {
            let mut badge = div()
                .relative()
                .w(px(22.))
                .h(px(22.))
                .flex_none()
                .rounded_full()
                .flex()
                .items_center()
                .justify_center()
                .text_xs()
                .text_color(rgb(glyph_col))
                .bg(rgba((glyph_col << 8) | 0x22))
                .child(glyph);
            // A ring that grows out of the badge and fades, once per completion. Keyed by the
            // video id *and* the moment it finished, so a repaint cannot replay it and a second
            // run of the same video still gets its own.
            if matches!(it.status, Status::Done) && anim::motion() {
                if let Some(at) = self.done_at.get(&it.id).copied() {
                    let fresh = self
                        .since(Some(at))
                        .map_or(false, |age| age < anim::RING_FRESH.as_millis() as u64);
                    if fresh {
                        badge = badge.child(
                            div()
                                .absolute()
                                .top_0()
                                .left_0()
                                .w(px(22.))
                                .h(px(22.))
                                .rounded_full()
                                .border_1()
                                .with_animation(
                                    SharedString::from(format!("ring-{}-{}", it.id, at)),
                                    Animation::new(anim::RING).with_easing(ease_out_quint()),
                                    move |d, t| {
                                        d.w(px(22.0 + 16.0 * t))
                                            .h(px(22.0 + 16.0 * t))
                                            .ml(px(-8.0 * t))
                                            .mt(px(-8.0 * t))
                                            .border_color(rgba(
                                                (pal().green << 8) | ((1.0 - t) * 192.0) as u32,
                                            ))
                                    },
                                )
                                .into_any_element(),
                        );
                    }
                }
            }
            badge.into_any_element()
        };

        // Only rows that actually render ask for a picture, so a 1,000-video playlist
        // fetches the handful on screen instead of all 1,000.
        if it.thumb.is_none() {
            self.thumbs.request(&it.id);
        }

        let comfy = self.settings.density == Density::Comfy;
        let (tw, th) = thumb_size(self.settings.density);
        let thumb: AnyElement = match &it.thumb {
            Some(path) => img(path.clone())
                .w(px(tw))
                .h(px(th))
                .flex_none()
                .rounded_lg()
                .border_1()
                .border_color(rgb(pal().surface0))
                .object_fit(ObjectFit::Cover)
                .into_any_element(),
            None => div()
                .w(px(tw))
                .h(px(th))
                .flex_none()
                .rounded_lg()
                .border_1()
                .border_color(rgb(pal().surface0))
                .bg(rgb(pal().surface1))
                .into_any_element(),
        };
        // Video-site style: the duration sits in a dark corner badge on the picture.
        let thumb: AnyElement = div()
            .relative()
            .flex_none()
            .child(thumb)
            .when(comfy && !it.duration.is_empty(), |d| {
                d.child(
                    div()
                        .absolute()
                        .bottom_1()
                        .right_1()
                        .px_1()
                        .rounded_sm()
                        .text_xs()
                        .text_color(rgb(pal().text))
                        .bg(rgba((pal().crust << 8) | 0xcc))
                        .child(it.duration.clone()),
                )
            })
            .into_any_element();

        // playlist name under the title helps when several links were pasted
        // Under the title: the playlist it came from, and which engine is fetching it. The
        // engine note is diagnostic ("yt-dlp · a rate limit is set"), so it only earns a line
        // while the row is still working — a finished video should not keep explaining itself.
        let note = if matches!(it.status, Status::Done | Status::Skipped) {
            String::new()
        } else {
            it.note.clone()
        };
        let subtitle = [it.playlist.clone().unwrap_or_default(), note]
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(" · ");

        // Fixed-height outer box keeps `uniform_list` happy; the rounded, hoverable tile lives inside.
        let rh = row_height(self.settings.density);
        let active = matches!(it.status, Status::Active | Status::Merging);
        let pill_col = if dim { pal().overlay } else { glyph_col };

        let tile = div()
            .id(("row", ix))
            .group("row")
            .size_full()
            .px_3()
            .flex()
            .items_center()
            .gap_3()
            .rounded_xl()
            .when(dim, |d| d.opacity(0.45))
            .when(review && it.selected, |d| d.bg(rgba(accent_alpha(0x14))))
            .hover(|s| s.bg(rgb(pal().surface0)))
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
                    .child(
                        div()
                            .truncate()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .child(it.title.clone()),
                    )
                    .when(!subtitle.is_empty() && comfy, |d| {
                        d.child(div().truncate().text_xs().text_color(rgb(pal().overlay)).child(subtitle))
                    })
                    .when(active, |d| d.child(progress_bar(it.shown, bar_col, 4.0, active))),
            )
            .child(
                div()
                    .w(px(200.))
                    .flex()
                    .justify_end()
                    .overflow_hidden()
                    .child(status_pill(format!("{ix}-{}", status_key(&it.status)), meta, pill_col)),
            )
            .when(
                self.phase == Phase::Idle && matches!(it.status, Status::Failed(_) | Status::Cancelled),
                |d| {
                    d.child(chip(("again", ix), "↻", false).on_click(cx.listener(
                        move |this, _, _, cx| this.retry_one(ix, cx),
                    )))
                },
            )
            .when(
                self.phase == Phase::Idle && !review && matches!(it.status, Status::Done),
                |d| {
                    // The file is right there: one click should open it instead of sending
                    // people to History to find the same row again.
                    let path = self.saved.get(&it.id).cloned();
                    match path {
                        Some(p) => d.child(chip(("open", ix), "↗", false).on_click(
                            cx.listener(move |_, _, _, _| util::reveal(&p)),
                        )),
                        None => d,
                    }
                },
            )
            .when(self.phase == Phase::Idle, |d| {
                // Quiet at rest: the remove button appears when the pointer is over the row.
                d.child(
                    div()
                        .opacity(0.)
                        .group_hover("row", |s| s.opacity(1.))
                        .child(chip(("rm", ix), "✕", false).on_click(cx.listener(
                            move |this, _, _, cx| this.remove_item(ix, cx),
                        ))),
                )
            });

        let row = div().h(px(rh)).w_full().px_2().py_0p5().child(tile);

        // Rows cascade in rather than appearing as one block: each waits `(ix % 8) * 40ms`.
        // Rows further down the list replay the moment they scroll into view, which is exactly
        // where an entrance should happen anyway.
        anim::fade_after(
            row,
            ("row-in", ix),
            self.settings.animations,
            anim::STAGGER * (ix % anim::STAGGER_WRAP) as u32,
            1.0,
            anim::SLIDE_PX,
        )
    }

    /// A row of the flattened queue: a playlist band, or one video.
    fn queue_row(&self, ix: usize, cx: &mut Context<Self>) -> AnyElement {
        match self.queue_rows.get(ix) {
            Some(QueueRow::Item(i)) => self.row(*i, cx),
            Some(QueueRow::Head { title, count }) => {
                let label = if *count == 1 {
                    title.clone()
                } else {
                    format!("{} · {} videos", title, count)
                };
                div()
                    .h(px(GROUP_H))
                    .w_full()
                    .px_3()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().w(px(3.)).h(px(12.)).rounded_full().bg(sheen!(pal().accent)))
                    .child(
                        div()
                            .truncate()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(pal().overlay))
                            .child(label.to_uppercase()),
                    )
                    .into_any_element()
            }
            None => div().into_any_element(),
        }
    }

    /// Rebuild the flattened queue when the row count or the grouping changes, and keep the
    /// variable-height list in step. Cheap enough to run per repaint; `reset` only on a change.
    fn sync_queue(&mut self) {
        let rows = build_queue_rows(&self.items);
        if rows.len() != self.queue_rows.len() || rows.iter().zip(&self.queue_rows).any(|(a, b)| a != b)
        {
            self.queue_rows = rows;
            self.queue_state.reset(self.queue_rows.len());
        }
    }

    fn queue_view(&self, cx: &mut Context<Self>) -> AnyElement {
        if self.items.is_empty() {
            let fetching = self.phase == Phase::Fetching;
            let on = self.settings.animations;
            return anim::fade(
                empty_state(
                    "↓",
                    if fetching { "Fetching video info…" } else { "Queue is empty" },
                    &["Paste several links at once to queue them together."],
                    fetching && on,
                )
                .when(fetching, |d| {
                    d.child(div().mt_2().w(px(220.)).child(anim::indeterminate_bar(on, pal().accent)))
                }),
                "empty-in",
                on,
                1.0,
                anim::SLIDE_PX,
            );
        }
        // Variable-height list: a playlist band is shorter than a row, which `uniform_list`
        // cannot express. Heights are still fixed per kind, so measurement stays stable.
        let query = self.queue_filter.read(cx).text().trim().to_lowercase();
        // A filter narrows to rows: playlist bands would hang over nothing, so they step aside
        // and the list becomes uniform. `queue_rows` still holds the index → item mapping.
        let hits = hit_rows(&self.queue_rows, &self.items, &query);
        let filtering = !query.is_empty();
        let matched = hits.len();
        let body: AnyElement = if !filtering {
            let ent = cx.entity();
            list(self.queue_state.clone(), move |ix, _window, app| {
                ent.update(app, |this, cx| this.queue_row(ix, cx))
            })
            .size_full()
            .into_any_element()
        } else if hits.is_empty() {
            return div()
                .size_full()
                .child(empty_state(
                    "⌕",
                    "Nothing in the queue matches",
                    &["Clear the filter to see everything again."],
                    self.settings.animations,
                ))
                .into_any_element();
        } else {
            let ent = cx.entity();
            uniform_list("queue-filtered", hits.len(), move |range, _window, app| {
                range
                    .map(|i| ent.update(app, |this, cx| this.queue_row(hits[i], cx)))
                    .collect::<Vec<_>>()
            })
            .size_full()
            .into_any_element()
        };
        let count = if filtering {
            format!("{} of {}", matched, self.items.len())
        } else {
            format!("{} queued", self.items.len())
        };
        div()
            .flex()
            .flex_col()
            .size_full()
            .child(
                div()
                    .flex_none()
                    .w_full()
                    .px_3()
                    .py_2()
                    .flex()
                    .items_center()
                    .gap_2()
                    .border_b_1()
                    .border_color(rgb(pal().surface0))
                    .child(
                        div()
                            .flex_1()
                            .h(px(30.))
                            .flex()
                            .items_center()
                            .gap_2()
                            .px_3()
                            .rounded_lg()
                            .bg(rgb(pal().crust))
                            .border_1()
                            .border_color(rgb(pal().surface1))
                            .overflow_hidden()
                            .child(
                                div()
                                    .flex_none()
                                    .text_sm()
                                    .text_color(rgb(pal().overlay))
                                    .child("⌕"),
                            )
                            .child(self.queue_filter.clone()),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_xs()
                            .text_color(if filtering {
                                rgb(pal().accent)
                            } else {
                                rgb(pal().overlay)
                            })
                            .child(count),
                    )
                    .when(filtering, |d| {
                        d.child(chip(("q-clear", 0), "✕", false).on_click(
                            cx.listener(|this, _, _, cx| this.clear_queue_filter(cx)),
                        ))
                    }),
            )
            .child(div().flex_1().min_h_0().child(body))
            .into_any_element()
    }

    fn history_row(&self, ix: usize, cx: &mut Context<Self>) -> Div {
        let e = &self.history[ix];
        let folder = e
            .folder
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| e.folder.display().to_string());
        let (tw, th) = thumb_size(self.settings.density);
        let rh = row_height(self.settings.density);
        // The same picture cache the queue fills, keyed by video id: a video downloaded weeks
        // ago usually has its thumbnail on disk already, and a row that has none asks the pool
        // and repaints when the file arrives.
        let cached = thumbs::path(&e.id);
        if cached.is_none() {
            self.thumbs.request(&e.id);
        }
        let thumb: AnyElement = match cached {
            Some(path) => img(path)
                .w(px(tw))
                .h(px(th))
                .flex_none()
                .rounded_lg()
                .border_1()
                .border_color(rgb(pal().surface1))
                .object_fit(ObjectFit::Cover)
                .into_any_element(),
            None => div()
                .w(px(tw))
                .h(px(th))
                .flex_none()
                .rounded_lg()
                .border_1()
                .border_color(rgb(pal().surface1))
                .bg(rgb(pal().surface1))
                .into_any_element(),
        };
        let tile = div()
            .id(("hrow", ix))
            .size_full()
            .px_3()
            .flex()
            .items_center()
            .gap_3()
            .rounded_xl()
            // Hover lift: the tile gains a shadow under the cursor, so it reads as a card you can
            // press rather than a line in a table.
            .hover(|s| s.bg(rgb(pal().surface0)).shadow_md())
            .child(thumb)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .truncate()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(e.title.clone()),
                    )
                    .child(
                        div()
                            .truncate()
                            .text_xs()
                            .text_color(rgb(pal().overlay))
                            .child(format!("{} · {}", util::format_local(e.when), folder)),
                    ),
            )
            .child(chip(("h-open", ix), "↗", false).on_click(cx.listener(
                move |this, _, _, _| {
                    // The file when it is known and still there, else the folder it went into.
                    if let Some(e) = this.history.get(ix) {
                        util::reveal(e.path.as_deref().unwrap_or(&e.folder));
                    }
                },
            )))
            .child(chip(("h-again", ix), "↻", false).on_click(cx.listener(
                move |this, _, _, cx| this.redownload(ix, cx),
            )));

        div().h(px(rh)).w_full().px_2().py_0p5().child(tile)
    }

    /// The Watching tab: the playlists on a timer, and the knobs for the timer itself.
    fn watching_view(&self, cx: &mut Context<Self>) -> Div {
        /// Just the last part of a path, which is all a chip has room for.
        fn dir_name(d: &Path) -> String {
            match d.file_name() {
                Some(n) => n.to_string_lossy().to_string(),
                None => d.display().to_string(),
            }
        }
        // The folder the add form will give the next playlist.
        let form_dir_label = dir_name(
            self.watch_dir
                .as_deref()
                .unwrap_or(self.settings.out_dir.as_path()),
        );
        // Whether the link box already holds a playlist decides if the second chip is offered
        // at all; a button that can only fail is worse than no button.
        let link_has_playlist = {
            let text = self.input.read(cx).text().to_string();
            util::split_urls(&text)
                .into_iter()
                .any(|u| u.contains("list=") || u.contains("/playlist"))
        };
        let rows: Vec<Stateful<Div>> = self
            .watches
            .iter()
            .enumerate()
            .map(|(wi, w)| {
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
                let url_for_dir = url.clone();
                // Where this playlist's new songs land — the whole point of giving a watch its
                // own folder, so it belongs on the row.
                let dest = watch::dir_of(&self.watches, &url)
                    .map(|d| dir_name(&d))
                    .unwrap_or_else(|| "download folder".to_string());
                let badge_col = if paused { pal().overlay } else { pal().accent };
                div()
                    .id(("w-row", wi))
                    .flex()
                    .items_center()
                    .gap_3()
                    .mx_2()
                    .my_0p5()
                    .px_3()
                    .py_2p5()
                    .rounded_xl()
                    // Hover lift: the tile gains a shadow under the cursor, so it reads as a card you can
                    // press rather than a line in a table.
                    .hover(|s| s.bg(rgb(pal().surface0)).shadow_md())
                    .child(
                        div()
                            .w(px(22.))
                            .h(px(22.))
                            .flex_none()
                            .rounded_full()
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_xs()
                            .text_color(rgb(badge_col))
                            .bg(rgba((badge_col << 8) | 0x22))
                            .child(if paused { "‖" } else { "↻" }),
                    )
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
                                        "{}{}{} → {dest}",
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
                        chip(("w-dir-row", w.url.len()), "↗", false).on_click(
                            cx.listener(move |this, _, _, cx| {
                                this.pick_watch_folder(url_for_dir.clone(), cx)
                            }),
                        ),
                    )
                    .child(
                        chip(("w-now", w.url.len()), "↻", false).on_click(
                            cx.listener(move |this, _, _, cx| {
                                this.watch_all = false;
                                this.check_one(&url_for_now, cx)
                            }),
                        ),
                    )
                    .child(
                        chip(("w-get", w.url.len()), "⇩", false).on_click(cx.listener(
                            move |this, _, _, cx| this.watch_get_all(&url_for_get, cx),
                        )),
                    )
                    .child(
                        chip(
                            ("w-pause", w.url.len()),
                            if paused { "▶" } else { "‖" },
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
            empty_state(
                "↻",
                "Nothing on watch",
                &[
                    "Paste a playlist link above, pick where it goes, then Add watch.",
                    "New songs in it download on their own.",
                ],
                false,
            )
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
                    .flex_col()
                    .gap_3()
                    .px_4()
                    .py_3()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(div().font_weight(FontWeight::SEMIBOLD).child(
                                if self.watches.len() == 1 {
                                    "1 playlist on watch".to_string()
                                } else {
                                    format!("{} playlists on watch", self.watches.len())
                                },
                            ))
                            .child(
                                // One-press routes in: straight from the clipboard, or from the
                                // Downloads link box when it already holds a playlist.
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        chip(("w-paste", 0), "Paste & watch", false).on_click(
                                            cx.listener(|this, _, _, cx| {
                                                let text = cx
                                                    .read_from_clipboard()
                                                    .and_then(|item| item.text())
                                                    .unwrap_or_default();
                                                this.watch_text(&text, cx);
                                            }),
                                        ),
                                    )
                                    .when(link_has_playlist, |d| {
                                        d.child(
                                            chip(("w-link", 0), "Watch the link box", false)
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.watch_current(cx)
                                                })),
                                        )
                                    }),
                            ),
                    )
                    // The add form: this playlist's link, this playlist's folder, then Add. Both
                    // halves belong to the one watch, so ten playlists can go to ten folders.
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .h(px(36.))
                                    .flex()
                                    .items_center()
                                    .px_3()
                                    .rounded_xl()
                                    .bg(rgb(pal().crust))
                                    .border_1()
                                    .border_color(rgb(pal().surface0))
                                    .overflow_hidden()
                                    .child(self.watch_input.clone()),
                            )
                            .child(
                                chip(
                                    ("w-dir", form_dir_label.len()),
                                    &format!("To: {form_dir_label}"),
                                    self.watch_dir.is_some(),
                                )
                                .on_click(cx.listener(|this, _, _, cx| this.pick_watch_dir(cx))),
                            )
                            .child(
                                chip(("w-new", 0), "Add watch", false)
                                    .on_click(cx.listener(|this, _, _, cx| this.add_watch(cx))),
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
                                    // The interval chips are one choice; this is a separate switch,
                                    // so it sits past a divider and carries its own tick instead of
                                    // reading as a second highlighted interval.
                                    .child(
                                        div()
                                            .w(px(1.))
                                            .h(px(20.))
                                            .flex_none()
                                            .bg(rgb(pal().surface1)),
                                    )
                                    .child(
                                        chip(
                                            ("w-launch", 0),
                                            if self.settings.watch_on_launch {
                                                "✓ On launch"
                                            } else {
                                                "On launch"
                                            },
                                            false,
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
        // Type-to-narrow. The query is read off the field every paint instead of being mirrored
        // into a second field, so there is nothing to keep in sync; 100 titles is cheap to scan.
        let query = self.hist_filter.read(cx).text().trim().to_lowercase();
        let count = self.history.len();
        let mut shown: Vec<usize> = Vec::with_capacity(count);
        for (ix, e) in self.history.iter().enumerate() {
            if query.is_empty()
                || e.title.to_lowercase().contains(&query)
                || e.folder.to_string_lossy().to_lowercase().contains(&query)
            {
                shown.push(ix);
            }
        }

        let body: AnyElement = if count == 0 {
            empty_state("✓", "No downloads yet", &["Finished downloads are listed here."], false)
                .into_any_element()
        } else if shown.is_empty() {
            let line = format!("Nothing here matches “{query}”.");
            empty_state("⌕", "No matches", &[line.as_str()], false).into_any_element()
        } else {
            // The list indexes the *filtered* set; each row maps back to its real entry so the
            // open/re-download chips still point at the right file.
            let map = shown.clone();
            uniform_list(
                "history",
                map.len(),
                cx.processor(move |this, range: Range<usize>, _window, cx| {
                    range.map(|ix| this.history_row(map[ix], cx)).collect::<Vec<_>>()
                }),
            )
            .track_scroll(self.hist_scroll.clone())
            .size_full()
            .into_any_element()
        };

        let heading = if query.is_empty() {
            format!("{} download{}", count, if count == 1 { "" } else { "s" })
        } else {
            format!("{} of {}", shown.len(), count)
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
                    .gap_3()
                    .px_4()
                    .py_3()
                    .child(
                        div()
                            .flex_none()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(heading),
                    )
                    .when(count > 0, |d| {
                        d.child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .flex_1()
                                .justify_end()
                                // Same crust + border as the link field, one size down: it has to
                                // read as somewhere to type, not as a caption.
                                .child(
                                    div()
                                        .w(px(300.))
                                        .h(px(34.))
                                        .flex()
                                        .items_center()
                                        .gap_2()
                                        .px_3()
                                        .rounded_lg()
                                        .bg(rgb(pal().crust))
                                        .border_1()
                                        .border_color(rgb(pal().surface1))
                                        .overflow_hidden()
                                        .child(
                                            div()
                                                .flex_none()
                                                .text_sm()
                                                .text_color(rgb(pal().overlay))
                                                .child("⌕"),
                                        )
                                        .child(self.hist_filter.clone()),
                                )
                                .when(!query.is_empty(), |d| {
                                    d.child(
                                        chip(("h-clear-q", 0), "✕", false).on_click(
                                            cx.listener(|this, _, _, cx| this.clear_hist_filter(cx)),
                                        ),
                                    )
                                }),
                        )
                    })
                    .child(if self.clear_armed {
                        // Red, and it names the count, so the second press is deliberate.
                        chip(("h-clear", 1), &format!("Clear {count} for good?"), false)
                            .text_color(rgb(pal().red))
                            .on_click(cx.listener(|this, _, _, cx| this.clear_history(cx)))
                    } else {
                        chip(("h-clear", 0), "Clear history", false)
                            .on_click(cx.listener(|this, _, _, cx| this.clear_history(cx)))
                    }),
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
        self.note_bounds(window);
        self.window_active = window.is_window_active();
        // The title bar is the one strip that stays visible when the window is behind others,
        // so the running percentage lives there while a download is in flight and leaves again
        // when it ends. Only written when it changes: a title per frame is a syscall per frame.
        let title = match self.phase {
            Phase::Running | Phase::Fetching => {
                format!("{:.0}% · ytgrab", (self.overall_shown * 100.0).clamp(0.0, 100.0))
            }
            _ => "ytgrab".to_string(),
        };
        if self.window_title != title {
            window.set_window_title(&title);
            self.window_title = title;
        }
        let editable = self.phase == Phase::Idle;
        self.input.update(cx, |input, _| input.enabled = editable);
        let on = self.settings.animations;
        // The queue is a variable-height list now (playlist bands are shorter than rows), so its
        // index → element map has to be settled before anything renders.
        self.sync_queue();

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
            .on_action(cx.listener(|this, _: &FocusFilter, window, cx| this.focus_filter(window, cx)))
            .on_action(cx.listener(|this, _: &OpenFolder, _window, cx| this.open_folder(cx)))
            .on_action(cx.listener(|this, _: &ToggleShortcuts, _window, cx| {
                this.toggle_shortcuts(cx)
            }))
            // A link dragged out of a browser arrives as a file (a .url shortcut or a .txt list);
            // `on_drop` reads whatever links are inside it.
            .on_drop(cx.listener(|this, paths: &ExternalPaths, _window, cx| {
                this.on_drop(paths, cx)
            }))
            .size_full()
            .flex()
            .flex_col()
            .gap_3()
            .p_6()
            .bg(rgb(pal().mantle))
            .text_color(rgb(pal().text))
            .child(aurora())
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

        // The keyboard sheet takes the tab's place rather than floating over it: no z-order to
        // fight, and Esc or the ✕ puts the tab straight back. It has to come before the per-tab
        // branches — after them it never renders on anything but Downloads, and the root is a
        // full-height column, so a card appended at the end lands below the fold.
        if self.shortcuts {
            return root.child(self.shortcuts_card(cx));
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
                self.settings_view(cx),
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
            // Its own id when the run is over, so "All N downloaded" pops in instead of quietly
            // replacing the progress card.
            let settled = self.phase == Phase::Idle
                && self.stats.total > 0
                && self.stats.done == self.stats.total;
            root = root.child(anim::fade(
                self.summary_card(cx),
                if settled { "summary-done-in" } else { "summary-in" },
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
                .flex()
                .items_center()
                .gap_2()
                .px_1()
                .text_xs()
                .text_color(if self.fatal { rgb(pal().red) } else { rgb(pal().overlay) })
                .when(!self.status.is_empty(), |d| {
                    d.child(
                        div()
                            .w(px(8.))
                            .h(px(8.))
                            .flex_none()
                            .rounded_full()
                            .bg(rgb(if self.fatal { pal().red } else { pal().accent })),
                    )
                })
                .child(self.status.clone()),
        )
    }
}

/// The icon in the header is the same mark as the one in the taskbar, so it is the shipped PNG
/// written next to the data files: GPUI's `img` reads images from disk, not from `include_bytes!`.
/// The copy is rewritten whenever the shipped bytes differ, so a new logo replaces the cached one
/// instead of leaving the old mark in the header until somebody deletes the file by hand.
fn logo_path() -> PathBuf {
    let dir = tools::data_dir();
    let path = dir.join("icon.png");
    let shipped: &[u8] = include_bytes!("../assets/icon.png");
    let current = fs::read(&path).ok();
    if current.as_deref() != Some(shipped) {
        let _ = fs::create_dir_all(&dir);
        let _ = fs::write(&path, shipped);
    }
    path
}

fn main() {
    // Give the process an explicit app identity before any window exists. Without it Windows
    // resolves the taskbar/Task Manager icon by build path, so a stale shell entry (an older
    // icon cached against `target\\debug\\ytgrab.exe`) outlives every rebuild.
    #[cfg(windows)]
    unsafe {
        let id: Vec<u16> = "dev.noahpham.ytgrab\0".encode_utf16().collect();
        windows_sys::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID(id.as_ptr());
    }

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
            KeyBinding::new("ctrl-3", ShowWatching, None),
            KeyBinding::new("ctrl-4", ShowSettings, None),
            KeyBinding::new("ctrl-f", FocusFilter, None),
            KeyBinding::new("ctrl-/", ToggleShortcuts, None),
            KeyBinding::new("ctrl-o", OpenFolder, None),
        ]);

        // Reopen where the window was left, unless that spot is on a display that is gone now.
        let saved = window_state::WinState::load().filter(|s| {
            cx.displays().iter().any(|d| {
                let b = d.bounds();
                s.touches((
                    f32::from(b.origin.x),
                    f32::from(b.origin.y),
                    f32::from(b.size.width),
                    f32::from(b.size.height),
                ))
            })
        });
        let bounds = match saved {
            Some(s) => Bounds::new(
                Point {
                    x: px(s.x),
                    y: px(s.y),
                },
                size(px(s.w), px(s.h)),
            ),
            None => Bounds::centered(None, size(px(980.), px(800.)), cx),
        };
        // Reopen maximised only when it was left that way; `bounds` is the size to restore to.
        let window_bounds = match saved {
            Some(s) if s.max => WindowBounds::Maximized(bounds),
            _ => WindowBounds::Windowed(bounds),
        };
        cx.open_window(
            WindowOptions {
                window_bounds: Some(window_bounds),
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

    /// Speeds come out of yt-dlp as text, so the aggregate in the summary card is only as good as
    /// this parse. The units yt-dlp actually prints are what is pinned here.
    #[test]
    fn parses_the_speeds_ytdlp_prints() {
        assert_eq!(parse_speed("  12.34MiB/s"), Some(12.34 * 1024.0 * 1024.0));
        assert_eq!(parse_speed("512.00KiB/s"), Some(512.0 * 1024.0));
        assert_eq!(parse_speed("1.00GiB/s"), Some(1024.0 * 1024.0 * 1024.0));
        assert_eq!(parse_speed("800.00B/s"), Some(800.0));
        assert_eq!(parse_speed("4.5M/s"), Some(4.5 * 1024.0 * 1024.0));
        // Between updates the string is blank; that row simply does not contribute.
        assert_eq!(parse_speed(""), None);
        assert_eq!(parse_speed("N/A"), None);
    }

    #[test]
    fn speed_reads_the_way_the_summary_line_has_room_for() {
        assert_eq!(human_speed(0.0), "0 B/s");
        assert_eq!(human_speed(1536.0), "2 KB/s");
        assert_eq!(human_speed(12.4 * 1024.0 * 1024.0), "12.4 MB/s");
    }

    /// A playlist band only earns its line when it heads a run of two or more videos: a header
    /// over a single row is noise. Mixed sources must not merge into one band.
    #[test]
    fn groups_only_runs_of_two_or_more_from_the_same_playlist() {
        let make = |id: &str, list: Option<&str>| Item {
            id: id.into(),
            title: id.into(),
            duration: String::new(),
            status: Status::Queued,
            progress: 0.0,
            shown: 0.0,
            speed: String::new(),
            eta: String::new(),
            selected: false,
            thumb: None,
            playlist: list.map(|s| s.to_string()),
            pos: 1,
            pad: 1,
            note: String::new(),
            dir: None,
        };
        // A lone video, then a pair from one playlist, then a pair from another.
        let items = vec![
            make("a", None),
            make("b", Some("Mix")),
            make("c", Some("Mix")),
            make("d", Some("Jazz")),
            make("e", Some("Jazz")),
        ];
        let rows = build_queue_rows(&items);
        assert_eq!(
            rows,
            vec![
                QueueRow::Item(0),
                QueueRow::Head { title: "Mix".into(), count: 2 },
                QueueRow::Item(1),
                QueueRow::Item(2),
                QueueRow::Head { title: "Jazz".into(), count: 2 },
                QueueRow::Item(3),
                QueueRow::Item(4),
            ]
        );
        // A single video tagged with a playlist still gets no band.
        let solo = vec![make("x", Some("Mix")), make("y", None)];
        assert_eq!(build_queue_rows(&solo), vec![QueueRow::Item(0), QueueRow::Item(1)]);
        assert!(build_queue_rows(&[]).is_empty());
    }

    /// The clipboard preview keys off the video id, so every URL shape YouTube hands out has to
    /// yield it — and a playlist must yield nothing rather than a wrong id.
    #[test]
    fn finds_the_video_id_in_the_urls_youtube_hands_out() {
        let id = "fOT0BUpITw8";
        for url in [
            format!("https://www.youtube.com/watch?v={id}"),
            format!("https://www.youtube.com/watch?v={id}&list=PLFgquLnL59alCl_2TQvOiD5Vgm1hCaGSI"),
            format!("https://youtu.be/{id}?si=abc"),
            format!("https://www.youtube.com/shorts/{id}"),
            format!("https://www.youtube.com/embed/{id}"),
        ] {
            assert_eq!(video_id(&url).as_deref(), Some(id), "{url}");
        }
        assert_eq!(
            video_id("https://www.youtube.com/playlist?list=PLFgquLnL59alCl_2TQvOiD5Vgm1hCaGSI"),
            None
        );
        assert_eq!(video_id("https://example.com/video"), None);
    }

    /// Status changes are what the state-keyed animations key on: two different statuses must
    /// never share a tag, or a transition would not replay.
    #[test]
    fn every_status_has_its_own_animation_tag() {
        let all = [
            Status::Queued,
            Status::Active,
            Status::Merging,
            Status::Done,
            Status::Skipped,
            Status::Failed("x".into()),
            Status::Cancelled,
        ];
        let mut tags: Vec<&str> = all.iter().map(status_key).collect();
        let n = tags.len();
        tags.sort_unstable();
        tags.dedup();
        assert_eq!(tags.len(), n, "two statuses share a tag: {tags:?}");
    }

    /// A playlist gets one ETA for the whole queue, read off how fast it has actually been
    /// filling. Ten seconds in, a quarter of the work is done: the rest takes three times as
    /// long, and nothing is offered until there is a window wide enough to mean anything.
    #[test]
    fn the_queue_eta_follows_the_pace_it_measured() {
        let mut pace = std::collections::VecDeque::new();
        pace.push_back((0, 0.0));
        pace.push_back((5_000, 1.0));
        assert_eq!(eta_from(&pace, 0.0), None, "nothing left to wait for");
        assert_eq!(eta_from(&pace, 30.0), Some(150), "30 rows left at 0.2 rows/s");

        // One sample, or a queue that has not moved, is not a rate.
        let mut still: std::collections::VecDeque<(u64, f32)> = std::collections::VecDeque::new();
        still.push_back((0, 2.0));
        assert_eq!(eta_from(&still, 8.0), None, "one sample says nothing");
        still.push_back((9_000, 2.0));
        assert_eq!(eta_from(&still, 8.0), None, "no movement says nothing");
    }

    /// The wording has to be readable at the distance it is describing.
    #[test]
    fn numbers_on_disk_reads_only_the_prefix_the_engine_writes() {
        let dir = std::env::temp_dir().join(format!("ytgrab-on-disk-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for name in ["001 - Turing Love.mp3", "07 - Short.mp3", "1985.mp3", "notes.txt"] {
            std::fs::write(dir.join(name), b"x").unwrap();
        }
        let have = numbers_on_disk(&dir);
        // The year in a title is not a position, and a stray text file is not a download.
        assert!(have.contains(&1) && have.contains(&7));
        assert_eq!(have.len(), 2, "got {have:?}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn time_left_is_rounded_to_where_it_is_read() {
        assert_eq!(fmt_left(1), None, "a blink is not worth a sentence");
        assert_eq!(fmt_left(41).as_deref(), Some("~41 sec left"));
        assert_eq!(fmt_left(96).as_deref(), Some("~2 min left"));
        assert_eq!(fmt_left(3_599).as_deref(), Some("~60 min left"));
        assert_eq!(fmt_left(4_800).as_deref(), Some("~1 h 20 min left"));
    }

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
            dir: None,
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

    /// Density has to change the row, not only the picture inside it: the row must fit its
    /// thumbnail and take `pad()` of air on both sides. Comfy is pinned to the 76 px the queue
    /// was drawn at before density was wired in.
    #[test]
    fn density_tightens_the_row_it_names() {
        let (_, comfy_thumb) = thumb_size(Density::Comfy);
        let (_, compact_thumb) = thumb_size(Density::Compact);
        assert_eq!(row_height(Density::Comfy), 76.0);
        assert_eq!(row_height(Density::Compact), compact_thumb + 2.0 * Density::Compact.pad() + 2.0);
        assert!(row_height(Density::Compact) < row_height(Density::Comfy));
        assert!(row_height(Density::Compact) >= compact_thumb);
        assert!(row_height(Density::Comfy) >= comfy_thumb);
    }

    /// The filter keeps videos whose title or playlist answers, drops the bands, and keeps the
    /// queue index so a surviving row still knows which item it is.
    #[test]
    fn the_queue_filter_keeps_matching_videos_and_drops_the_bands() {
        fn video(title: &str, playlist: Option<&str>) -> engine::Item {
            engine::Item {
                id: title.into(),
                title: title.into(),
                duration: String::new(),
                status: engine::Status::Queued,
                progress: 0.0,
                shown: 0.0,
                speed: String::new(),
                eta: String::new(),
                selected: true,
                thumb: None,
                playlist: playlist.map(|p| p.to_string()),
                pos: 0,
                pad: 0,
                note: String::new(),
                dir: None,
            }
        }
        let items = vec![
            video("Lofi beats to study to", Some("Chill Mix")),
            video("Rock anthem", None),
            video("Jazz night", Some("Chill Mix")),
        ];
        let rows = vec![
            QueueRow::Head {
                title: "Chill Mix".into(),
                count: 2,
            },
            QueueRow::Item(0),
            QueueRow::Item(2),
            QueueRow::Item(1),
        ];
        assert_eq!(hit_rows(&rows, &items, "lofi"), vec![1], "a title match");
        assert_eq!(
            hit_rows(&rows, &items, "chill"),
            vec![1, 2],
            "the playlist name finds both of its videos and no band survives"
        );
        assert_eq!(hit_rows(&rows, &items, "zzz"), Vec::<usize>::new());
        assert_eq!(hit_rows(&rows, &items, "").len(), 3, "no filter, every video");
    }

    /// The Engine row's hint has to describe the choice, not the list's first entry: "Auto…"
    /// under a Fast selection is the sort of small lie that eats trust in a settings page.
    #[test]
    fn engine_hint_follows_the_choice() {
        assert!(engine_hint(Engine::Fast, false).contains("bundled"));
        assert!(engine_hint(Engine::YtDlp, false).contains("command line"));
        assert!(engine_hint(Engine::Auto, false).contains("needed"));
        // A missing fast engine is the more important fact, whatever is selected.
        let missing = engine_hint(Engine::Auto, true);
        assert!(missing.contains("Download") || missing.contains("Not available"), "{missing}");
    }
}
