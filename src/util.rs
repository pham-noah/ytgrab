//! Small pure helpers, kept free of GPUI so they can be unit-tested on their own.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

pub fn looks_like_url(s: &str) -> bool {
    let s = s.trim();
    s.starts_with("http://") || s.starts_with("https://")
}

pub fn is_youtube(s: &str) -> bool {
    looks_like_url(s) && (s.contains("youtube.com/") || s.contains("youtu.be/"))
}

/// Every http(s) link in `text`, in order, without duplicates. Links can be separated by
/// spaces, tabs, newlines or commas, so a pasted list "just works".
pub fn split_urls(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for tok in text.split(|c: char| c.is_whitespace() || c == ',') {
        let tok = tok.trim();
        if looks_like_url(tok) && !out.iter().any(|u| u == tok) {
            out.push(tok.to_string());
        }
    }
    out
}

/// True when the text is made of links and nothing else.
pub fn only_urls(text: &str) -> bool {
    let mut any = false;
    for tok in text.split(|c: char| c.is_whitespace() || c == ',').filter(|t| !t.is_empty()) {
        if !looks_like_url(tok) {
            return false;
        }
        any = true;
    }
    any
}

/// Links found inside a file's text. A `.url` shortcut, a `.desktop` entry and a macOS
/// `.webloc` all hide the link behind a key or a tag, so the value after `URL=` is taken first
/// and the leftovers are scanned as ordinary text.
pub fn links_in_file_text(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in text.lines() {
        let upper = line.to_ascii_uppercase();
        let rest = match upper.find("URL=") {
            Some(i) => &line[i + 4..],
            None => line,
        };
        let cleaned = rest.replace(['<', '>', '"', '\''], " ");
        for u in split_urls(&cleaned) {
            if !out.contains(&u) {
                out.push(u);
            }
        }
    }
    out
}

/// Links carried by dropped files: a `.txt` list of links, a browser's `.url`/`.webloc`
/// shortcut, or a file whose own name is the link. Anything bigger than a text file is skipped
/// rather than read into memory.
pub fn links_from_paths(paths: &[PathBuf]) -> Vec<String> {
    const MAX_BYTES: u64 = 1 << 20;
    let mut out: Vec<String> = Vec::new();
    for p in paths {
        let small = std::fs::metadata(p).map(|m| m.len() <= MAX_BYTES).unwrap_or(false);
        let mut found = if small {
            std::fs::read_to_string(p)
                .map(|t| links_in_file_text(&t))
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        if found.is_empty() {
            found = split_urls(&p.to_string_lossy());
        }
        for u in found {
            if !out.contains(&u) {
                out.push(u);
            }
        }
    }
    out
}

/// Make a string safe to use as a single folder name on every OS.
pub fn sanitize(s: &str) -> String {
    let cleaned: String = s
        .chars()
        .map(|c| if "/\\:*?\"<>|".contains(c) || c.is_control() { '_' } else { c })
        .collect();
    let cleaned = cleaned.trim().trim_end_matches('.').to_string();
    if cleaned.is_empty() {
        "playlist".into()
    } else {
        cleaned
    }
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Byte offset of the start of the word before `offset`.
pub fn prev_word(s: &str, offset: usize) -> usize {
    let end = offset.min(s.len());
    let chars: Vec<(usize, char)> = s[..end].char_indices().collect();
    let mut i = chars.len();
    while i > 0 && !is_word(chars[i - 1].1) {
        i -= 1;
    }
    while i > 0 && is_word(chars[i - 1].1) {
        i -= 1;
    }
    if i == chars.len() {
        end
    } else {
        chars[i].0
    }
}

/// Byte offset of the end of the word after `offset`.
pub fn next_word(s: &str, offset: usize) -> usize {
    let start = offset.min(s.len());
    let mut end = start;
    let mut in_word = false;
    for (i, c) in s[start..].char_indices() {
        if is_word(c) {
            in_word = true;
        } else if in_word {
            return start + i;
        }
        end = start + i + c.len_utf8();
    }
    end
}

/// Seconds behind a `1:02:03` / `3:33` duration string, for decisions that hinge on length.
pub fn duration_secs(text: &str) -> u32 {
    text.trim()
        .split(':')
        .filter_map(|p| p.trim().parse::<u32>().ok())
        .fold(0u32, |acc, part| acc.saturating_mul(60).saturating_add(part))
}

/// Ease `current` toward `target`, `dt` seconds at a time, with time constant `tau` seconds:
/// ~63% of the remaining gap closes per `tau`, ~95% per `3 * tau`. Frame-rate independent, so
/// a 144 Hz window animates in the same wall-clock time as a 60 Hz one. Lands exactly on the
/// target once it is within a thousandth, which is what lets the caller stop asking for frames.
pub fn smooth(current: f32, target: f32, tau: f32, dt: f32) -> f32 {
    if tau <= 0.0 {
        return target;
    }
    let next = current + (target - current) * (1.0 - (-dt / tau).exp());
    if (target - next).abs() < 0.001 {
        target
    } else {
        next
    }
}

pub fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Days since 1970-01-01 → (year, month, day). Howard Hinnant's algorithm.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn utc_parts(secs: u64) -> (i64, u32, u32, u32, u32) {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let (y, m, d) = civil_from_days(days);
    (y, m, d, (rem / 3600) as u32, ((rem % 3600) / 60) as u32)
}

/// (year, month, day, hour, minute) in the machine's own timezone.
#[cfg(unix)]
fn local_parts(secs: u64) -> (i64, u32, u32, u32, u32) {
    let t = secs as libc::time_t;
    // SAFETY: `localtime_r` writes into `tm`, which we own and which nothing else sees.
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&t, &mut tm).is_null() {
            return utc_parts(secs);
        }
        (tm.tm_year as i64 + 1900, (tm.tm_mon + 1) as u32, tm.tm_mday as u32, tm.tm_hour as u32, tm.tm_min as u32)
    }
}

/// (year, month, day, hour, minute) in the machine's own timezone, daylight saving included.
#[cfg(windows)]
fn local_parts(secs: u64) -> (i64, u32, u32, u32, u32) {
    use windows_sys::Win32::Foundation::{FILETIME, SYSTEMTIME};
    use windows_sys::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};

    const UNIX_EPOCH_FILETIME: u64 = 116_444_736_000_000_000; // 100ns ticks from 1601 to 1970
    let ticks = secs.saturating_mul(10_000_000).saturating_add(UNIX_EPOCH_FILETIME);
    let ft = FILETIME { dwLowDateTime: ticks as u32, dwHighDateTime: (ticks >> 32) as u32 };

    // SAFETY: both SYSTEMTIMEs are ours; a null timezone means "the current one".
    unsafe {
        let mut utc: SYSTEMTIME = std::mem::zeroed();
        let mut local: SYSTEMTIME = std::mem::zeroed();
        if FileTimeToSystemTime(&ft, &mut utc) == 0
            || SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc, &mut local) == 0
        {
            return utc_parts(secs);
        }
        (
            local.wYear as i64,
            local.wMonth as u32,
            local.wDay as u32,
            local.wHour as u32,
            local.wMinute as u32,
        )
    }
}

/// "2026-11-21 14:05", rendered in whatever zone the caller asks for. Kept private: the
/// only two callers are `format_local` here and the tests that pin the calendar maths.
fn format_at(secs: u64, local: bool) -> String {
    let (y, m, d, h, min) = if local { local_parts(secs) } else { utc_parts(secs) };
    format!("{y:04}-{m:02}-{d:02} {h:02}:{min:02}")
}

/// "2026-11-21 16:05" in local time: what History and the log show, since that is what the
/// file explorer next to them shows.
pub fn format_local(secs: u64) -> String {
    format_at(secs, true)
}

// ───────────────────────────── revealing files ─────────────────────────────

/// The program and its arguments that make the system file manager point at `path`:
/// `select` asks for the file inside its folder to be highlighted, otherwise the path is
/// opened as a folder. Split out from `reveal` so the quoting can be tested. Windows goes
/// through `explorer_cmdline` instead, since Explorer re-parses its own command line.
#[cfg_attr(windows, allow(dead_code))]
pub fn reveal_args(path: &Path, select: bool) -> (&'static str, Vec<OsString>) {
    if cfg!(target_os = "windows") {
        // `explorer /select,PATH` must arrive as one argument; a separate `/select` is parsed
        // as a switch plus a path and Explorer opens Documents instead.
        let mut arg = OsString::new();
        if select {
            arg.push("/select,");
        }
        arg.push(path.as_os_str());
        ("explorer.exe", vec![arg])
    } else if cfg!(target_os = "macos") {
        if select {
            ("open", vec![OsString::from("-R"), path.as_os_str().to_os_string()])
        } else {
            ("open", vec![path.as_os_str().to_os_string()])
        }
    } else {
        // xdg-open has no "select": show the folder that holds the file.
        let dir = if select { path.parent().unwrap_or(path) } else { path };
        ("xdg-open", vec![dir.as_os_str().to_os_string()])
    }
}

/// The command line Explorer needs on Windows. It parses its own arguments, so the quotes must
/// be in the string: an argument Rust quotes as `"/select,C:\My Videos\T.mp4"` is not understood,
/// and Explorer quietly opens Documents instead of the file's folder.
#[cfg(windows)]
pub fn explorer_cmdline(path: &Path, select: bool) -> String {
    if select {
        format!("/select,\"{}\"", path.display())
    } else {
        format!("\"{}\"", path.display())
    }
}

/// "4m ago" / "3h ago" / "2d ago" for a unix timestamp, for rows that hold a time and no date.
pub fn ago(then: u64) -> String {
    let d = now_secs().saturating_sub(then);
    if d < 60 {
        "just now".into()
    } else if d < 3600 {
        format!("{}m ago", d / 60)
    } else if d < 86_400 {
        format!("{}h ago", d / 3600)
    } else {
        format!("{}d ago", d / 86_400)
    }
}

/// Play a file with whatever Windows (or the desktop) has registered for it. Distinct from
/// `reveal`, which shows the file in its folder.
pub fn open_file(path: &Path) {
    if !path.exists() {
        return;
    }
    #[cfg(windows)]
    let mut cmd = {
        use std::os::windows::process::CommandExt;
        let mut cmd = Command::new("explorer.exe");
        cmd.raw_arg(format!("\"{}\"", path.display()));
        cmd
    };
    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut cmd = Command::new("open");
        cmd.arg(path);
        cmd
    };
    #[cfg(all(not(windows), not(target_os = "macos")))]
    let mut cmd = {
        let mut cmd = Command::new("xdg-open");
        cmd.arg(path);
        cmd
    };
    hide_window(&mut cmd);
    let _ = cmd.spawn();
}

/// Open a link in the user's browser. Same three programs `open_file` uses; Windows'
/// `explorer.exe` hands a URL to the default browser.
pub fn open_url(url: &str) {
    if !looks_like_url(url) {
        return;
    }
    #[cfg(windows)]
    let mut cmd = {
        use std::os::windows::process::CommandExt;
        let mut cmd = Command::new("explorer.exe");
        cmd.raw_arg(format!("\"{url}\""));
        cmd
    };
    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut cmd = Command::new("open");
        cmd.arg(url);
        cmd
    };
    #[cfg(all(not(windows), not(target_os = "macos")))]
    let mut cmd = {
        let mut cmd = Command::new("xdg-open");
        cmd.arg(url);
        cmd
    };
    hide_window(&mut cmd);
    let _ = cmd.spawn();
}

/// Show `path` in the file manager without waiting for it. A file appears selected in its
/// folder; a folder just opens. When the path is gone — the file was renamed or deleted —
/// the nearest folder that still exists is opened instead of nothing happening.
pub fn reveal(path: &Path) {
    let (target, select) = if path.is_dir() {
        (path.to_path_buf(), false)
    } else if path.is_file() {
        (path.to_path_buf(), true)
    } else {
        match path.ancestors().skip(1).find(|p| p.is_dir()) {
            Some(dir) => (dir.to_path_buf(), false),
            None => return,
        }
    };
    #[cfg(windows)]
    let mut cmd = {
        use std::os::windows::process::CommandExt;
        let mut cmd = Command::new("explorer.exe");
        cmd.raw_arg(explorer_cmdline(&target, select));
        cmd
    };
    #[cfg(not(windows))]
    let mut cmd = {
        let (program, args) = reveal_args(&target, select);
        let mut cmd = Command::new(program);
        cmd.args(args);
        cmd
    };
    hide_window(&mut cmd);
    // Detached: the file manager should outlive the click, and a failure is not worth a dialog.
    let _ = cmd.spawn();
}

/// `CREATE_NO_WINDOW` on Windows, so revealing a file never flashes a console.
fn hide_window(cmd: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    let _ = cmd;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_links_from_any_separator() {
        let t = "https://youtu.be/a  https://youtu.be/b\nhttps://youtu.be/a,https://youtu.be/c";
        assert_eq!(
            split_urls(t),
            vec!["https://youtu.be/a", "https://youtu.be/b", "https://youtu.be/c"]
        );
        assert!(split_urls("hello world").is_empty());
    }

    #[test]
    fn only_urls_rejects_mixed_text() {
        assert!(only_urls("https://youtu.be/a https://youtu.be/b"));
        assert!(!only_urls("watch this https://youtu.be/a"));
        assert!(!only_urls("   "));
    }

    #[test]
    fn youtube_detection() {
        assert!(is_youtube("https://www.youtube.com/watch?v=x"));
        assert!(is_youtube("https://youtu.be/x"));
        assert!(!is_youtube("https://example.com/watch"));
        assert!(!is_youtube("youtube.com/watch"));
    }

    #[test]
    fn a_browsers_dropped_shortcut_yields_its_link() {
        // What Chrome and Edge leave behind when you drag a link into a window.
        let url_file = "[InternetShortcut]\r\nURL=https://www.youtube.com/playlist?list=PL1\r\n";
        assert_eq!(
            links_in_file_text(url_file),
            vec!["https://www.youtube.com/playlist?list=PL1"]
        );
        // A macOS .webloc.
        let webloc = "<plist><dict><key>URL</key><string>https://youtu.be/abc</string></dict></plist>";
        assert_eq!(links_in_file_text(webloc), vec!["https://youtu.be/abc"]);
        // A .desktop entry.
        let desktop = "[Desktop Entry]\nType=Link\nURL=https://youtu.be/xyz\nName=x\n";
        assert_eq!(links_in_file_text(desktop), vec!["https://youtu.be/xyz"]);
    }

    #[test]
    fn a_dropped_text_file_yields_every_link_once() {
        let list = "https://youtu.be/a\nhttps://youtu.be/b\n\nhttps://youtu.be/a\nnot a link\n";
        assert_eq!(
            links_in_file_text(list),
            vec!["https://youtu.be/a", "https://youtu.be/b"]
        );
        assert!(links_in_file_text("nothing here").is_empty());
    }

    #[test]
    fn dropped_files_are_read_for_links_and_binaries_are_left_alone() {
        let dir = std::env::temp_dir().join("ytgrab-drop-test");
        let _ = std::fs::create_dir_all(&dir);
        let list = dir.join("links.txt");
        std::fs::write(&list, "https://youtu.be/a\nhttps://youtu.be/b\n").unwrap();
        assert_eq!(
            links_from_paths(&[list.clone()]),
            vec!["https://youtu.be/a", "https://youtu.be/b"]
        );
        let nothing = dir.join("notes.md");
        std::fs::write(&nothing, "# notes\n").unwrap();
        assert!(links_from_paths(&[nothing.clone()]).is_empty());
        assert!(links_from_paths(&[dir.join("missing.txt")]).is_empty());
        let _ = std::fs::remove_file(&list);
        let _ = std::fs::remove_file(&nothing);
    }

    #[test]
    fn sanitize_folder_names() {
        assert_eq!(sanitize("A/B: C?"), "A_B_ C_");
        assert_eq!(sanitize("..."), "playlist");
        assert_eq!(sanitize("  Mix.  "), "Mix");
    }

    #[test]
    fn word_boundaries() {
        let s = "watch?v=abc&list=xyz";
        assert_eq!(prev_word(s, s.len()), 17);
        assert_eq!(prev_word(s, 17), 12);
        assert_eq!(prev_word(s, 0), 0);
        assert_eq!(next_word(s, 0), 5);
        assert_eq!(next_word(s, 5), 7);
        assert_eq!(next_word(s, 7), 11);
        assert_eq!(next_word(s, s.len()), s.len());
        assert_eq!(prev_word("héllo wörld", "héllo wörld".len()), "héllo ".len());
    }

    #[test]
    fn smooth_converges_and_never_overshoots() {
        // Chases without overshooting, and gets closer every step.
        let mut v = 0.0f32;
        for _ in 0..10 {
            let next = smooth(v, 1.0, 0.12, 1.0 / 60.0);
            assert!(next >= v && next <= 1.0);
            v = next;
        }
        assert!(v > 0.5, "after 10 frames at 60 Hz we should be well along, got {v}");
        // Enough frames park exactly on the target.
        for _ in 0..600 {
            v = smooth(v, 1.0, 0.12, 1.0 / 60.0);
        }
        assert_eq!(v, 1.0);
        // Frame-rate independence: 60 tiny steps and 240 tiny steps cover the same distance.
        let slow = (0..60).fold(0.0f32, |v, _| smooth(v, 1.0, 0.12, 1.0 / 60.0));
        let fast = (0..240).fold(0.0f32, |v, _| smooth(v, 1.0, 0.12, 1.0 / 240.0));
        assert!((slow - fast).abs() < 0.001, "{slow} vs {fast}");
        // tau 0 means "no animation".
        assert_eq!(smooth(0.0, 1.0, 0.0, 0.016), 1.0);
    }

    #[test]
    fn utc_formatting() {
        assert_eq!(format_at(0, false), "1970-01-01 00:00");
        assert_eq!(format_at(1_700_000_000, false), "2023-11-14 22:13");
        assert_eq!(format_at(1_709_164_800, false), "2024-02-29 00:00"); // leap day
    }

    #[test]
    fn local_time_is_a_whole_number_of_minutes_off_utc() {
        let secs = 1_700_000_000u64;
        let (uy, um, ud, uh, umin) = utc_parts(secs);
        let (ly, lm, ld, lh, lmin) = local_parts(secs);
        let utc = ((((uy) * 12 + um as i64) * 31 + ud as i64) * 24 + uh as i64) * 60
            + umin as i64;
        let local = ((((ly) * 12 + lm as i64) * 31 + ld as i64) * 24 + lh as i64) * 60
            + lmin as i64;
        let diff = (local - utc).abs();
        // Any real timezone is within 14 hours, and daylight saving shifts by whole minutes.
        assert!(diff <= 14 * 60, "local {local} vs utc {utc}");
        assert_eq!(format_local(secs).len(), format_at(secs, false).len());
    }

    /// The whole point of the arguments: Explorer wants `/select,PATH` as ONE argument, and a
    /// path with a space or a comma in it must not be split or re-quoted.
    #[test]
    fn a_file_is_selected_in_its_folder() {
        let file = Path::new(r"C:\Users\Noah\My Videos\A Title, part 1.mp4");
        let (program, args) = reveal_args(file, true);
        assert_eq!(args.len(), 1, "{program} takes exactly one argument for select");
        if cfg!(windows) {
            assert_eq!(program, "explorer.exe");
            assert_eq!(
                args[0].to_string_lossy(),
                r"/select,C:\Users\Noah\My Videos\A Title, part 1.mp4"
            );
        } else if cfg!(target_os = "macos") {
            assert_eq!(program, "open");
            assert_eq!(args[0].to_string_lossy(), "-R");
            assert_eq!(args[1], file.as_os_str());
        }
    }

    /// A folder is passed through untouched: opening `Downloads` must not select `Users`.
    #[test]
    fn a_folder_is_opened_rather_than_selected() {
        let dir = Path::new("Downloads");
        let (program, args) = reveal_args(dir, false);
        assert_eq!(args.len(), 1);
        assert_eq!(args[0], dir.as_os_str());
        assert!(!args[0].to_string_lossy().contains("/select"), "{program}");
    }

    /// Explorer gets one pre-quoted string, so a title with a space or a comma survives the
    /// trip: `/select,"C:\v\A Title, part 1.mp4"`.
    #[cfg(windows)]
    #[test]
    fn explorer_gets_one_pre_quoted_argument() {
        let file = Path::new(r"C:\v\A Title, part 1.mp4");
        assert_eq!(explorer_cmdline(file, true), r#"/select,"C:\v\A Title, part 1.mp4""#);
        assert_eq!(explorer_cmdline(Path::new(r"C:\v"), false), r#""C:\v""#);
    }

    /// On Linux the file's folder is what gets opened, since `xdg-open` cannot highlight a file.
    #[test]
    fn the_folder_is_the_fallback_target() {
        let file = Path::new("videos/Title.mp4");
        let (_, args) = reveal_args(file, true);
        let shown = args[0].to_string_lossy().into_owned();
        assert!(shown.ends_with("Title.mp4") || shown.ends_with("videos"), "{shown}");
    }
}
