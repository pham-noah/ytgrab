//! Finds, installs and updates the external programs ytgrab drives:
//! yt-dlp (downloads), ffmpeg (merging / conversion) and Deno (JS runtime yt-dlp
//! needs for full YouTube support).
//!
//! Managed copies live in `<data dir>/ytgrab/bin` and are preferred over anything
//! on the PATH, so an update never depends on a system package. Everything we download is
//! checked against the hash its publisher ships, and run once afterwards to prove it works.

use std::env::consts::{ARCH, OS};
use std::fs;
use std::io::{self, Cursor, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use sha2::{Digest, Sha256};

use crate::logfile;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tool {
    YtDlp,
    Ffmpeg,
    Deno,
}

impl Tool {
    pub const ALL: [Tool; 3] = [Tool::YtDlp, Tool::Ffmpeg, Tool::Deno];

    pub fn label(self) -> &'static str {
        match self {
            Tool::YtDlp => "yt-dlp",
            Tool::Ffmpeg => "ffmpeg",
            Tool::Deno => "Deno",
        }
    }

    pub fn purpose(self) -> &'static str {
        match self {
            Tool::YtDlp => "Does the actual downloading",
            Tool::Ffmpeg => "Merges video + audio, converts to MP3, embeds covers",
            Tool::Deno => "JavaScript runtime YouTube extraction now relies on",
        }
    }

    /// yt-dlp and ffmpeg are required; Deno is strongly recommended.
    pub fn required(self) -> bool {
        self != Tool::Deno
    }

    fn exe(self) -> String {
        let base = match self {
            Tool::YtDlp => "yt-dlp",
            Tool::Ffmpeg => "ffmpeg",
            Tool::Deno => "deno",
        };
        if cfg!(windows) {
            format!("{base}.exe")
        } else {
            base.to_string()
        }
    }

    /// Argument that makes the tool print its version and exit.
    fn version_flag(self) -> &'static str {
        if self == Tool::Ffmpeg {
            "-version"
        } else {
            "--version"
        }
    }
}

pub fn data_dir() -> PathBuf {
    dirs::data_dir().unwrap_or_else(|| PathBuf::from(".")).join("ytgrab")
}

pub fn bin_dir() -> PathBuf {
    data_dir().join("bin")
}

pub fn cache_dir() -> PathBuf {
    dirs::cache_dir().unwrap_or_else(|| PathBuf::from(".")).join("ytgrab")
}

// ─────────────────────────── update check ───────────────────────────

const YTDLP_LATEST: &str = "https://api.github.com/repos/yt-dlp/yt-dlp/releases/latest";
/// How long a positive or negative check is trusted before asking GitHub again.
const CHECK_EVERY: Duration = Duration::from_secs(24 * 60 * 60);

fn stamp_path() -> PathBuf {
    data_dir().join("ytdlp-checked")
}

/// Version of the yt-dlp we would actually run, as printed by `--version`.
pub fn installed_version() -> Option<String> {
    let exe = find(Tool::YtDlp)?;
    let out = Command::new(exe)
        .arg(Tool::YtDlp.version_flag())
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let v = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!v.is_empty()).then_some(v)
}

/// Newest published yt-dlp version, or None when the network is unavailable.
pub fn latest_version() -> Option<String> {
    let body = fetch_text(YTDLP_LATEST).ok()?;
    // Minimal parse: `"tag_name": "2026.11.18"` — no need to pull in a JSON dependency for it.
    let at = body.find("\"tag_name\"")?;
    let rest = &body[at + 10..];
    let open = rest.find('"')? + 1;
    let close = rest[open..].find('"')? + open;
    let tag = rest[open..close].trim();
    (!tag.is_empty()).then(|| tag.to_string())
}

fn checked_at() -> Option<u64> {
    std::fs::read_to_string(stamp_path())
        .ok()?
        .trim()
        .parse()
        .ok()
}

/// True when the last check is older than a day (or never happened).
pub fn check_due(now: u64) -> bool {
    checked_at().is_none_or(|t| now.saturating_sub(t) >= CHECK_EVERY.as_secs())
}

/// Remember the attempt either way: a failing network shouldn't retry on every launch.
fn mark_checked(now: u64) {
    let _ = std::fs::create_dir_all(data_dir());
    let _ = std::fs::write(stamp_path(), now.to_string());
}

/// A newer yt-dlp is available? Returns its version, and never blocks for long.
pub fn newer_ytdlp(now: u64) -> Option<String> {
    if !check_due(now) {
        return None;
    }
    let newer = match (installed_version(), latest_version()) {
        (Some(have), Some(want)) if version_newer(&want, &have) => Some(want),
        _ => None,
    };
    mark_checked(now);
    newer
}

/// Is `a` a later release than `b`? yt-dlp tags are date-based (`2026.11.18`), so a plain
/// component-wise numeric compare is enough; anything unparseable counts as "not newer".
pub fn version_newer(a: &str, b: &str) -> bool {
    fn parts(v: &str) -> Option<Vec<u64>> {
        v.split('.').map(|p| p.parse::<u64>().ok()).collect()
    }
    match (parts(a), parts(b)) {
        (Some(a), Some(b)) => a > b,
        _ => false,
    }
}

// ───────────────────────────── detection ─────────────────────────────

#[derive(Clone, Default, Debug)]
pub struct Found {
    pub ytdlp: Option<PathBuf>,
    pub ffmpeg: Option<PathBuf>,
    pub deno: Option<PathBuf>,
    /// The optional fast engine (github.com/fitzypopper/ytgrab-rs). Upstream publishes only a
    /// Linux tarball, so the Windows build is re-hosted on our own release and fetched on
    /// request by `install_fast`; presence is whatever sits in the bin folder or on PATH.
    pub grab: Option<PathBuf>,
}

impl Found {
    pub fn get(&self, t: Tool) -> Option<&PathBuf> {
        match t {
            Tool::YtDlp => self.ytdlp.as_ref(),
            Tool::Ffmpeg => self.ffmpeg.as_ref(),
            Tool::Deno => self.deno.as_ref(),
        }
    }

    pub fn missing(&self) -> Vec<Tool> {
        Tool::ALL.into_iter().filter(|t| self.get(*t).is_none()).collect()
    }

    /// Everything needed to download and merge.
    pub fn ready(&self) -> bool {
        self.ytdlp.is_some() && self.ffmpeg.is_some()
    }
}

fn find(tool: Tool) -> Option<PathBuf> {
    let exe = tool.exe();
    let managed = bin_dir().join(&exe);
    if managed.is_file() {
        return Some(managed);
    }
    // Homebrew installs aren't always on PATH for a GUI-launched app (macOS apps get a
    // minimal environment), so check its two prefixes before giving up.
    #[cfg(target_os = "macos")]
    for dir in ["/opt/homebrew/bin", "/usr/local/bin"] {
        let p = Path::new(dir).join(&exe);
        if p.is_file() {
            return Some(p);
        }
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).map(|d| d.join(&exe)).find(|p| p.is_file())
}

pub fn detect() -> Found {
    Found {
        ytdlp: find(Tool::YtDlp),
        ffmpeg: find(Tool::Ffmpeg),
        deno: find(Tool::Deno),
        grab: find_grab(),
    }
}

/// Look for the fast engine under both names it can carry, in our bin folder and on PATH.
pub(crate) fn find_grab() -> Option<PathBuf> {
    let exe = if cfg!(windows) { "ytgrab.exe" } else { "ytgrab" };
    let managed = bin_dir().join(exe);
    if managed.is_file() {
        return Some(managed);
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|d| d.join(exe))
        .find(|p| p.is_file())
        .filter(|p| p != &std::env::current_exe().unwrap_or_default())
}

// ───────────────────────────── running tools ─────────────────────────────

/// A `Command` for `program` (or plain `yt-dlp` when unknown) with our bin dir at the
/// front of PATH, so yt-dlp can find the managed ffmpeg and Deno, and no console flash
/// on Windows.
pub fn command(program: Option<&Path>) -> Command {
    let mut cmd = match program {
        Some(p) => Command::new(p),
        None => Command::new("yt-dlp"),
    };
    let mut dirs = vec![bin_dir()];
    if let Some(existing) = std::env::var_os("PATH") {
        dirs.extend(std::env::split_paths(&existing));
    }
    if let Ok(joined) = std::env::join_paths(dirs) {
        cmd.env("PATH", joined);
    }
    // yt-dlp is Python: with its output on a pipe it falls back to the console code page and
    // writes titles like "Acordeón" as cp1252 bytes. Anything that is not valid UTF-8 used to end
    // the read early -- a 182-video playlist came back as one video -- so ask for UTF-8 outright.
    cmd.env("PYTHONIOENCODING", "utf-8").env("PYTHONUTF8", "1");
    hide_window(&mut cmd);
    // Own process group, so cancelling can kill yt-dlp *and* the ffmpeg it spawned.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    cmd
}

#[cfg(windows)]
pub fn hide_window(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
}

#[cfg(not(windows))]
pub fn hide_window(_cmd: &mut Command) {}

/// `yt-dlp -U`: yt-dlp breaks whenever YouTube changes, so keep it fresh.
pub fn update_ytdlp(found: &Found) -> Result<String, String> {
    let out = command(found.ytdlp.as_deref())
        .arg("-U")
        .output()
        .map_err(|e| format!("Could not run yt-dlp: {e}"))?;
    let text = String::from_utf8_lossy(&out.stdout);
    let err = String::from_utf8_lossy(&out.stderr);
    let line = text
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .or_else(|| err.lines().rev().find(|l| !l.trim().is_empty()))
        .unwrap_or("Done.")
        .trim()
        .to_string();
    logfile::line(&format!("yt-dlp -U: {} ({line})", out.status));
    if out.status.success() {
        return Ok(line);
    }

    // A pip- or distro-installed yt-dlp can't update itself (pip exits 100). Instead of leaving
    // the user with a stale copy, drop a fresh managed build into our own bin dir — `find`
    // already prefers that one, so the next launch runs the new version.
    logfile::line("yt-dlp -U refused; installing a managed copy instead");
    let (tx, _rx) = std::sync::mpsc::channel();
    install(Tool::YtDlp, &move |p| {
        let _ = tx.send(p);
    })
    .map_err(|e| format!("{line} — managed install also failed: {e}"))?;
    let now = installed_version().unwrap_or_default();
    Ok(format!("updated to {now} (managed copy)"))
}

// ───────────────────────────── installing ─────────────────────────────

enum Pack {
    Raw,
    Zip,
    TarXz,
    Gz,
}

/// Where a tool's integrity hash comes from.
enum Sums {
    /// A file of `<hex>  <filename>` lines covering a whole release (yt-dlp, BtbN).
    Lines { url: String, file: String },
    /// A per-asset file. Deno's format differs by platform — `Hash : <hex>` on Windows,
    /// `<hex>  <name>` elsewhere — so take the hash and only cross-check a name if given.
    Any { url: String },
    /// The publisher offers nothing we can check against.
    None,
}

struct Src {
    url: String,
    pack: Pack,
    sums: Sums,
}

fn source(tool: Tool) -> Result<Src, String> {
    const YTDLP: &str = "https://github.com/yt-dlp/yt-dlp/releases/latest/download";
    const DENO: &str = "https://github.com/denoland/deno/releases/latest/download";
    let unsupported = || format!("No prebuilt {} for {OS}/{ARCH}", tool.label());

    // yt-dlp publishes one sums file covering every asset of the release.
    let ytdlp = |asset: &str| Src {
        url: format!("{YTDLP}/{asset}"),
        pack: Pack::Raw,
        sums: Sums::Lines {
            url: format!("{YTDLP}/SHA2-256SUMS"),
            file: asset.to_string(),
        },
    };
    // Deno publishes one file per asset.
    let deno = |asset: &str| Src {
        url: format!("{DENO}/{asset}"),
        pack: Pack::Zip,
        sums: Sums::Any { url: format!("{DENO}/{asset}.sha256sum") },
    };

    match (tool, OS, ARCH) {
        (Tool::YtDlp, "windows", _) => Ok(ytdlp("yt-dlp.exe")),
        (Tool::YtDlp, "macos", _) => Ok(ytdlp("yt-dlp_macos")),
        (Tool::YtDlp, "linux", "aarch64") => Ok(ytdlp("yt-dlp_linux_aarch64")),
        (Tool::YtDlp, "linux", _) => Ok(ytdlp("yt-dlp_linux")),

        (Tool::Deno, "windows", _) => Ok(deno("deno-x86_64-pc-windows-msvc.zip")),
        (Tool::Deno, "macos", "aarch64") => Ok(deno("deno-aarch64-apple-darwin.zip")),
        (Tool::Deno, "macos", _) => Ok(deno("deno-x86_64-apple-darwin.zip")),
        (Tool::Deno, "linux", "aarch64") => Ok(deno("deno-aarch64-unknown-linux-gnu.zip")),
        (Tool::Deno, "linux", "x86_64") => Ok(deno("deno-x86_64-unknown-linux-gnu.zip")),

        // LGPL builds: safe to redistribute alongside your own app.
        (Tool::Ffmpeg, "windows", "aarch64") => Ok(btbn("ffmpeg-master-latest-winarm64-lgpl.zip", Pack::Zip)),
        (Tool::Ffmpeg, "windows", _) => Ok(btbn("ffmpeg-master-latest-win64-lgpl.zip", Pack::Zip)),
        (Tool::Ffmpeg, "linux", "aarch64") => {
            Ok(btbn("ffmpeg-master-latest-linuxarm64-lgpl.tar.xz", Pack::TarXz))
        }
        (Tool::Ffmpeg, "linux", _) => Ok(btbn("ffmpeg-master-latest-linux64-lgpl.tar.xz", Pack::TarXz)),
        // BtbN has no macOS builds and evermeet.cx only ships an Intel binary (Rosetta on Apple
        // Silicon, which setup cannot assume). ffmpeg-static publishes native arm64/x64 static
        // builds but no hashes at all, so the download goes unverified here; `find` still
        // prefers a Homebrew install when there is one.
        (Tool::Ffmpeg, "macos", "aarch64") => Ok(Src {
            url: "https://github.com/eugeneware/ffmpeg-static/releases/latest/download/ffmpeg-darwin-arm64.gz".to_string(),
            pack: Pack::Gz,
            sums: Sums::None,
        }),
        (Tool::Ffmpeg, "macos", _) => Ok(Src {
            url: "https://github.com/eugeneware/ffmpeg-static/releases/latest/download/ffmpeg-darwin-x64.gz".to_string(),
            pack: Pack::Gz,
            sums: Sums::None,
        }),
        _ => Err(unsupported()),
    }
}

fn btbn(asset: &str, pack: Pack) -> Src {
    const FFMPEG: &str = "https://github.com/BtbN/FFmpeg-Builds/releases/latest/download";
    Src {
        url: format!("{FFMPEG}/{asset}"),
        pack,
        sums: Sums::Lines {
            url: format!("{FFMPEG}/checksums.sha256"),
            file: asset.to_string(),
        },
    }
}

fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(15))
        // Without a read timeout a stalled connection hangs setup forever.
        .timeout_read(Duration::from_secs(30))
        .timeout_write(Duration::from_secs(30))
        .build()
}

fn download(url: &str, progress: &dyn Fn(f32)) -> Result<Vec<u8>, String> {
    let resp = agent().get(url).call().map_err(|e| format!("download failed ({e})"))?;
    let total: Option<usize> = resp.header("Content-Length").and_then(|v| v.parse().ok());
    let mut reader = resp.into_reader();
    let mut buf = Vec::with_capacity(total.unwrap_or(1 << 20));
    let mut chunk = [0u8; 64 * 1024];
    loop {
        let n = reader.read(&mut chunk).map_err(|e| format!("download interrupted ({e})"))?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(t) = total {
            progress((buf.len() as f32 / t as f32).min(1.0));
        }
    }
    progress(1.0);
    Ok(buf)
}

fn fetch_text(url: &str) -> Result<String, String> {
    let resp = agent().get(url).call().map_err(|e| format!("could not fetch checksums ({e})"))?;
    let mut text = String::new();
    resp.into_reader()
        .take(1 << 20)
        .read_to_string(&mut text)
        .map_err(|e| format!("could not read checksums ({e})"))?;
    Ok(text)
}

fn hex(bytes: impl AsRef<[u8]>) -> String {
    bytes.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

fn is_sha256(t: &str) -> bool {
    t.len() == 64 && t.chars().all(|c| c.is_ascii_hexdigit())
}

/// `<hex>  <name>` (sha256sum output, which both yt-dlp and BtbN publish).
fn hash_for(text: &str, file: &str) -> Option<String> {
    text.lines().find_map(|l| {
        let mut it = l.split_whitespace();
        let hash = it.next()?;
        let name = it.next()?.trim_start_matches('*');
        (name == file && is_sha256(hash)).then(|| hash.to_ascii_lowercase())
    })
}

/// A file describing one asset. Deno writes `Hash : <hex>` on Windows and plain
/// `<hex>  <name>` on the other platforms.
fn any_hash(text: &str) -> Option<String> {
    text.lines().find_map(|l| {
        let token = l.split_whitespace().find(|t| is_sha256(t))?;
        match l.split_once(':') {
            // The BSD-style label form: the hash is the only value that matters.
            Some((key, _)) if key.trim().eq_ignore_ascii_case("hash") => Some(token.to_ascii_lowercase()),
            Some(_) => None,
            None => Some(token.to_ascii_lowercase()),
        }
    })
}

/// Check `bytes` against the hash the publisher advertises. A source that publishes nothing
/// usable is accepted with a log line rather than blocking setup.
fn verify(sums: &Sums, bytes: &[u8]) -> Result<(), String> {
    let expected = match sums {
        Sums::None => {
            logfile::line("install: publisher offers no checksum for this asset, skipping");
            return Ok(());
        }
        Sums::Lines { url, file } => {
            let text = fetch_text(url)?;
            hash_for(&text, file).ok_or_else(|| format!("no checksum listed for {file}"))?
        }
        Sums::Any { url } => {
            let text = fetch_text(url)?;
            any_hash(&text).ok_or("no sha256 in the checksum file")?
        }
    };
    let got = hex(Sha256::digest(bytes));
    if got == expected {
        Ok(())
    } else {
        Err(format!("checksum mismatch: expected {expected}, got {got}"))
    }
}

fn write_executable(dest: &Path, reader: &mut dyn Read) -> Result<(), String> {
    let dir = dest.parent().ok_or("bad destination")?;
    fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let tmp = dest.with_extension("part");
    {
        let mut f = fs::File::create(&tmp).map_err(|e| e.to_string())?;
        io::copy(reader, &mut f).map_err(|e| e.to_string())?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
    }
    // Replace atomically; on Windows a running exe can't be overwritten, so remove first.
    let _ = fs::remove_file(dest);
    fs::rename(&tmp, dest).map_err(|e| e.to_string())
}

fn from_zip(bytes: Vec<u8>, exe: &str, dest: &Path) -> Result<(), String> {
    let mut zip = zip::ZipArchive::new(Cursor::new(bytes)).map_err(|e| format!("bad archive ({e})"))?;
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i).map_err(|e| e.to_string())?;
        if entry.is_file() && Path::new(entry.name()).file_name().is_some_and(|n| n == exe) {
            return write_executable(dest, &mut entry);
        }
    }
    Err(format!("{exe} not found in archive"))
}

fn from_tar_xz(bytes: Vec<u8>, exe: &str, dest: &Path) -> Result<(), String> {
    let decoder = xz2::read::XzDecoder::new(Cursor::new(bytes));
    let mut archive = tar::Archive::new(decoder);
    for entry in archive.entries().map_err(|e| format!("bad archive ({e})"))? {
        let mut entry = entry.map_err(|e| e.to_string())?;
        let path = entry.path().map_err(|e| e.to_string())?.to_path_buf();
        if entry.header().entry_type().is_file() && path.file_name().is_some_and(|n| n == exe) {
            return write_executable(dest, &mut entry);
        }
    }
    Err(format!("{exe} not found in archive"))
}

fn from_gz(bytes: Vec<u8>, dest: &Path) -> Result<(), String> {
    let mut decoder = flate2::read::GzDecoder::new(Cursor::new(bytes));
    write_executable(dest, &mut decoder)
}

/// Run `--version` once. A binary that landed but can't execute is a failed install: on an
/// Apple Silicon Mac an Intel ffmpeg without Rosetta looks perfectly fine on disk.
fn smoke_test(tool: Tool, dest: &Path) -> Result<(), String> {
    let out = command(Some(dest))
        .arg(tool.version_flag())
        .output()
        .map_err(|e| format!("{} installed but will not run: {e}", tool.label()))?;
    let first = String::from_utf8_lossy(&out.stdout)
        .lines()
        .chain(String::from_utf8_lossy(&out.stderr).lines())
        .next()
        .unwrap_or("")
        .trim()
        .to_string();
    if !out.status.success() {
        let mut msg = format!("{} installed but exited with {}", tool.label(), out.status);
        if cfg!(target_os = "macos") && ARCH == "aarch64" && tool == Tool::Ffmpeg {
            msg.push_str(
                " (this is an Intel build: install Rosetta, or run `brew install ffmpeg` instead)",
            );
        }
        return Err(msg);
    }
    logfile::line(&format!("install: {} → {first}", tool.label()));
    Ok(())
}

/// Download one tool into the managed bin dir. `progress` gets 0.0..=1.0 while downloading.
pub fn install(tool: Tool, progress: &dyn Fn(f32)) -> Result<(), String> {
    let src = source(tool)?;
    let dest = bin_dir().join(tool.exe());
    logfile::line(&format!("install: {} from {}", tool.label(), src.url));
    let bytes = download(&src.url, progress)?;
    verify(&src.sums, &bytes)?;
    logfile::line(&format!("install: {} checksum ok", tool.label()));
    match src.pack {
        Pack::Raw => write_executable(&dest, &mut Cursor::new(bytes))?,
        Pack::Zip => from_zip(bytes, &tool.exe(), &dest)?,
        Pack::TarXz => from_tar_xz(bytes, &tool.exe(), &dest)?,
        Pack::Gz => from_gz(bytes, &dest)?,
    }
    smoke_test(tool, &dest)
}

// ───────────────────────────── the optional fast engine ─────────────────────────────

/// Where the re-hosted fast engine lives. A fixed tag, never `latest`: if a new app release
/// carried no such asset, a `latest/download` URL would quietly 404 and the button would fail
/// for no visible reason.
const FAST_TAG: &str = "https://github.com/pham-noah/ytgrab/releases/download/fast-engine";

/// The re-hosted asset for this platform. Both come from the same upstream tag: upstream publishes
/// a Linux tarball we open and re-upload as-is, and the Windows build beside it is compiled from the
/// same source with the two fixes that make Firefox cookies and mp3 work (see the engine note in
/// `fast_engine`). Names differ because one is a PE and one is an ELF with no extension.
fn fast_asset() -> &'static str {
    if cfg!(windows) {
        "ytgrab-fast-x64.exe"
    } else {
        "ytgrab-fast-x86_64"
    }
}

/// Upstream commit the re-hosted binary was built from (fitzypopper/ytgrab-rs, MIT), plus our two
/// patches. Shown in the log and the README so the provenance is checkable rather than assumed.
pub const FAST_VERSION: &str = "0.2.2";

/// True where a binary is actually published: upstream has no Windows or macOS build, and this
/// machine can only cross-check what it built itself.
pub fn fast_available() -> bool {
    cfg!(all(windows, target_arch = "x86_64")) || cfg!(all(target_os = "linux", target_arch = "x86_64"))
}

/// The `ytgrab.exe` name the engine has to carry to be found — the same file `find_grab` looks
/// for, in the same folder the managed yt-dlp lives in.
fn fast_exe() -> &'static str {
    if cfg!(windows) {
        "ytgrab.exe"
    } else {
        "ytgrab"
    }
}

fn fast_src() -> Result<Src, String> {
    if !fast_available() {
        return Err(format!("No prebuilt fast engine for {OS}/{ARCH}"));
    }
    Ok(Src {
        url: format!("{FAST_TAG}/{}", fast_asset()),
        pack: Pack::Raw,
        sums: Sums::Lines {
            url: format!("{FAST_TAG}/SHA256SUMS"),
            file: fast_asset().to_string(),
        },
    })
}

/// Fetch the fast engine into the managed bin folder. Same gate as every other tool: the bytes
/// are checked against the published sha256 before anything is written, and the binary has to
/// answer `--version` afterwards — a file that lands but cannot run is a failed install.
pub fn install_fast(progress: &dyn Fn(f32)) -> Result<(), String> {
    let src = fast_src()?;
    let dest = bin_dir().join(fast_exe());
    logfile::line(&format!("install: fast engine {FAST_VERSION} from {}", src.url));
    let bytes = download(&src.url, progress)?;
    verify(&src.sums, &bytes)?;
    logfile::line("install: fast engine checksum ok");
    write_executable(&dest, &mut Cursor::new(bytes)).map_err(|e| {
        // Windows will not let a running binary be replaced, and the engine *is* running while a
        // fast download is in flight — so say what to do instead of "os error 5".
        if e.contains("os error 5") {
            format!("the engine is in use — stop the running download and try again ({e})")
        } else {
            e
        }
    })?;
    let out = command(Some(&dest))
        .arg("--version")
        .output()
        .map_err(|e| format!("fast engine installed but will not run: {e}"))?;
    let first = String::from_utf8_lossy(&out.stdout)
        .lines()
        .chain(String::from_utf8_lossy(&out.stderr).lines())
        .next()
        .unwrap_or("")
        .trim()
        .to_string();
    if !out.status.success() {
        return Err(format!("fast engine installed but exited with {}", out.status));
    }
    logfile::line(&format!("install: fast engine → {first}"));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // Real lines from each publisher, so a change in their format shows up as a failed test
    // rather than as a mysterious "no checksum listed" during setup.
    const YTDLP_SUMS: &str = "\
e51e69e89489f199530f13d32a4342da3ddb2cf34842f364603a066db05afbf3  yt-dlp
f5389d3698ecde4ef06f4e6b1ce0294fe9ac1396228c8990b8d3416d6d177a7d  yt-dlp.exe
";
    const BTBN_SUMS: &str = "\
16a0f36f19ea43d44020123410ad1afccad00bc22c3e26959f78a9572ae12f13  ffmpeg-master-latest-win64-gpl-shared.zip
53d3d48398bc21198b3b18f24dccd2a0dcec6da73164f524e5cd073a2c02e311  ffmpeg-master-latest-win64-lgpl.zip
";
    const DENO_WINDOWS: &str = "\r\nAlgorithm : SHA256\r\nHash      : CBA84B26E0DF5AE7F74FC66B86A95B866872A86292EBD84FA1E959927EDD93BF\r\nPath      : C:\\a\\deno\\deno\\target\\release\\deno-x86_64-pc-windows-msvc.zip\r\n";
    const DENO_UNIX: &str =
        "9f0bf660393da2eaff044cdc7444cb08c73f235849b61d224d825a194ce7c98e  deno-aarch64-apple-darwin.zip\n";

    #[test]
    fn picks_the_matching_asset_out_of_a_release_sums_file() {
        assert_eq!(
            hash_for(YTDLP_SUMS, "yt-dlp.exe").as_deref(),
            Some("f5389d3698ecde4ef06f4e6b1ce0294fe9ac1396228c8990b8d3416d6d177a7d")
        );
        assert_eq!(
            hash_for(BTBN_SUMS, "ffmpeg-master-latest-win64-lgpl.zip").as_deref(),
            Some("53d3d48398bc21198b3b18f24dccd2a0dcec6da73164f524e5cd073a2c02e311")
        );
        // A release that has the asset but no sums line must fail rather than pass.
        assert_eq!(hash_for(BTBN_SUMS, "ffmpeg-master-latest-macos-arm64-lgpl.zip"), None);
    }

    #[test]
    fn reads_deno_sums_in_both_formats() {
        assert_eq!(
            any_hash(DENO_WINDOWS).as_deref(),
            Some("cba84b26e0df5ae7f74fc66b86a95b866872a86292ebd84fa1e959927edd93bf")
        );
        assert_eq!(
            any_hash(DENO_UNIX).as_deref(),
            Some("9f0bf660393da2eaff044cdc7444cb08c73f235849b61d224d825a194ce7c98e")
        );
        assert_eq!(any_hash("Not Found"), None);
    }

    #[test]
    fn every_supported_platform_has_a_source_and_a_binary_name() {
        // Guards the match in `source`: a typo'd arm in there is only found on that platform.
        let suffix = if cfg!(windows) { ".exe" } else { "" };
        assert_eq!(Tool::YtDlp.exe(), format!("yt-dlp{suffix}"));
        assert_eq!(Tool::Ffmpeg.exe(), format!("ffmpeg{suffix}"));
        assert_eq!(Tool::Deno.exe(), format!("deno{suffix}"));
        assert_eq!(Tool::Ffmpeg.version_flag(), "-version");
        assert_eq!(Tool::YtDlp.version_flag(), "--version");
        for t in Tool::ALL {
            let src = source(t).expect("this platform is supported");
            assert!(src.url.starts_with("https://"), "{} over plain http", t.label());
        }
    }

    /// Network: the fast engine's real URL, hash and smoke test, into the real bin folder. Run
    /// with `cargo test -- --ignored fast_engine`, never in CI — it moves 12 MB and replaces the
    /// engine any hand-installed copy would occupy.
    #[test]
    #[ignore = "downloads 12 MB from the fast-engine release"]
    fn the_fast_engine_downloads_verifies_and_runs() {
        if !fast_available() {
            return;
        }
        install_fast(&|_| {}).expect("install");
        assert!(find_grab().is_some(), "find_grab must see what install_fast wrote");
    }

    #[test]
    fn the_fast_engine_is_pinned_https_and_checksummed() {
        if !fast_available() {
            return; // nothing is published for this platform
        }
        let src = fast_src().expect("this platform has a fast engine");
        assert_eq!(src.url, format!("{FAST_TAG}/{}", fast_asset()));
        assert!(src.url.starts_with("https://"), "over plain http: {}", src.url);
        // A `latest` URL would break the day a release ships without the asset.
        assert!(!src.url.contains("/latest"), "a pinned tag, not latest: {}", src.url);
        match src.sums {
            Sums::Lines { url, file } => {
                assert!(url.ends_with("/SHA256SUMS"), "{url}");
                assert_eq!(file, fast_asset());
            }
            _ => panic!("the fast engine must carry a checksum"),
        }
        // `find_grab` only looks for this name, in the bin folder install writes to — and the
        // name differs by platform, so a hardcoded "ytgrab.exe" fails the Linux job.
        let exe = if cfg!(windows) { "ytgrab.exe" } else { "ytgrab" };
        assert_eq!(fast_exe(), exe);
        // The two published builds are not the same kind of file, so they cannot share a name.
        let asset = if cfg!(windows) {
            "ytgrab-fast-x64.exe"
        } else {
            "ytgrab-fast-x86_64"
        };
        assert_eq!(fast_asset(), asset);
    }

    #[test]
    fn version_compare_handles_dates_and_junk() {
        assert!(version_newer("2026.11.18", "2026.11.17"));
        assert!(version_newer("2026.12.01", "2026.11.30"));
        assert!(version_newer("2027.01.01", "2026.12.31"));
        assert!(!version_newer("2026.11.17", "2026.11.18"));
        assert!(!version_newer("2026.11.18", "2026.11.18"));
        // nightlies and odd tags must not nag
        assert!(!version_newer("nightly", "2026.11.18"));
        assert!(!version_newer("2026.11.18", "garbage"));
    }
}
