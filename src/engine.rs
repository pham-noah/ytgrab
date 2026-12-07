//! Everything that talks to yt-dlp. Runs on plain threads and reports back over a channel.
//!
//! Every message carries the id of the session that produced it. A session's receiver stays
//! alive in a spawned task after that session ends, so without the tag a late progress line
//! could land on the rows of a newer list.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant, SystemTime};

use async_channel::Sender;

use crate::logfile;
use crate::settings::{Browser, Quality, RateLimit, SponsorBlock};
use crate::tools::{self, Found};
use crate::util;

// ───────────────────────────── data ─────────────────────────────

#[derive(Clone, PartialEq)]
#[derive(Debug)]
pub enum Status {
    Queued,
    Active,
    Merging,
    Done,
    /// Already in the download archive, so yt-dlp skipped it.
    Skipped,
    Failed(String),
    Cancelled,
}

#[derive(Clone)]
pub struct Item {
    pub id: String,
    pub title: String,
    pub duration: String,
    pub status: Status,
    /// The real fraction yt-dlp has finished.
    pub progress: f32,
    /// The fraction actually drawn: `progress` eased toward once per frame. Lives on the item
    /// so no separate per-row animation state has to survive list recycling.
    pub shown: f32,
    pub speed: String,
    pub eta: String,
    pub selected: bool,
    pub thumb: Option<PathBuf>,
    /// Playlist this video came from (becomes a subfolder); None for a single video link.
    pub playlist: Option<String>,
    /// 1-based position inside its playlist, used as the file name prefix.
    pub pos: usize,
    /// Digits `pos` is padded to. Set once the whole playlist is known.
    pub pad: usize,
    /// Engine in use for this row (`fast engine`, or `yt-dlp · short video`).
    pub note: String,
    /// Where a watched playlist wants its new songs, when it was given a folder of its own.
    pub dir: Option<PathBuf>,
}

/// One video to download.
#[derive(Clone)]
pub struct Entry {
    pub idx: usize,
    pub id: String,
    /// Shown as the file's title tag when the fast engine tags its own output.
    pub title: String,
    pub playlist: Option<String>,
    pub pos: usize,
    /// Zero-padding for `pos`, so a 120-video playlist sorts 001…120 instead of 1, 10, 100.
    pub pad: usize,
    /// Video length in seconds; `Auto` keeps the fast engine for the long ones.
    pub secs: u32,
    /// Set by Retry: ignore the skip-downloaded archive for this one video.
    pub force: bool,
    /// A folder of its own, from the watched playlist that asked for it. Overrides `Cfg::dir`.
    pub dir: Option<PathBuf>,
}

/// Where one video lands. A folder picked for a watched playlist is used exactly as picked --
/// choosing it was the decision, so no `<playlist>/` is added inside it. Everything else follows
/// the session's folder and the playlist-folder setting.
fn dest_dir(entry: &Entry, cfg: &Cfg) -> PathBuf {
    match &entry.dir {
        Some(d) => d.clone(),
        None => target_dir(&cfg.dir, entry.playlist.as_deref()),
    }
}

/// Where a video ends up: `<dir>/<playlist>/` for playlists, `<dir>` for single videos.
pub fn target_dir(dir: &std::path::Path, playlist: Option<&str>) -> PathBuf {
    match playlist {
        Some(p) => dir.join(util::sanitize(p)),
        None => dir.to_path_buf(),
    }
}

pub enum Msg {
    /// Videos found for one link; appended to the list.
    Items(Vec<Item>),
    /// One link could not be read.
    FetchError(String),
    /// Every link has been looked up.
    FetchDone,
    Status(usize, Status),
    /// Which engine this row is running on, and why it is not the other one.
    Note(usize, String),
    /// Where the finished file landed, so the UI can point at the file itself.
    Saved { idx: usize, path: PathBuf },
    Progress { idx: usize, p: f32, speed: String, eta: String },
    Finished,
}

/// A message plus the id of the session that produced it.
pub struct Envelope {
    pub session: u64,
    pub msg: Msg,
}

struct Chan {
    session: u64,
    tx: Sender<Envelope>,
}

impl Chan {
    /// False once the UI side is gone.
    fn send(&self, msg: Msg) -> bool {
        self.tx.send_blocking(Envelope { session: self.session, msg }).is_ok()
    }
}

pub enum Job {
    /// Look up these links (videos or playlists) and report their items.
    Fetch(Vec<String>),
    /// Download these videos.
    Download(Vec<Entry>),
}

#[derive(Clone)]
pub struct Cfg {
    pub dir: PathBuf,
    pub quality: Quality,
    pub format: crate::settings::Format,
    pub parallel: usize,
    pub subtitles: bool,
    pub sub_langs: crate::settings::SubLang,
    pub embed_meta: bool,
    pub archive: Option<PathBuf>,
    pub cookies: Browser,
    pub limit: RateLimit,
    pub sponsorblock: SponsorBlock,
    pub tools: Found,
    /// Which downloader to use; see `crate::settings::Engine`.
    pub engine: crate::settings::Engine,
    /// The optional fast engine, when one was found.
    pub grab: Option<PathBuf>,
}

enum Outcome {
    Done,
    Skipped,
}

// ───────────────────────────── process control ─────────────────────────────

#[derive(Default)]
pub struct Control {
    cancel: AtomicBool,
    pids: Mutex<Vec<u32>>,
}

/// Sessions still in flight, so quitting or a panic can stop their yt-dlp children. Release
/// builds use `panic = "abort"`, where `Drop` never runs, so a registry is the only reliable
/// hook.
static LIVE: Mutex<Vec<Weak<Control>>> = Mutex::new(Vec::new());

pub fn track(ctl: &Arc<Control>) {
    let mut live = LIVE.lock().unwrap_or_else(|e| e.into_inner());
    live.retain(|w| w.strong_count() > 0);
    live.push(Arc::downgrade(ctl));
}

/// Cancel every live session. Used by the quit handler and the panic hook.
pub fn cancel_all() {
    let controls: Vec<Arc<Control>> = {
        let live = LIVE.lock().unwrap_or_else(|e| e.into_inner());
        live.iter().filter_map(Weak::upgrade).collect()
    };
    if !controls.is_empty() {
        logfile::line(&format!("cancel_all: stopping {} session(s)", controls.len()));
    }
    for c in controls {
        c.cancel();
    }
}

impl Control {
    pub fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
        for pid in self.pids.lock().unwrap_or_else(|e| e.into_inner()).iter() {
            kill_pid(*pid);
        }
    }

    fn add(&self, pid: u32) {
        self.pids.lock().unwrap_or_else(|e| e.into_inner()).push(pid);
    }

    fn remove(&self, pid: u32) {
        let mut pids = self.pids.lock().unwrap_or_else(|e| e.into_inner());
        pids.retain(|p| *p != pid);
    }
}

fn kill_pid(pid: u32) {
    #[cfg(windows)]
    {
        let mut cmd = Command::new("taskkill");
        cmd.args(["/PID", &pid.to_string(), "/T", "/F"]);
        tools::hide_window(&mut cmd);
        let _ = cmd.output();
    }
    #[cfg(unix)]
    {
        // Each child leads its own process group (see `tools::command`), so signalling the
        // group also takes down the ffmpeg yt-dlp spawned. `killpg` rather than
        // `kill -- -pid`, because BSD `kill` on macOS has no `--` separator.
        unsafe {
            libc::killpg(pid as libc::pid_t, libc::SIGTERM);
        }
    }
}

fn spawn_err(e: std::io::Error) -> String {
    if e.kind() == std::io::ErrorKind::NotFound {
        "yt-dlp not found. Run the setup from the app, or install it and add it to PATH.".into()
    } else {
        format!("Could not start yt-dlp: {e}")
    }
}

fn short_err(e: &str) -> String {
    e.trim_start_matches("ERROR:").trim().chars().take(140).collect()
}

fn clean_field(s: &str) -> String {
    let s = s.trim();
    if s.is_empty() || s == "NA" || s == "N/A" || s.starts_with("Unknown") {
        String::new()
    } else {
        s.to_string()
    }
}

/// The full command line, for the log.
fn describe(cmd: &Command) -> String {
    let mut s = cmd.get_program().to_string_lossy().into_owned();
    for arg in cmd.get_args() {
        s.push(' ');
        let arg = arg.to_string_lossy();
        if arg.contains(' ') {
            s.push('"');
            s.push_str(&arg);
            s.push('"');
        } else {
            s.push_str(&arg);
        }
    }
    s
}

fn ytdlp(cfg: &Cfg) -> Command {
    let mut cmd = tools::command(cfg.tools.ytdlp.as_deref());
    if let Some(b) = cfg.cookies.arg() {
        cmd.args(["--cookies-from-browser", b]);
    }
    cmd
}

/// How many separate downloads each video in flight needs, keyed by video id and filled from
/// yt-dlp's own "[info] <id>: Downloading 2 format(s)" line.
type Streams = Arc<Mutex<HashMap<String, u32>>>;

/// Lines from a child's output, decoded lossily. `BufRead::lines` stops the whole stream at the
/// first byte that is not valid UTF-8, which silently truncated playlists (and progress) whenever
/// a title arrived in another encoding; one bad byte should cost one character, not the read.
fn lines_lossy<R: std::io::Read>(r: R) -> impl Iterator<Item = String> {
    BufReader::new(r).split(b'\n').map_while(Result::ok).map(|mut line| {
        if line.last() == Some(&b'\r') {
            line.pop();
        }
        String::from_utf8_lossy(&line).into_owned()
    })
}

/// Drain a child's stderr: every line goes to the log, the last `ERROR` line is returned.
/// When `streams` is given, yt-dlp's own "Downloading 2 format(s)" line is used to learn how
/// many separate downloads one video needs, which is what makes the progress bar honest.
fn collect_stderr(
    stderr: Option<std::process::ChildStderr>,
    tag: String,
    streams: Option<Streams>,
) -> std::thread::JoinHandle<Errors> {
    std::thread::spawn(move || {
        let mut errors = Errors::default();
        if let Some(se) = stderr {
            for line in lines_lossy(se) {
                if line.trim().is_empty() {
                    continue;
                }
                if let (Some(n), Some(id)) = (format_count(&line), info_id(&line)) {
                    if let Some(s) = &streams {
                        s.lock().unwrap_or_else(|e| e.into_inner()).insert(id.to_string(), n);
                    }
                }
                if line.starts_with("ERROR") {
                    errors.last = line.clone();
                    errors.all.push(line.clone());
                }
                logfile::line(&format!("[{tag}] {line}"));
            }
        }
        errors
    })
}

/// Everything stderr told us: the last error (shown for a single failure) and every line, so a
/// batch can work out which of its videos went wrong.
#[derive(Default)]
struct Errors {
    last: String,
    all: Vec<String>,
}

impl Errors {
    /// The error message that names `id`, if that video is the one that failed.
    fn for_id(&self, id: &str) -> Option<String> {
        self.all.iter().find(|l| l.contains(id)).cloned()
    }
}

/// `[info] 0eKVizvYSUQ: Downloading 1 format(s): 18` → "0eKVizvYSUQ".
fn info_id(line: &str) -> Option<&str> {
    let rest = line.strip_prefix("[info] ")?;
    let (id, _) = rest.split_once(':')?;
    (!id.is_empty() && !id.contains(' ')).then_some(id)
}

/// `[info] <id>: Downloading 2 format(s): 137+140` → 2. None for any other line.
fn format_count(line: &str) -> Option<u32> {
    let rest = line.split("Downloading ").nth(1)?;
    let n: u32 = rest.split_whitespace().next()?.parse().ok()?;
    rest.contains("format(s)").then_some(n).filter(|n| *n > 0)
}

// ───────────────────────────── sessions ─────────────────────────────

/// Number one freshly fetched batch: drop videos already collected from an earlier link, then
/// number what is left. Numbering before the filter leaves gaps like 01, 04, 09 in the file
/// names, and a 120-video playlist needs three digits or `100 - …` sorts before `11 - …`.
fn number_batch(items: Vec<Item>, playlist: Option<String>, seen: &mut HashSet<String>) -> Vec<Item> {
    let mut items: Vec<Item> = items
        .into_iter()
        .filter(|it| seen.insert(it.id.clone()))
        .collect();
    let pad = items.len().to_string().len().max(2);
    for (i, it) in items.iter_mut().enumerate() {
        it.playlist = playlist.clone();
        it.pos = i + 1;
        it.pad = pad;
    }
    items
}

/// Fold the progress of one of `expected` sequential downloads into a single 0..1 bar.
/// `stream` is how many destinations yt-dlp has announced so far (1-based).
fn blend(stream: u32, pct: f32, expected: u32) -> f32 {
    let expected = expected.max(1);
    let done = stream.clamp(1, expected) - 1;
    ((done as f32 + pct / 100.0) / expected as f32).clamp(0.0, 0.99)
}

/// Parallel fragments per download. `--limit-rate` is per connection, so 4 fragments would
/// multiply a user's cap by four; with a cap set we stay on one connection.
fn fragments(limit: crate::settings::RateLimit) -> &'static str {
    if limit.arg().is_some() {
        "1"
    } else {
        "4"
    }
}

pub fn run_session(job: Job, cfg: Cfg, ctl: Arc<Control>, session: u64, tx: Sender<Envelope>) {
    let out = Chan { session, tx };
    match job {
        Job::Fetch(urls) => {
            logfile::line(&format!("session {session}: fetch {} link(s)", urls.len()));
            let mut seen: HashSet<String> = HashSet::new();
            for url in urls {
                if ctl.cancelled() {
                    break;
                }
                match fetch_items(&url, &cfg, &ctl) {
                    Ok((playlist, items)) => {
                        let items = number_batch(items, playlist, &mut seen);
                        logfile::line(&format!(
                            "session {session}: {url} → {} video(s)",
                            items.len()
                        ));
                        if !items.is_empty() && !out.send(Msg::Items(items)) {
                            return;
                        }
                    }
                    Err(e) => {
                        logfile::line(&format!("session {session}: {url} failed: {e}"));
                        if !out.send(Msg::FetchError(e)) {
                            return;
                        }
                    }
                }
            }
            out.send(Msg::FetchDone);
        }
        Job::Download(entries) => {
            let workers = cfg.parallel.clamp(1, 4);
            logfile::line(&format!(
                "session {session}: download {} video(s), {workers} at a time",
                entries.len()
            ));
            let queue = Mutex::new(VecDeque::from(entries));
            std::thread::scope(|s| {
                for _ in 0..workers {
                    s.spawn(|| worker(&queue, &cfg, &ctl, &out));
                }
            });
            // Half-written files are *kept*: yt-dlp resumes a `.part` in place, and deleting
            // them meant a cancel at 95% cost the whole file. Only ones too old to belong to a
            // retry anybody would still make are cleared out.
            let swept = sweep_stale_partials(&cfg.dir, PARTIAL_TTL, SystemTime::now());
            if swept > 0 {
                logfile::line(&format!("session {session}: removed {swept} stale partial file(s)"));
            }
            let fast = sweep_fast_partials(&cfg.dir, PARTIAL_TTL, SystemTime::now());
            if fast > 0 {
                logfile::line(&format!("session {session}: removed {fast} stale fast-engine folder(s)"));
            }
            logfile::line(&format!("session {session}: download session finished"));
            out.send(Msg::Finished);
        }
    }
}

fn fetch_items(url: &str, cfg: &Cfg, ctl: &Control) -> Result<(Option<String>, Vec<Item>), String> {
    let mut cmd = ytdlp(cfg);
    cmd.args([
        "--flat-playlist",
        "--no-warnings",
        "--ignore-errors",
        "--print",
        "ITEM\t%(id)s\t%(title)s\t%(duration_string)s\t%(playlist_title)s",
    ])
    .arg(url);
    logfile::line(&format!("run: {}", describe(&cmd)));

    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(spawn_err)?;

    let pid = child.id();
    ctl.add(pid);
    let err_thread =
        collect_stderr(child.stderr.take(), format!("fetch {pid}"), None);

    let mut items = Vec::new();
    let mut playlist: Option<String> = None;

    if let Some(stdout) = child.stdout.take() {
        for line in lines_lossy(stdout) {
            let Some(rest) = line.strip_prefix("ITEM\t") else { continue };
            let mut f = rest.splitn(4, '\t');
            let id = f.next().unwrap_or("").to_string();
            let title = f.next().unwrap_or("").to_string();
            let duration = clean_field(f.next().unwrap_or(""));
            let pl = clean_field(f.next().unwrap_or(""));
            if id.is_empty() || id == "NA" {
                continue;
            }
            if playlist.is_none() && !pl.is_empty() {
                playlist = Some(pl);
            }
            items.push(Item {
                id,
                title: if title.is_empty() || title == "NA" { "Untitled".into() } else { title },
                duration,
                status: Status::Queued,
                progress: 0.0,
                shown: 0.0,
                speed: String::new(),
                eta: String::new(),
                selected: true,
                thumb: None,
                playlist: None,
                pos: 0,
                pad: 0,
                note: String::new(),
                dir: None,
            });
        }
    }

    let _ = child.wait();
    ctl.remove(pid);
    let err = err_thread.join().unwrap_or_default();

    if ctl.cancelled() {
        return Err("Cancelled.".into());
    }
    if items.is_empty() {
        return Err(if err.last.is_empty() {
            "No videos found at that link.".into()
        } else {
            short_err(&err.last)
        });
    }
    Ok((playlist, items))
}

// ───────────────────────────── downloading ─────────────────────────────

/// Run yt-dlp for one entry and turn its result into a row status.
fn finished(cfg: &Cfg, entry: &Entry, ctl: &Control, out: &Chan) -> Status {
    match download_one(entry, cfg, ctl, out) {
        Ok(Outcome::Done) => Status::Done,
        Ok(Outcome::Skipped) => Status::Skipped,
        Err(_) if ctl.cancelled() => Status::Cancelled,
        Err(e) => Status::Failed(e),
    }
}

fn worker(queue: &Mutex<VecDeque<Entry>>, cfg: &Cfg, ctl: &Control, out: &Chan) {
    loop {
        if ctl.cancelled() {
            break;
        }
        let batch = take_batch(queue);
        if batch.is_empty() {
            break;
        }
        // Only batch when nothing can be skipped: with the archive on, a skipped video would
        // have to be told apart from a finished one by hand. The fast engine has no batching at
        // all — it takes one video per process — so its rows go through one at a time.
        let fast = fast_engine(cfg, &batch[0]).is_ok();
        if batch.len() > 1 && cfg.archive.is_none() && !fast {
            for (idx, status) in download_many(&batch, cfg, ctl, out) {
                out.send(Msg::Status(idx, status));
            }
            continue;
        }

        let entry = &batch[0];
        let idx = entry.idx;
        out.send(Msg::Status(idx, Status::Active));

        let status = match fast_engine(cfg, entry) {
            Ok(grab) => {
                let grab = grab.clone();
                logfile::line(&format!("{}: engine fast", entry.id));
                out.send(Msg::Note(idx, "fast engine".into()));
                match download_grab(entry, cfg, &grab, ctl, out) {
                    Ok(Outcome::Done) => Status::Done,
                    Ok(Outcome::Skipped) => Status::Skipped,
                    Err(_) if ctl.cancelled() => Status::Cancelled,
                    Err(e) => {
                        // A fast engine that fails is not allowed to cost the user the video.
                        logfile::line(&format!("{}: fast engine failed ({e}), falling back to yt-dlp", entry.id));
                        finished(cfg, entry, ctl, out)
                    }
                }
            }
            Err(reason) => {
                logfile::line(&format!("{}: engine yt-dlp ({reason})", entry.id));
                out.send(Msg::Note(idx, format!("yt-dlp · {reason}")));
                finished(cfg, entry, ctl, out)
            }
        };
        out.send(Msg::Status(idx, status));
    }
}

/// How many downloads one video needs: what yt-dlp announced, else the safe guess.
fn expected_streams(streams: &Streams, id: &str, default: u32) -> u32 {
    streams
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(id)
        .copied()
        .unwrap_or(default)
        .max(1)
}

/// The path a yt-dlp line names, with the quotes it puts around a merge target removed.
/// `[download] <path> has already been downloaded` names the same file its Destination line did.
fn path_after(line: &str, prefix: &str) -> Option<PathBuf> {
    let rest = line.strip_prefix(prefix)?.trim();
    let rest = rest.strip_suffix(" has already been downloaded").unwrap_or(rest);
    let rest = rest.trim().trim_matches('"').trim();
    (!rest.is_empty()).then(|| PathBuf::from(rest))
}

/// The file a finished run left behind. yt-dlp downloads into `<dir>/.ytgrab-tmp` and only then
/// extracts or merges into `dir`, keeping the stem and changing the extension, so the last path
/// it printed is usually a fragment that no longer exists. The file in `dir` itself is the answer.
fn settled(dir: &std::path::Path, printed: Option<PathBuf>) -> Option<PathBuf> {
    let printed = printed?;
    if printed.is_file() && printed.parent() == Some(dir) {
        return Some(printed);
    }
    let stem = printed.file_stem()?.to_os_string();
    let newest = std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file() && p.file_stem() == Some(stem.as_os_str()))
        .filter_map(|p| {
            let at = std::fs::metadata(&p).and_then(|m| m.modified()).ok()?;
            Some((at, p))
        })
        .max_by(|a, b| a.0.cmp(&b.0));
    match newest {
        Some((_, path)) => Some(path),
        // The download folder had nothing with that name: the printed path is all we know.
        None => printed.is_file().then_some(printed),
    }
}

/// Everything the download commands pass except `-o`, the progress template and the URLs.
fn option_args(cmd: &mut Command, cfg: &Cfg) {
    cmd.args(["--no-warnings", "--no-playlist", "--retries", "5", "--fragment-retries", "5"]);
    if let Some(container) = cfg.format.container() {
        cmd.args(["-f", cfg.quality.format(), "--merge-output-format", container]);
        if cfg.subtitles {
            cmd.args([
                "--write-subs",
                "--write-auto-subs",
                "--embed-subs",
                "--sub-langs",
                cfg.sub_langs.arg(),
            ]);
        }
    } else {
        cmd.args(["-f", "bestaudio/best", "-x", "--audio-format", "mp3", "--audio-quality", "0"]);
    }
    // `--limit-rate` is per connection, so parallel fragments would multiply the cap.
    cmd.args(["-N", fragments(cfg.limit)]);
    if let Some(rate) = cfg.limit.arg() {
        cmd.args(["--limit-rate", rate]);
    }
    match cfg.sponsorblock {
        SponsorBlock::Off => {}
        SponsorBlock::Mark => {
            cmd.args(["--sponsorblock-mark", "all"]);
        }
        SponsorBlock::Remove => {
            cmd.args(["--sponsorblock-remove", "sponsor,selfpromo,interaction"]);
        }
    }
    if cfg.embed_meta {
        cmd.args(["--embed-metadata", "--embed-thumbnail", "--convert-thumbnails", "jpg"]);
    }
}

/// Videos to hand to one yt-dlp process. Contiguous positions of the same playlist only: the
/// numbering comes from `--autonumber-start`, so a gap would renumber the rest of the run.
const BATCH: usize = 6;

fn take_batch(queue: &Mutex<VecDeque<Entry>>) -> Vec<Entry> {
    let mut q = queue.lock().unwrap_or_else(|e| e.into_inner());
    let Some(first) = q.pop_front() else {
        return Vec::new();
    };
    let mut batch = vec![first];
    // Single videos have nowhere to batch to, and a retry must not share a process with
    // anything else: it deliberately ignores the archive and wants its own verdict.
    if batch[0].playlist.is_none() || batch[0].force {
        return batch;
    }
    while batch.len() < BATCH {
        let Some(next) = q.front() else { break };
        let last = batch.last().expect("non-empty");
        if next.playlist != last.playlist
            || next.pos != last.pos + 1
            || next.pad != last.pad
            || next.force
        {
            break;
        }
        batch.push(q.pop_front().expect("front exists"));
    }
    batch
}

/// Several videos, one yt-dlp: saves a process spawn and a YouTube extraction per video, which
/// is most of the wait between "download" and the first byte. Per-row cancel still works — the
/// shared process is killed, and only the videos that had not started stay unfinished.
fn download_many(batch: &[Entry], cfg: &Cfg, ctl: &Control, out: &Chan) -> Vec<(usize, Status)> {
    let first = &batch[0];
    let dir = target_dir(&cfg.dir, first.playlist.as_deref());
    let pad = first.pad.max(2);
    let template = dir.join(format!("%(autonumber)0{pad}d - %(title)s.%(ext)s"));

    let mut cmd = ytdlp(cfg);
    cmd.args(["--newline", "--ignore-errors", "--progress-template"]);
    cmd.arg(concat!(
        "download:PROG|%(info.id)s|%(info.format_id)s|",
        "%(progress._percent_str)s|%(progress._speed_str)s|%(progress._eta_str)s"
    ));
    // `--ignore-errors` means the exit code no longer says whether every video made it, and a
    // failed audio stream prints an ERROR without naming its video. After a file is fully
    // written and merged yt-dlp prints this line, which is the only honest "done" signal.
    // Note: this template takes bare field names; the "info." prefix belongs to progress only.
    cmd.args(["--progress", "--print", "after_move:AFTER|%(id)s"]).arg("--autonumber-start");
    cmd.arg(first.pos.to_string());
    output_args(&mut cmd, cfg, &template);
    option_args(&mut cmd, cfg);
    for e in batch {
        cmd.arg(format!("https://www.youtube.com/watch?v={}", e.id));
    }
    logfile::line(&format!("run: {}", describe(&cmd)));

    let mut child = match cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn() {
        Ok(c) => c,
        Err(e) => {
            let msg = spawn_err(e);
            return batch.iter().map(|e| (e.idx, Status::Failed(msg.clone()))).collect();
        }
    };
    let pid = child.id();
    ctl.add(pid);
    if ctl.cancelled() {
        kill_pid(pid);
    }

    let by_id: HashMap<String, usize> = batch.iter().map(|e| (e.id.clone(), e.idx)).collect();
    let default_streams = if cfg.format.container().is_none() { 1 } else { 2 };
    let streams: Streams = Arc::new(Mutex::new(HashMap::new()));
    let err_thread = collect_stderr(child.stderr.take(), format!("batch {pid}"), Some(streams.clone()));

    // Per-row state: the formats that have started, the furthest the bar reached, and whether
    // anything happened at all (which is how a row is told apart from one that never ran).
    let mut formats: HashMap<String, Vec<String>> = HashMap::new();
    let mut best: HashMap<usize, f32> = HashMap::new();
    let mut touched: HashSet<usize> = HashSet::new();
    let mut finished: HashSet<usize> = HashSet::new();
    let mut last_sent = Instant::now() - Duration::from_secs(1);

    if let Some(stdout) = child.stdout.take() {
        for line in lines_lossy(stdout) {
            if let Some(id) = line.strip_prefix("AFTER|") {
                if let Some(&idx) = by_id.get(id.trim()) {
                    finished.insert(idx);
                }
                continue;
            }
            let Some(rest) = line.strip_prefix("PROG|") else {
                continue;
            };
            let mut parts = rest.split('|');
            let vid = parts.next().unwrap_or("").trim().to_string();
            let format = parts.next().unwrap_or("").trim().to_string();
            let pct = parts
                .next()
                .and_then(|s| s.trim().trim_end_matches('%').trim().parse::<f32>().ok());
            let speed = clean_field(parts.next().unwrap_or(""));
            let eta = clean_field(parts.next().unwrap_or(""));
            let Some(&idx) = by_id.get(&vid) else { continue };
            let seen = formats.entry(vid.clone()).or_default();
            if !format.is_empty() && !seen.contains(&format) {
                seen.push(format);
            }
            touched.insert(idx);
            let Some(pct) = pct else { continue };
            let expected = expected_streams(&streams, &vid, default_streams);
            let overall = blend(seen.len().max(1) as u32, pct, expected);
            let slot = best.entry(idx).or_insert(0.0);
            *slot = slot.max(overall);
            if last_sent.elapsed() >= Duration::from_millis(120) {
                last_sent = Instant::now();
                out.send(Msg::Progress { idx, p: *slot, speed: speed.clone(), eta: eta.clone() });
            }
        }
    }

    let code = child.wait().map(|s| s.code()).unwrap_or(None);
    ctl.remove(pid);
    let err = err_thread.join().unwrap_or_default();
    let cancelled = ctl.cancelled();

    let results: Vec<(usize, Status)> = batch
        .iter()
        .map(|e| {
            let st = if cancelled {
                Status::Cancelled
            } else if let Some(msg) = err.for_id(&e.id) {
                Status::Failed(short_err(&msg))
            } else if finished.contains(&e.idx) {
                Status::Done
            } else {
                // Started but never finished: a partial stream, not a success.
                let why = short_err(&err.last);
                let msg = match (touched.contains(&e.idx), why.is_empty()) {
                    (true, false) => why,
                    (true, true) => "Stopped before the file was finished.".to_string(),
                    (false, false) => why,
                    (false, true) => "yt-dlp did not report on this video.".to_string(),
                };
                Status::Failed(with_hint(&msg))
            };
            (e.idx, st)
        })
        .collect();

    logfile::line(&format!(
        "batch of {} finished (exit {code:?}): {} done",
        batch.len(),
        results.iter().filter(|(_, s)| *s == Status::Done).count()
    ));
    results
}
/// Arguments for a single video, minus the URL itself.
/// Where the file goes, and where its half-written pieces go.
///
/// yt-dlp's `-P temp:` only takes effect when `-o` is relative — with an absolute output path
/// the fragments are written beside the finished video anyway, which is how `Title.f616.mp4`
/// ended up in the download folder. So the folder moves into `-P home:` and `-o` keeps just the
/// name. The temp folder sits inside the download folder on purpose: yt-dlp merges there and
/// then *moves* the result, and a move across volumes is a second full copy of the file.
fn output_args(cmd: &mut Command, cfg: &Cfg, template: &std::path::Path) {
    match template.strip_prefix(&cfg.dir) {
        Ok(rel) => {
            cmd.arg("-P").arg(format!("home:{}", cfg.dir.display()));
            if let Some(tmp) = partials_dir(&cfg.dir, true) {
                cmd.arg("-P").arg(format!("temp:{}", tmp.display()));
            }
            cmd.arg("-o").arg(rel);
        }
        // A path outside the download folder cannot be expressed as one of yt-dlp's paths.
        Err(_) => {
            cmd.arg("-o").arg(template);
        }
    }
}

fn download_args(entry: &Entry, cfg: &Cfg, template: &std::path::Path) -> Vec<String> {
    let mut cmd = Command::new("yt-dlp");
    cmd.args(["--newline", "--progress-template"]);
    cmd.arg(concat!(
        "download:PROG|%(info.id)s|%(info.format_id)s|",
        "%(progress._percent_str)s|%(progress._speed_str)s|%(progress._eta_str)s"
    ));
    output_args(&mut cmd, cfg, template);
    option_args(&mut cmd, cfg);
    if let Some(archive) = &cfg.archive {
        // A retry is an explicit "do it again", so it ignores the skip-list even when it is on:
        // otherwise retrying a video yt-dlp had already recorded just reports "skipped".
        if !entry.force {
            cmd.arg("--download-archive").arg(archive);
        }
    }
    cmd.get_args()
        .map(|a| a.to_string_lossy().into_owned())
        .collect()
}

/// Remove everything left behind in the partials folder — half-written files from cancelled or
/// crashed runs. Returns how many files went, and how many bytes. The per-session sweep
/// (`sweep_partials`) only touches files it knows are partials; this is the "clean up now"
/// button, so it empties the folder.
pub fn clean_partials(root: &std::path::Path) -> (usize, u64) {
    let Some(dir) = partials_dir(root, false) else {
        return (0, 0);
    };
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return (0, 0);
    };
    let mut files = 0;
    let mut bytes = 0u64;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file() {
            let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
            if std::fs::remove_file(&path).is_ok() {
                files += 1;
                bytes += size;
            }
        }
    }
    let _ = std::fs::remove_dir(&dir);
    (files, bytes)
}

/// Where yt-dlp keeps fragments and partial files: a hidden folder beside the videos, not in
/// the cache. Same volume matters — yt-dlp finishes the merge in its temp folder and then moves
/// the result, and a move across volumes is a full copy of a file that can be gigabytes.
pub fn partials_dir(root: &std::path::Path, create: bool) -> Option<PathBuf> {
    let dir = root.join(".ytgrab-tmp");
    if create && std::fs::create_dir_all(&dir).is_err() {
        return None;
    }
    Some(dir)
}

/// How long a half-written file waits for the retry that would resume it.
const PARTIAL_TTL: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// Delete half-written files too old to be worth resuming. Called once every job in the session
/// has stopped, so a live download can never lose its own fragments.
fn sweep_stale_partials(root: &std::path::Path, ttl: Duration, now: SystemTime) -> usize {
    match partials_dir(root, false) {
        Some(dir) => sweep_dir(&dir, ttl, now),
        None => 0,
    }
}

/// The fast engine writes into a `.fast-<id>` folder inside the download dir, and keeping that
/// folder is what lets a retry resume from its `.part`. Nothing else owns those folders —
/// `grab::place` only runs in the same invocation — so a folder whose newest file has not moved
/// for a TTL is nobody's, `.part` or not.
fn sweep_fast_partials(root: &std::path::Path, ttl: Duration, now: SystemTime) -> usize {
    let Ok(entries) = std::fs::read_dir(root) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() || !entry.file_name().to_string_lossy().starts_with(".fast-") {
            continue;
        }
        // No timestamp, or one from the future (a clock that moved), counts as fresh: never throw
        // away a partial because the filesystem was quiet about its age.
        let fresh = newest_mtime(&path)
            .and_then(|at| now.duration_since(at).ok())
            .is_some_and(|age| age <= ttl);
        if !fresh && std::fs::remove_dir_all(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// The newest modification time anywhere under `dir`, or `None` when it holds no files.
fn newest_mtime(dir: &std::path::Path) -> Option<SystemTime> {
    let mut newest: Option<SystemTime> = None;
    let mut any = false;
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        any = true;
        let path = entry.path();
        let at = if path.is_dir() {
            newest_mtime(&path)
        } else {
            entry.metadata().ok().and_then(|m| m.modified().ok())
        };
        if let Some(at) = at {
            newest = Some(newest.map_or(at, |n| n.max(at)));
        }
    }
    any.then_some(newest).flatten()
}

/// `-P temp:` mirrors the output folder inside the fragment folder, so partials can sit a level
/// or two down; walk the whole thing rather than the top level only.
fn sweep_dir(dir: &std::path::Path, ttl: Duration, now: SystemTime) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            removed += sweep_dir(&path, ttl, now);
            // Nothing resumable left in it, so the mirror itself is nobody's.
            let _ = std::fs::remove_dir(&path);
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if !is_partial(&name) {
            continue;
        }
        // No timestamp is not evidence of age: leave it alone rather than throw away a file
        // that might be the only copy of somebody's hour.
        let stale = entry
            .metadata()
            .and_then(|m| m.modified())
            .map(|at| now.duration_since(at).map(|age| age > ttl).unwrap_or(false))
            .unwrap_or(false);
        if stale && std::fs::remove_file(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// Names yt-dlp gives a file it has not finished: `x.mp4.part`, `x.mp4.part-Frag12`,
/// `x.mp4.ytdl`, and the `.temp.mp4` it writes while muxing.
fn is_partial(name: &str) -> bool {
    name.ends_with(".part")
        || name.contains(".part-Frag")
        || name.ends_with(".ytdl")
        || name.contains(".temp.")
}

/// Remove a directory tree if it holds no files, bottom up. Returns whether it went.
#[cfg(test)]
fn empty_tree(dir: &std::path::Path) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if !empty_tree(&path) {
                return false;
            }
        } else {
            return false;
        }
    }
    std::fs::remove_dir(dir).is_ok()
}

/// YouTube answers 403 when it does not trust the client — too many ranges at once, or a
/// request it reads as a bot. Both are worth a second try, and cookies usually settle it, so
/// say so instead of leaving a bare "HTTP Error 403: Forbidden" in the row.
fn with_hint(msg: &str) -> String {
    let refused = msg.contains("403") || msg.contains("Forbidden");
    if refused && !msg.contains("cookies") {
        format!("{msg} — YouTube refused this one; retrying helps, and More options › cookies helps more.")
    } else {
        msg.to_string()
    }
}

// ───────────────────────────── the fast engine ─────────────────────────────

/// Which downloader runs this video. `Err` carries the reason the row shows when the answer is
/// yt-dlp, so the choice is visible rather than mysterious.
fn fast_engine<'a>(cfg: &'a Cfg, entry: &Entry) -> Result<&'a PathBuf, &'static str> {
    use crate::settings::Engine;
    let grab = cfg.grab.as_ref().ok_or("not installed")?;
    if cfg.engine == Engine::YtDlp {
        return Err("picked in More options");
    }
    let audio = cfg.format.container().is_none();
    if audio && cfg.engine != Engine::Fast {
        // The engine extracts audio itself, but ffmpeg runs at a fixed 192k CBR against yt-dlp's
        // V0 — measured at 265k on a 3:33 music track, 5.1 MB against 7.0 MB. That is a
        // quality-for-speed trade, so it is what explicitly picking Fast means and nothing else.
        return Err("audio at 265k");
    }
    if !audio && cfg.format != crate::settings::Format::Mp4 {
        // The engine has no --merge-output-format: asking for MKV would silently give .mp4.
        return Err("MKV output");
    }
    if !matches!(cfg.sponsorblock, SponsorBlock::Off) {
        return Err("SponsorBlock");
    }
    if cfg.subtitles && cfg.engine != Engine::Fast {
        // The engine writes `.srt` sidecars and cannot embed them (no --embed-subs), so subtitles
        // stay on yt-dlp unless speed is what was asked for.
        return Err("subtitles embedded");
    }
    if cfg.subtitles && audio {
        // In audio mode the engine muxes the track and never writes the subtitle tracks it
        // downloaded — asking for both would deliver half of what was asked for.
        return Err("subtitles with audio");
    }
    if !matches!(cfg.limit, RateLimit::Off) {
        // Reads as a sentence in the row ("yt-dlp · a rate limit is set"), because a bare
        // "the speed limit" read as though yt-dlp had applied one.
        return Err("a rate limit is set");
    }
    // Firefox cookies used to be vetoed here: the engine looked in `~/.mozilla/firefox`, a Linux
    // path, on every platform. Our 0.2.2 rebuild resolves %APPDATA% on Windows and trims the jar to
    // the YouTube hosts with a 512-byte value cap — without that trim the player request is
    // answered `HTTP 413 Payload Too Large`. An engine older than 0.2.2 fails here and the row
    // falls back to yt-dlp, which is where it was before.
    if cfg.engine == Engine::Auto {
        // Below this the engine's advantage is smaller than its own overhead, measured on a
        // 4.5 MB clip where it took 10.1 s against yt-dlp's 6.4 s.
        if entry.secs > 0 && entry.secs < 480 {
            return Err("short video");
        }
    }
    Ok(grab)
}

fn human_rate(bytes_per_sec: f32) -> String {
    if bytes_per_sec >= 1_048_576.0 {
        format!("{:.1} MB/s", bytes_per_sec / 1_048_576.0)
    } else {
        format!("{:.0} kB/s", bytes_per_sec / 1024.0)
    }
}

fn human_bytes(bytes: u64) -> String {
    if bytes >= 1_048_576 {
        format!("{:.1} MB", bytes as f32 / 1_048_576.0)
    } else {
        format!("{:.0} kB", bytes as f32 / 1024.0)
    }
}

fn dir_bytes(dir: &std::path::Path) -> u64 {
    std::fs::read_dir(dir)
        .map(|it| {
            it.filter_map(Result::ok)
                .filter_map(|e| e.metadata().ok())
                .filter(|m| m.is_file())
                .map(|m| m.len())
                .sum()
        })
        .unwrap_or(0)
}

/// Download through the fast engine. It gets a folder of its own because its `-o` flattens an
/// absolute path into one long file name, and because a folder of ours is something we can
/// count: the engine prints no progress at all when its stdout is a pipe, so the bar is fed by
/// the bytes appearing on disk against the size `--list-formats` reported up front.
fn download_grab(
    entry: &Entry,
    cfg: &Cfg,
    grab: &std::path::Path,
    ctl: &Control,
    out: &Chan,
) -> Result<Outcome, String> {
    let (idx, id) = (entry.idx, entry.id.as_str());
    let url = format!("https://www.youtube.com/watch?v={id}");
    let dir = dest_dir(entry, cfg);
    std::fs::create_dir_all(&dir).map_err(|e| format!("could not create {}: {e}", dir.display()))?;
    let temp = dir.join(format!(".fast-{id}"));
    // Keyed by video id, not row index, and deliberately **not** wiped: the engine resumes a
    // `.part` it finds next to its output (ytgrab-rs `download.rs` asks `metadata().len()` before
    // the first range request), so cancelling at 90% costs 10% instead of the whole file. A folder
    // per video also can't collide the way `.fast-<idx>` could after a re-numbered playlist.
    std::fs::create_dir_all(&temp).map_err(|e| format!("could not create {}: {e}", temp.display()))?;
    let leftover = dir_bytes(&temp);
    if leftover > 0 {
        logfile::line(&format!(
            "{id}: resuming {} left by the last attempt",
            human_bytes(leftover)
        ));
    }

    let mp4 = cfg.format == crate::settings::Format::Mp4;
    let audio = cfg.format.container().is_none();
    // Only a video download has two halves to pin. Asked to extract audio, the engine picks the
    // best audio stream by itself; a pinned `video+audio` pair would fetch a video to throw away.
    let plan = if audio {
        None
    } else {
        crate::grab::plan(grab, &url, cfg.quality, mp4)
    };
    let selector = plan
        .as_ref()
        .map(|p| p.ids())
        .unwrap_or_else(|| crate::grab::selector(cfg.quality));
    let expected = plan.as_ref().map(|p| p.total());
    let mut cmd = tools::command(Some(grab));
    cmd.current_dir(&temp);
    if audio {
        cmd.args(["-x", "--audio-format", "mp3"]);
    } else {
        cmd.arg("-f").arg(&selector);
    }
    cmd.arg("-o")
        .arg("%(title)s.%(ext)s")
        .args(["--fragments", "8", "--no-playlist"]);
    if cfg.subtitles && !audio {
        // Sidecar files, not embedded tracks: the engine has no --embed-subs, and `place` moves
        // them next to the video with the same name.
        cmd.args([
            "--write-subs",
            "--write-auto-subs",
            "--sub-lang",
            cfg.sub_langs.engine_arg(),
        ]);
    }
    if let Some(archive) = &cfg.archive {
        if !entry.force {
            cmd.arg("--download-archive").arg(archive);
        }
    }
    if let Some(b) = cfg.cookies.arg() {
        cmd.args(["--cookies-from-browser", b]);
    }
    cmd.arg(&url);
    logfile::line(&format!("run: {}", describe(&cmd)));

    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(spawn_err)?;
    let pid = child.id();
    ctl.add(pid);
    if ctl.cancelled() {
        kill_pid(pid);
    }
    let _drain = child.stdout.take().map(|stdout| {
        std::thread::spawn(move || {
            for _ in lines_lossy(stdout) {}
        })
    });
    let err_thread = collect_stderr(child.stderr.take(), format!("{id} {pid} (fast)"), None);

    let started = Instant::now();
    let mut last_sent = Instant::now() - Duration::from_secs(1);
    let mut status = None;
    while status.is_none() {
        status = child
            .try_wait()
            .map_err(|e| format!("could not wait for the fast engine: {e}"))?;
        if ctl.cancelled() {
            kill_pid(pid);
        }
        let bytes = dir_bytes(&temp);
        if status.is_none() {
            if last_sent.elapsed() >= Duration::from_millis(150) {
                last_sent = Instant::now();
                let secs = started.elapsed().as_secs_f32().max(0.05);
                let rate = bytes as f32 / secs;
                let p = expected
                    .map(|total| (bytes as f32 / total as f32).clamp(0.0, 0.99))
                    .unwrap_or(0.0);
                let eta = expected
                    .filter(|total| *total > bytes)
                    .map(|total| format!("{:.0}s", (total - bytes) as f32 / rate.max(1.0)))
                    .unwrap_or_default();
                let speed = format!("{} · {}", human_bytes(bytes), human_rate(rate));
                out.send(Msg::Progress { idx, p, speed, eta });
            }
            std::thread::sleep(Duration::from_millis(120));
        }
    }

    ctl.remove(pid);
    let err = err_thread.join().unwrap_or_default();
    let status = status.unwrap_or_default();

    if !status.success() {
        // Keep whatever the engine wrote: its `.part` is exactly what the next attempt resumes
        // from. Anything nobody retries is swept by TTL at the end of a session.
        if ctl.cancelled() {
            return Err("cancelled".into());
        }
        let why = short_err(&err.last);
        return Err(if why.is_empty() {
            format!("fast engine exited {}", status.code().unwrap_or(-1))
        } else {
            with_hint(&why)
        });
    }

    let prefix = entry
        .playlist
        .is_some()
        .then(|| format!("{:0width$}", entry.pos, width = entry.pad.max(2)));
    let placed = crate::grab::place(&temp, &dir, prefix);
    let _ = std::fs::remove_dir_all(&temp);
    match placed {
        Ok(path) => {
            let tagged = if cfg.embed_meta {
                let thumb = crate::thumbs::path(&entry.id)
                    .filter(|p| p.is_file())
                    .or_else(|| crate::thumbs::fetch(&entry.id));
                let done = match cfg.tools.ffmpeg.as_ref() {
                    Some(ff) => embed_tags(&path, &entry.title, thumb.as_deref(), ff),
                    None => Err("ffmpeg not found".to_string()),
                };
                match done {
                    Ok(()) => {
                        logfile::line(&format!("{id}: tags and artwork written"));
                        true
                    }
                    Err(e) => {
                        logfile::line(&format!("{id}: tags skipped ({e})"));
                        false
                    }
                }
            } else {
                false
            };
            out.send(Msg::Saved { idx, path: path.clone() });
            // What actually came out of this row: an extraction says its bitrate, because 192k is
            // the one thing the fast audio path gives up against yt-dlp's V0.
            let mut note = String::from("fast engine");
            if audio {
                note.push_str(" · 192k");
            }
            if cfg.subtitles && !audio {
                note.push_str(" · subs as .srt");
            }
            if tagged {
                note.push_str(" · tagged");
            }
            out.send(Msg::Note(idx, note));
            logfile::line(&format!(
                "{id}: fast engine wrote {} in {:.1}s",
                path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
                started.elapsed().as_secs_f32()
            ));
            Ok(Outcome::Done)
        }
        // It exits 0 without writing anything when the archive says the video is already here.
        Err(_) if cfg.archive.is_some() => Ok(Outcome::Skipped),
        Err(e) => Err(format!("fast engine: {e}")),
    }
}

/// The fast engine writes no tags and cannot attach artwork. Do it afterwards with a stream
/// copy, which is what yt-dlp's `--embed-metadata --embed-thumbnail` amounts to: same title,
/// same cover, no re-encode. A failure here is not worth failing the video over.
fn embed_tags(
    path: &std::path::Path,
    title: &str,
    thumb: Option<&std::path::Path>,
    ffmpeg: &std::path::Path,
) -> Result<(), String> {
    // mp3 carries artwork as an ID3 APIC frame rather than a video stream, so the output keeps the
    // file's own extension and the cover is re-encoded to mjpeg — a `-c copy` of the jpg into an
    // mp3 container is a stream no player will read.
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("mp4")
        .to_string();
    let audio_only = matches!(ext.as_str(), "mp3" | "m4a" | "opus" | "ogg" | "flac");
    let tmp = path.with_extension(format!("tagged.{ext}"));
    let mut cmd = Command::new(ffmpeg);
    cmd.args(["-y", "-loglevel", "error", "-i"]).arg(path);
    if let Some(thumb) = thumb {
        cmd.arg("-i").arg(thumb);
    }
    cmd.args(["-map", "0"]);
    if thumb.is_some() {
        // The cover becomes stream 1, flagged as artwork; the video itself is stream 0.
        cmd.args(["-map", "1", "-c", "copy"]);
        if audio_only {
            cmd.args(["-c:v", "mjpeg", "-id3v2_version", "3"]);
        }
        cmd.args(["-disposition:v:1", "attached_pic"]);
    } else {
        cmd.args(["-c", "copy"]);
    }
    cmd.arg("-metadata").arg(format!("title={title}"));
    cmd.arg(&tmp);
    let out = cmd.output().map_err(|e| e.to_string())?;
    if !out.status.success() || !tmp.is_file() {
        let _ = std::fs::remove_file(&tmp);
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(err.lines().last().unwrap_or("ffmpeg failed").to_string());
    }
    std::fs::rename(&tmp, path).map_err(|e| e.to_string())?;
    Ok(())
}

fn download_one(entry: &Entry, cfg: &Cfg, ctl: &Control, out: &Chan) -> Result<Outcome, String> {
    let (idx, id) = (entry.idx, entry.id.as_str());
    let dir = dest_dir(entry, cfg);
    let name = if entry.playlist.is_some() {
        format!("{:0width$} - %(title)s.%(ext)s", entry.pos, width = entry.pad.max(2))
    } else {
        "%(title)s.%(ext)s".to_string()
    };
    let template = dir.join(name);

    let args = download_args(entry, cfg, &template);
    let mut cmd = ytdlp(cfg);
    cmd.args(&args);
    cmd.arg(format!("https://www.youtube.com/watch?v={id}"));
    logfile::line(&format!("run: {}", describe(&cmd)));

    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(spawn_err)?;

    let pid = child.id();
    ctl.add(pid);
    if ctl.cancelled() {
        kill_pid(pid);
    }
    // How many separate downloads this video needs. yt-dlp reports it up front ("Downloading
    // 2 format(s)"), so the bar is scaled to the truth instead of assuming video+audio: on a
    // single-file fallback that assumption left the bar stuck at 50% until it jumped to done.
    let streams: Streams = Arc::new(Mutex::new(HashMap::new()));
    let err_thread = collect_stderr(child.stderr.take(), format!("{id} {pid}"), Some(streams.clone()));
    let started = Instant::now();
    let default_streams = if cfg.format.container().is_none() { 1 } else { 2 };

    let mut formats: Vec<String> = Vec::new();
    let mut best = 0.0f32;
    let mut skipped = false;
    // Where the file really lands: the download target first, then whatever a merge, extract or
    // convert step renamed it to. Only ever sent once the run has succeeded.
    let mut dest: Option<PathBuf> = None;
    let mut final_path: Option<PathBuf> = None;
    let mut last_sent = Instant::now() - Duration::from_secs(1);

    if let Some(stdout) = child.stdout.take() {
        for line in lines_lossy(stdout) {
            if let Some(rest) = line.strip_prefix("PROG|") {
                let mut parts = rest.split('|');
                let _vid = parts.next().unwrap_or("");
                let format = parts.next().unwrap_or("").trim().to_string();
                let pct = parts
                    .next()
                    .and_then(|s| s.trim().trim_end_matches('%').trim().parse::<f32>().ok());
                let speed = clean_field(parts.next().unwrap_or(""));
                let eta = clean_field(parts.next().unwrap_or(""));
                // Each format that starts is one more download; yt-dlp tells us how many to
                // expect, and the format ids it actually opens are the fallback when it doesn't.
                if !format.is_empty() && !formats.contains(&format) {
                    formats.push(format);
                }
                if let Some(pct) = pct {
                    let expected = expected_streams(&streams, id, default_streams);
                    best = best.max(blend(formats.len().max(1) as u32, pct, expected));
                    // Throttle UI updates to ~8/sec per worker.
                    if last_sent.elapsed() >= Duration::from_millis(120) {
                        last_sent = Instant::now();
                        out.send(Msg::Progress { idx, p: best, speed, eta });
                    }
                }
            } else if line.contains("has already been recorded in the archive") {
                skipped = true;
            } else if let Some(p) = path_after(&line, "[download] Destination:") {
                // The pre-merge file, or the finished one when nothing gets merged.
                dest = Some(p);
                out.send(Msg::Status(idx, Status::Active));
            } else if line.ends_with("has already been downloaded") {
                if let Some(p) = path_after(&line, "[download] ") {
                    dest = Some(p);
                }
            } else if let Some(p) = path_after(&line, "[Merger] Merging formats into ")
                .or_else(|| path_after(&line, "[ExtractAudio] Destination:"))
                .or_else(|| path_after(&line, "[VideoConvertor] Destination:"))
                .or_else(|| path_after(&line, "[FixupM3u8] Destination:"))
            {
                // A merge replaces the fragment name with the real one; the last name wins.
                final_path = Some(p);
                out.send(Msg::Status(idx, Status::Merging));
            } else if line.starts_with("[Merger]")
                || line.starts_with("[ExtractAudio]")
                || line.starts_with("[VideoConvertor]")
                || line.starts_with("[EmbedThumbnail]")
                || line.starts_with("[ThumbnailsConvertor]")
                || line.starts_with("[Metadata]")
                || line.starts_with("[EmbedSubtitle]")
            {
                out.send(Msg::Status(idx, Status::Merging));
            }
        }
    }

    let status = child.wait();
    ctl.remove(pid);
    let err = err_thread.join().unwrap_or_default();

    let outcome = match status {
        Ok(s) if s.success() => Ok(if skipped { Outcome::Skipped } else { Outcome::Done }),
        Ok(s) => Err(with_hint(&format!(
            "exit {}: {}",
            s.code().unwrap_or(-1),
            short_err(&err.last)
        ))),
        Err(e) => Err(format!("could not wait for yt-dlp: {e}")),
    };
    if matches!(outcome, Ok(Outcome::Done) | Ok(Outcome::Skipped)) {
        if let Some(path) = settled(&dir, final_path.or(dest)) {
            out.send(Msg::Saved { idx, path });
        }
    }
    logfile::line(&format!(
        "{id}: {} in {:.1}s",
        match &outcome {
            Ok(Outcome::Done) => "done".to_string(),
            Ok(Outcome::Skipped) => "already in archive".to_string(),
            Err(e) => e.clone(),
        },
        started.elapsed().as_secs_f32()
    ));
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::process::Child;

    /// A child that would outlive the test if nothing stopped it.
    fn sleeper() -> Child {
        let mut cmd = if cfg!(windows) {
            let mut c = tools::command(Some(Path::new("cmd")));
            // `ping` is the portable sleep on Windows and gives us a grandchild to worry about.
            c.args(["/c", "ping", "-n", "60", "127.0.0.1"]);
            c
        } else {
            let mut c = tools::command(Some(Path::new("sleep")));
            c.arg("60");
            c
        };
        cmd.stdout(Stdio::null()).stderr(Stdio::null()).spawn().expect("spawn")
    }

    fn item(id: &str) -> Item {
        Item {
            id: id.into(),
            title: id.into(),
            duration: String::new(),
            status: Status::Queued,
            progress: 0.0,
            shown: 0.0,
            speed: String::new(),
            eta: String::new(),
            selected: true,
            thumb: None,
            playlist: None,
            pos: 0,
            pad: 0,
            note: String::new(),
            dir: None,
        }
    }

    fn wait_dead(child: &mut Child) -> bool {
        for _ in 0..50 {
            if matches!(child.try_wait(), Ok(Some(_))) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        false
    }

    /// A folder picked for a watch is used exactly as picked; everything else nests under the
    /// playlist folder the way a plain playlist download does.
    #[test]
    fn a_watch_folder_is_used_as_picked() {
        let cfg = cfg_for_tests();
        let mut entry = entry_at(1, Some("Mix"), false);
        assert_eq!(dest_dir(&entry, &cfg), cfg.dir.join("Mix"));
        entry.dir = Some(PathBuf::from("/music/chill"));
        assert_eq!(dest_dir(&entry, &cfg), PathBuf::from("/music/chill"));
        // A single video keeps landing straight in the session folder.
        let single = entry_at(1, None, false);
        assert_eq!(dest_dir(&single, &cfg), cfg.dir);
    }

    #[test]
    fn cancel_actually_stops_the_child_process() {
        let mut child = sleeper();
        let pid = child.id();
        let ctl = Control::default();
        ctl.add(pid);
        std::thread::sleep(Duration::from_millis(300));
        ctl.cancel();
        assert!(ctl.cancelled());
        assert!(wait_dead(&mut child), "cancel left pid {pid} running");
    }

    #[test]
    fn a_finished_child_is_dropped_from_the_cancel_list() {
        let ctl = Control::default();
        ctl.add(4242);
        ctl.remove(4242);
        assert!(ctl.pids.lock().unwrap().is_empty());
    }

    #[test]
    fn numbering_has_no_gaps_and_pads_by_playlist_length() {
        let mut seen = HashSet::new();
        let first = number_batch(vec![item("a"), item("b"), item("c")], Some("Mix".into()), &mut seen);
        assert_eq!(first.iter().map(|i| i.pos).collect::<Vec<_>>(), [1, 2, 3]);
        assert_eq!(first[0].pad, 2, "three videos still get two digits");

        // Second link repeats b and c: the survivors are numbered 1..n, not 3..n.
        let second = number_batch(vec![item("b"), item("c"), item("d")], Some("Mix".into()), &mut seen);
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].id, "d");
        assert_eq!(second[0].pos, 1);
        assert_eq!(second[0].pad, 2);
    }

    #[test]
    fn a_long_playlist_gets_three_digit_prefixes() {
        let mut seen = HashSet::new();
        let many: Vec<Item> = (0..120).map(|i| item(&format!("v{i}"))).collect();
        let out = number_batch(many, Some("Long".into()), &mut seen);
        assert_eq!(out[0].pad, 3);
        assert_eq!(out[99].pos, 100);
        // What the -o template produces for the hundredth video.
        assert_eq!(format!("{:0width$} - x.mp4", out[99].pos, width = out[99].pad.max(2)),
                   "100 - x.mp4");
        assert_eq!(format!("{:0width$} - x.mp4", out[8].pos, width = out[8].pad.max(2)),
                   "009 - x.mp4");
    }

    #[test]
    fn a_rate_limit_turns_off_parallel_fragments() {
        use crate::settings::RateLimit;
        assert_eq!(fragments(RateLimit::Off), "4");
        assert_eq!(fragments(RateLimit::M5), "1");
    }

    #[test]
    fn the_bar_is_scaled_to_the_real_number_of_streams() {
        // Single-file fallback: yt-dlp says "Downloading 1 format(s)", so 50% of the file is
        // 50% of the bar — the old assumption of two streams parked it there.
        assert!((blend(1, 50.0, 1) - 0.50).abs() < 1e-3);
        assert!((blend(1, 100.0, 1) - 0.99).abs() < 1e-3);
        // Merged download: video stream fills the first half, audio the second.
        assert!((blend(1, 100.0, 2) - 0.50).abs() < 1e-3);
        assert!((blend(2, 0.0, 2) - 0.50).abs() < 1e-3);
        assert!((blend(2, 50.0, 2) - 0.75).abs() < 1e-3);
        // Never 100% before the file is actually merged and written.
        assert!(blend(2, 100.0, 2) <= 0.99);
        // A stale stream count can never push the bar past its range.
        assert!(blend(5, 100.0, 2) <= 0.99);
    }

    #[test]
    #[ignore = "network: runs a whole session through the worker"]
    fn a_session_runs_on_the_fast_engine_when_it_is_allowed_to() {
        let grab = tools::bin_dir().join(if cfg!(windows) { "ytgrab.exe" } else { "ytgrab" });
        assert!(grab.is_file(), "install the fast engine first: {}", grab.display());
        let dir = std::env::temp_dir().join("ytgrab-session-test");
        let _ = std::fs::remove_dir_all(&dir);
        let mut cfg = cfg_for_tests();
        cfg.dir = dir.clone();
        cfg.engine = crate::settings::Engine::Fast;
        cfg.grab = Some(grab);
        cfg.parallel = 1;
        let entry = Entry {
            id: "dQw4w9WgXcQ".into(),
            secs: 212,
            ..entry_at(1, None, false)
        };
        let (tx, rx) = async_channel::unbounded();
        let ctl = Arc::new(Control::default());
        let started = Instant::now();
        let worker = std::thread::spawn(move || run_session(Job::Download(vec![entry]), cfg, ctl, 1, tx));
        let mut done = None;
        while let Ok(env) = rx.recv_blocking() {
            if let Msg::Status(_, ref status) = env.msg {
                if matches!(status, Status::Done | Status::Failed(_)) {
                    done = Some(format!("{status:?}"));
                    break;
                }
            }
        }
        let _ = worker.join();
        println!("session finished as {:?} in {:.1}s", done, started.elapsed().as_secs_f32());
        assert!(done.as_deref() == Some("Done"), "session ended as {done:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "network: drives the real fast engine, then reads the tags back with ffmpeg"]
    fn a_fast_session_tags_its_file_like_yt_dlp_would() {
        let grab = tools::bin_dir().join(if cfg!(windows) { "ytgrab.exe" } else { "ytgrab" });
        assert!(grab.is_file(), "install the fast engine first: {}", grab.display());
        let dir = std::env::temp_dir().join("ytgrab-tag-session-test");
        let _ = std::fs::remove_dir_all(&dir);
        let mut cfg = cfg_for_tests();
        cfg.dir = dir.clone();
        cfg.engine = crate::settings::Engine::Fast;
        cfg.grab = Some(grab);
        cfg.parallel = 1;
        cfg.embed_meta = true;
        // cfg_for_tests() leaves the tool paths empty; the tag step needs the real ffmpeg.
        cfg.tools = crate::tools::detect();
        let ffmpeg = match cfg.tools.ffmpeg.clone() {
            Some(p) => p,
            None => panic!("ffmpeg is required for this test"),
        };
        let entry = Entry {
            id: "dQw4w9WgXcQ".into(),
            secs: 212,
            title: "Tag Test".into(),
            ..entry_at(1, None, false)
        };
        let (tx, rx) = async_channel::unbounded();
        let ctl = Arc::new(Control::default());
        let worker = std::thread::spawn(move || run_session(Job::Download(vec![entry]), cfg, ctl, 1, tx));
        let mut done = None;
        while let Ok(env) = rx.recv_blocking() {
            if let Msg::Status(_, ref status) = env.msg {
                if matches!(status, Status::Done | Status::Failed(_)) {
                    done = Some(format!("{status:?}"));
                    break;
                }
            }
        }
        let _ = worker.join();
        assert!(done.as_deref() == Some("Done"), "session ended as {done:?}");

        let file = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .find(|p| p.extension().is_some_and(|e| e == "mp4"))
            .expect("the session wrote an mp4");
        let out = Command::new(&ffmpeg)
            .args(["-loglevel", "error", "-i"])
            .arg(&file)
            .args(["-f", "ffmetadata", "-"])
            .output()
            .expect("ffmpeg");
        let meta = String::from_utf8_lossy(&out.stdout);
        println!("file {} metadata:
{meta}", file.display());
        assert!(meta.contains("title=Tag Test"), "no title tag: {meta}");
        let probe = Command::new(&ffmpeg).arg("-i").arg(&file).output().expect("ffmpeg");
        let info = String::from_utf8_lossy(&probe.stderr);
        assert!(info.contains("attached pic"), "no cover art: {info}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "network: real yt-dlp run, checks where the fragments land"]
    fn a_real_download_keeps_its_fragments_in_the_hidden_folder() {
        let ytdlp = match crate::tools::detect().ytdlp {
            Some(p) => p,
            None => panic!("yt-dlp is required for this test"),
        };
        let dir = std::env::temp_dir().join("ytgrab-paths-test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut cfg = cfg_for_tests();
        cfg.dir = dir.clone();
        cfg.parallel = 1;
        // This IP gets the "confirm you're not a bot" page from the anonymous client, so the
        // test uses the same cookie path the app would.
        cfg.cookies = crate::settings::Browser::Firefox;
        // A small, long-lived video: the point is the paths, not the bytes.
        let entry = Entry { id: "dQw4w9WgXcQ".into(), secs: 213, ..entry_at(1, None, false) };
        let args = download_args(&entry, &cfg, &dir.join("%(title)s.%(ext)s"));
        let out = Command::new(&ytdlp)
            .args(&args)
            .arg("https://www.youtube.com/watch?v=dQw4w9WgXcQ")
            .output()
            .expect("yt-dlp");
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));

        let files: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        let video = files.iter().find(|f| f.ends_with(".mp4") || f.ends_with(".webm"));
        assert!(video.is_some(), "no video in the folder: {files:?}");
        assert!(
            !files.iter().any(|f| f.ends_with(".part") || f.contains(".f1")),
            "fragments left beside the video: {files:?}"
        );
        let tmp = dir.join(".ytgrab-tmp");
        assert!(tmp.is_dir(), "the temp folder was never used: {files:?}");
        let left: Vec<String> = std::fs::read_dir(&tmp)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(left.is_empty(), "temp folder not emptied: {left:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "network: drives the real fast engine"]
    fn the_fast_engine_writes_the_file_where_the_app_expects_it() {
        let grab = tools::bin_dir().join(if cfg!(windows) { "ytgrab.exe" } else { "ytgrab" });
        assert!(grab.is_file(), "install the fast engine first: {}", grab.display());
        let dir = std::env::temp_dir().join("ytgrab-fast-test");
        let _ = std::fs::remove_dir_all(&dir);
        let mut cfg = cfg_for_tests();
        cfg.dir = dir.clone();
        cfg.engine = crate::settings::Engine::Fast;
        cfg.quality = Quality::P1080;
        let entry = Entry {
            id: "dQw4w9WgXcQ".into(),
            secs: 212,
            ..entry_at(1, None, false)
        };
        let (tx, rx) = async_channel::unbounded();
        let chan = Chan { session: 0, tx };
        let ctl = Control::default();
        let started = Instant::now();
        let res = download_grab(&entry, &cfg, &grab, &ctl, &chan);
        let took = started.elapsed().as_secs_f32();
        assert!(matches!(res, Ok(Outcome::Done)), "{:?}", res.err());

        let names: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names.len(), 1, "the temp folder should be gone: {names:?}");
        let size = std::fs::metadata(dir.join(&names[0])).unwrap().len();
        println!("{} in {took:.1}s ({:.1} MB)", names[0], size as f32 / 1_048_576.0);
        assert!(size > 70_000_000, "unexpected size {size}");

        let (mut seen, mut last) = (0, 0.0f32);
        while let Ok(env) = rx.try_recv() {
            if let Msg::Progress { p, .. } = env.msg {
                seen += 1;
                last = p;
            }
        }
        println!("{seen} progress updates, last {last:.2}");
        assert!(seen > 3 && last > 0.9, "the bar never moved: {seen} updates, last {last}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn auto_spends_ytdlp_only_where_the_fast_engine_loses_something() {
        use crate::settings::Engine;
        let mut cfg = cfg_for_tests();
        let grab = std::path::PathBuf::from("ytgrab.exe");
        cfg.grab = Some(grab.clone());
        let long = entry_at(3, Some("list"), false);
        let short = Entry { secs: 200, ..entry_at(4, Some("list"), false) };

        // Nothing in the way: Auto takes the fast engine on a long video…
        assert!(fast_engine(&cfg, &long).is_ok());
        // …but not on a short one, where it is measurably slower than yt-dlp.
        assert_eq!(fast_engine(&cfg, &short), Err("short video"));
        // yt-dlp-only features veto it, except where Fast trades the feature for speed.
        cfg.subtitles = true;
        assert_eq!(fast_engine(&cfg, &long), Err("subtitles embedded"));
        cfg.engine = Engine::Fast;
        assert!(fast_engine(&cfg, &long).is_ok(), "Fast writes subtitles as sidecars");
        // …except with audio, where the engine downloads the subtitle and then never writes it.
        cfg.format = crate::settings::Format::Mp3;
        assert_eq!(fast_engine(&cfg, &long), Err("subtitles with audio"));
        cfg.format = crate::settings::Format::Mp4;
        cfg.engine = Engine::Auto;
        cfg.subtitles = false;
        // Music: the engine extracts at a fixed 192k against yt-dlp's V0 (265k on a real track),
        // so Auto leaves audio to yt-dlp…
        cfg.format = crate::settings::Format::Mp3;
        assert_eq!(fast_engine(&cfg, &long), Err("audio at 265k"));
        // …and Fast spends that quality for the speed, which is what picking it means.
        cfg.engine = Engine::Fast;
        assert!(fast_engine(&cfg, &long).is_ok(), "Fast extracts audio itself");
        cfg.engine = Engine::Auto;
        cfg.format = crate::settings::Format::Mp4;
        cfg.limit = RateLimit::M5;
        assert_eq!(fast_engine(&cfg, &long), Err("a rate limit is set"));
        cfg.limit = RateLimit::Off;
        cfg.engine = Engine::YtDlp;
        assert!(fast_engine(&cfg, &long).is_err());
        cfg.engine = Engine::Fast;
        assert!(fast_engine(&cfg, &short).is_ok(), "Fast overrides the length rule");
        cfg.grab = None;
        assert_eq!(fast_engine(&cfg, &long), Err("not installed"));
    }

    #[test]
    fn stream_count_is_read_from_ytdlps_own_line() {
        assert_eq!(format_count("[info] 0eKVizvYSUQ: Downloading 1 format(s): 18"), Some(1));
        assert_eq!(
            format_count("[info] 0eKVizvYSUQ: Downloading 2 format(s): 137+140"),
            Some(2)
        );
        assert_eq!(format_count("[download] Destination: x.mp4"), None);
        assert_eq!(format_count("[info] Downloading 0 format(s)"), None);
        assert_eq!(format_count("Downloading playlist"), None);
    }

    /// "Open folder" is only as good as the path: the merge step renames the fragment, so the
    /// last name yt-dlp prints is the file that exists.
    #[test]
    fn the_saved_path_comes_from_the_last_path_a_run_prints() {
        assert_eq!(
            path_after("[download] Destination: C:\\v\\T.f137.mp4", "[download] Destination:"),
            Some(PathBuf::from("C:\\v\\T.f137.mp4"))
        );
        assert_eq!(
            path_after("[Merger] Merging formats into \"C:\\v\\T.mp4\"", "[Merger] Merging formats into "),
            Some(PathBuf::from("C:\\v\\T.mp4"))
        );
        assert_eq!(
            path_after(
                "[download] C:\\v\\T.mp4 has already been downloaded",
                "[download] "
            ),
            Some(PathBuf::from("C:\\v\\T.mp4"))
        );
        assert_eq!(path_after("[download] Destination:", "[download] Destination:"), None);
    }

    /// The extract step moves the file out of `.ytgrab-tmp` and renames `.webm` to `.mp3`: the
    /// path "Open folder" gets must be the one that exists afterwards.
    #[test]
    fn a_path_left_in_the_temp_folder_settles_on_the_real_file() {
        let root = std::env::temp_dir().join(format!("ytgrab-settled-{}", std::process::id()));
        let out = root.join("out");
        let tmp = out.join(".ytgrab-tmp");
        std::fs::create_dir_all(&tmp).unwrap();
        let real = out.join("Me at the zoo.mp3");
        std::fs::write(&real, b"x").unwrap();

        // The fragment yt-dlp printed is gone by the time the run ends.
        let printed = tmp.join("Me at the zoo.webm");
        assert_eq!(settled(&out, Some(printed)), Some(real.clone()));
        // A path already in the download folder is used as-is.
        assert_eq!(settled(&out, Some(real.clone())), Some(real.clone()));
        // Nothing printed, nothing to point at.
        assert_eq!(settled(&out, None), None);

        std::fs::remove_dir_all(&root).ok();
    }

    fn cfg_for_tests() -> Cfg {
        Cfg {
            dir: std::path::PathBuf::from("out"),
            quality: Quality::Best,
            format: crate::settings::Format::Mp4,
            parallel: 1,
            subtitles: false,
            sub_langs: crate::settings::SubLang::English,
            embed_meta: false,
            archive: None,
            cookies: Browser::None,
            limit: RateLimit::Off,
            sponsorblock: SponsorBlock::Off,
            tools: Found::default(),
            engine: crate::settings::Engine::Auto,
            grab: None,
        }
    }

    fn entry_at(pos: usize, playlist: Option<&str>, force: bool) -> Entry {
        Entry {
            idx: pos,
            id: format!("id{pos:011}"),
            title: format!("Title {pos}"),
            playlist: playlist.map(str::to_string),
            pos,
            pad: 2,
            secs: 1000,
            force,
            dir: None,
        }
    }

    #[test]
    fn the_sweep_knows_what_is_half_written() {
        assert!(is_partial("Title.f616.mp4.part"));
        assert!(is_partial("Title.mp4.part-Frag12"));
        assert!(is_partial("Title.mp4.ytdl"));
        assert!(is_partial("Title.temp.mp4"));
        assert!(!is_partial("Title.mp4"));
        assert!(!is_partial("Title.party.mp4"));
    }

    #[test]
    fn an_empty_mirror_folder_goes_but_a_folder_holding_a_file_stays() {
        let dir = std::env::temp_dir().join("ytgrab-sweep-test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("Playlist")).unwrap();

        assert!(empty_tree(&dir), "nothing inside means the tree goes");
        assert!(!dir.exists());

        std::fs::create_dir_all(dir.join("Playlist")).unwrap();
        let kept = dir.join("Playlist").join("finished.mp4");
        std::fs::write(&kept, b"whole").unwrap();
        assert!(!empty_tree(&dir), "a tree with a file must not go");
        assert!(kept.is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A cancel used to delete every `.part` in the folder, so the retry started from zero and
    /// the "resumes if you retry" line on the card was a lie. Fresh fragments must survive; only
    /// ones far too old to belong to a retry anybody would make are cleared.
    #[test]
    fn fresh_partials_are_kept_for_resume_and_stale_ones_go() {
        let root = std::env::temp_dir().join(format!("ytgrab-resume-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mirror = root.join(".ytgrab-tmp").join("Playlist");
        std::fs::create_dir_all(&mirror).unwrap();
        let part = mirror.join("05 - Song.mp4.part");
        std::fs::write(&part, b"half").unwrap();
        let whole = mirror.join("06 - Other.mp4");
        std::fs::write(&whole, b"whole").unwrap();

        // A day old is worth resuming: nothing is deleted on a normal session end.
        let swept = sweep_stale_partials(&root, PARTIAL_TTL, SystemTime::now());
        assert_eq!(swept, 0, "a fresh fragment must survive the session");
        assert!(part.is_file(), "the retry has to find its .part");

        // A week and a bit later nothing can own it any more.
        let later = SystemTime::now() + PARTIAL_TTL + Duration::from_secs(3_600);
        let swept = sweep_stale_partials(&root, PARTIAL_TTL, later);
        assert_eq!(swept, 1, "one stale fragment goes");
        assert!(!part.exists());
        assert!(whole.is_file(), "a finished file is never a fragment");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The fast engine's folder is what makes its retry resume, so it must survive a session and
    /// age out on its own TTL — including folders that hold no `.part` (the engine names its
    /// output differently, and a finished stream plus a missing one is still nobody's).
    #[test]
    fn fast_folders_survive_a_session_and_age_out_by_ttl() {
        let root = std::env::temp_dir().join(format!("ytgrab-fast-sweep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".fast-dQw4w9WgXcQ")).unwrap();
        std::fs::create_dir_all(root.join("Playlist")).unwrap();
        let part = root.join(".fast-dQw4w9WgXcQ").join("Song.f137.mp4.part");
        std::fs::write(&part, b"half").unwrap();
        let playlist_file = root.join("Playlist").join("Song.mp4");
        std::fs::write(&playlist_file, b"whole").unwrap();

        assert_eq!(
            sweep_fast_partials(&root, PARTIAL_TTL, SystemTime::now()),
            0,
            "a fresh folder is a retry waiting to happen"
        );
        assert!(part.is_file());

        let later = SystemTime::now() + PARTIAL_TTL + Duration::from_secs(3_600);
        assert_eq!(sweep_fast_partials(&root, PARTIAL_TTL, later), 1);
        assert!(!root.join(".fast-dQw4w9WgXcQ").exists());
        assert!(
            playlist_file.is_file(),
            "only `.fast-*` folders are the engine's to lose"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn tagging_writes_the_title_and_attaches_the_cover() {
        let ffmpeg = match crate::tools::detect().ffmpeg {
            Some(p) => p,
            None => return,
        };
        let dir = std::env::temp_dir().join("ytgrab-tags-test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let video = dir.join("in.mp4");
        let cover = dir.join("cover.jpg");
        let made = std::process::Command::new(&ffmpeg)
            .args(["-y", "-loglevel", "error", "-f", "lavfi", "-i", "testsrc=duration=1:size=160x120:rate=10"])
            .args(["-f", "lavfi", "-i", "sine=frequency=440:duration=1"])
            .args(["-pix_fmt", "yuv420p", "-shortest"])
            .arg(&video)
            .status()
            .expect("ffmpeg");
        assert!(made.success());
        let shot = std::process::Command::new(&ffmpeg)
            .args(["-y", "-loglevel", "error", "-f", "lavfi", "-i", "color=c=teal:s=160x120", "-frames:v", "1"])
            .arg(&cover)
            .status()
            .expect("ffmpeg");
        assert!(shot.success());

        embed_tags(&video, "A Title", Some(&cover), &ffmpeg).expect("tagging succeeds");

        // -f ffmetadata reads back what ffprobe would print for the container tags.
        let out = std::process::Command::new(&ffmpeg)
            .args(["-loglevel", "error", "-i"])
            .arg(&video)
            .args(["-f", "ffmetadata", "-"])
            .output()
            .expect("ffmpeg");
        let meta = String::from_utf8_lossy(&out.stdout);
        assert!(meta.contains("title=A Title"), "metadata was: {meta}");

        let probe = std::process::Command::new(&ffmpeg).arg("-i").arg(&video).output().expect("ffmpeg");
        let info = String::from_utf8_lossy(&probe.stderr);
        assert!(info.contains("attached pic"), "no cover stream: {info}");

        // Same for an mp3: artwork there is an ID3 APIC frame, not a video stream, and the args
        // that attach it differ (mjpeg, tag version 3) — the video path's `-c copy` would leave a
        // cover stream no player reads.
        let track = dir.join("in.mp3");
        let made = std::process::Command::new(&ffmpeg)
            .args(["-y", "-loglevel", "error", "-f", "lavfi", "-i", "sine=frequency=440:duration=1"])
            .arg(&track)
            .status()
            .expect("ffmpeg");
        assert!(made.success());
        embed_tags(&track, "A Track", Some(&cover), &ffmpeg).expect("tagging an mp3 succeeds");
        let probe = std::process::Command::new(&ffmpeg).arg("-i").arg(&track).output().expect("ffmpeg");
        let info = String::from_utf8_lossy(&probe.stderr);
        assert!(info.contains("attached pic"), "no cover on the mp3: {info}");
        assert!(info.contains("Audio: mp3"), "the audio stream survived: {info}");
        let meta = std::process::Command::new(&ffmpeg)
            .args(["-loglevel", "error", "-i"])
            .arg(&track)
            .args(["-f", "ffmetadata", "-"])
            .output()
            .expect("ffmpeg");
        let meta = String::from_utf8_lossy(&meta.stdout);
        assert!(meta.contains("title=A Track"), "mp3 metadata was: {meta}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The fast path end to end for what 0.6.0 adds: audio extracted by the engine (`-x`, 192k)
    /// with artwork still attached afterwards, and subtitles arriving as files beside a video.
    /// Ignored because it downloads from YouTube and needs the fast engine in the managed bin
    /// folder.
    #[test]
    #[ignore]
    fn the_fast_engine_extracts_audio_and_brings_the_subtitles_with_it() {
        use crate::settings::{Engine, Format};
        let grab = match crate::tools::find_grab() {
            Some(g) => g,
            None => return,
        };
        let root = std::env::temp_dir().join("ytgrab-fast-audio-test");
        let _ = std::fs::remove_dir_all(&root);
        let notes = |dir: &std::path::Path| -> Vec<String> {
            std::fs::read_dir(dir)
                .unwrap()
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        };

        // 1. Audio: the engine extracts the track itself and the row says what it gave up.
        let dir = root.join("audio");
        std::fs::create_dir_all(&dir).unwrap();
        let mut cfg = cfg_for_tests();
        cfg.engine = Engine::Fast;
        cfg.format = Format::Mp3;
        cfg.dir = dir.clone();
        let entry = Entry {
            secs: 213,
            force: true,
            ..entry_at(1, None, true)
        };
        let entry = Entry {
            id: "dQw4w9WgXcQ".into(),
            title: "Never Gonna Give You Up".into(),
            ..entry
        };
        let ctl = Control::default();
        let (tx, rx) = async_channel::unbounded();
        let out = Chan { session: 1, tx };
        download_grab(&entry, &cfg, &grab, &ctl, &out).expect("the fast engine extracts audio");
        let mut said = Vec::new();
        while let Ok(env) = rx.try_recv() {
            if let Msg::Note(_, note) = env.msg {
                said.push(note);
            }
        }
        assert_eq!(said, ["fast engine · 192k"]);
        let files = notes(&dir);
        assert!(files.iter().any(|f| f.ends_with(".mp3")), "{files:?}");

        // 2. Subtitles: the engine writes `.srt` beside the video and `place` brings it along.
        // 480p keeps the test's download small; the same video as stage 1 is the one that answers
        // without cookies on this machine.
        let dir = root.join("video");
        std::fs::create_dir_all(&dir).unwrap();
        cfg.format = Format::Mp4;
        cfg.quality = crate::settings::Quality::P480;
        cfg.subtitles = true;
        cfg.dir = dir.clone();
        let entry = Entry {
            id: "dQw4w9WgXcQ".into(),
            secs: 213,
            ..entry
        };
        let (tx, rx) = async_channel::unbounded();
        let out = Chan { session: 2, tx };
        download_grab(&entry, &cfg, &grab, &ctl, &out).expect("a video with its subtitle");
        let mut said = Vec::new();
        while let Ok(env) = rx.try_recv() {
            if let Msg::Note(_, note) = env.msg {
                said.push(note);
            }
        }
        assert_eq!(said, ["fast engine · subs as .srt"]);
        let files = notes(&dir);
        let sub = files.iter().find(|f| f.ends_with(".srt"));
        assert!(sub.is_some(), "the subtitle came along with the video: {files:?}");
        let sub = dir.join(sub.unwrap());
        // A real transcript, not an empty stub the engine wrote before giving up.
        assert!(
            std::fs::read_to_string(&sub).unwrap().contains("-->"),
            "{sub:?} has no cue timings"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_retry_ignores_the_skip_list_but_a_normal_run_does_not() {
        let mut cfg = cfg_for_tests();
        cfg.archive = Some(std::path::PathBuf::from("seen.txt"));
        let dir = std::path::PathBuf::from("C:/out");
        cfg.dir = dir.clone();
        let args = download_args(&entry_at(1, None, false), &cfg, &dir.join("v.mp4"));
        let home = args.windows(2).find(|w| w[0] == "-P" && w[1].starts_with("home:"));
        let temp = args.windows(2).find(|w| w[0] == "-P" && w[1].starts_with("temp:"));
        let out = args.windows(2).find(|w| w[0] == "-o").map(|w| w[1].clone());
        assert!(home.is_some(), "the folder must be a yt-dlp path: {args:?}");
        assert!(
            temp.is_some_and(|t| t[1].ends_with(".ytgrab-tmp")),
            "fragments belong beside the videos: {args:?}"
        );
        // `-o` carries the name only — an absolute `-o` makes yt-dlp ignore `-P temp:`.
        assert_eq!(out.as_deref(), Some("v.mp4"), "{args:?}");
        assert!(args.iter().any(|a| a == "--download-archive"), "{args:?}");
        let retry = download_args(&entry_at(1, None, true), &cfg, &dir.join("v.mp4"));
        assert!(!retry.iter().any(|a| a == "--download-archive"), "{retry:?}");
    }

    #[test]
    fn batches_stop_at_gaps_other_playlists_and_retries() {
        let q = Mutex::new(VecDeque::from(vec![
            entry_at(3, Some("P"), false),
            entry_at(4, Some("P"), false),
            entry_at(6, Some("P"), false), // gap: 5 missing
            entry_at(7, Some("P"), false),
        ]));
        let first = take_batch(&q);
        assert_eq!(first.iter().map(|e| e.pos).collect::<Vec<_>>(), vec![3, 4]);
        assert_eq!(q.lock().unwrap().len(), 2);

        // A retry must not ride along in someone else's process.
        let q = Mutex::new(VecDeque::from(vec![
            entry_at(1, Some("P"), false),
            entry_at(2, Some("P"), true),
        ]));
        assert_eq!(take_batch(&q).len(), 1);

        // Loose videos are never batched.
        let q = Mutex::new(VecDeque::from(vec![entry_at(0, None, false), entry_at(0, None, false)]));
        assert_eq!(take_batch(&q).len(), 1);
    }

    #[test]
    fn a_403_says_what_to_do_about_it() {
        let msg = with_hint("exit 1: unable to download video data: HTTP Error 403: Forbidden");
        assert!(msg.contains("cookies"), "{msg}");
        // Everything else is left exactly as yt-dlp said it.
        let plain = "exit 1: Private video. Sign in if you've been granted access";
        assert_eq!(with_hint(plain), plain);
        // No double hinting when a message already mentions the cure.
        let once = with_hint("403, try cookies");
        assert_eq!(once, "403, try cookies");
    }
}
