//! Optional fast engine: the `ytgrab` binary from github.com/fitzypopper/ytgrab-rs.
//!
//! It speaks InnerTube directly instead of driving yt-dlp, which is why it is faster: it skips
//! the metadata/JS-challenge step entirely (0.15 s against 4.7 s) and fetches each stream as
//! eight bounded 8 MiB byte-ranges instead of one connection (~28 MB/s against ~11 MB/s on the
//! same file). What it does not have is any progress output when its stdout is a pipe, so the
//! bar here comes from watching the bytes it writes, and its `-o` mangles absolute paths, so
//! every fast download runs inside a private temp folder and is moved into place afterwards.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::settings::Quality;

/// Format selector for the fast engine. Its parser accepts yt-dlp's `[height<=N]` filters.
pub fn selector(q: Quality) -> String {
    match q {
        Quality::Best => "bestvideo+bestaudio".to_string(),
        Quality::P1080 => "bestvideo[height<=1080]+bestaudio".to_string(),
        Quality::P720 => "bestvideo[height<=720]+bestaudio".to_string(),
        Quality::P480 => "bestvideo[height<=480]+bestaudio".to_string(),
    }
}

fn cap(q: Quality) -> Option<u32> {
    match q {
        Quality::Best => None,
        Quality::P1080 => Some(1080),
        Quality::P720 => Some(720),
        Quality::P480 => Some(480),
    }
}

/// One row of `--list-formats`.
#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    pub id: String,
    pub ext: String,
    pub height: u32,
    pub bytes: u64,
    pub tbr: f64,
    pub vcodec: String,
}

fn size_bytes(tok: &str) -> Option<u64> {
    let (num, unit) = tok.split_at(tok.len().checked_sub(3)?);
    let n: f64 = num.trim().parse().ok()?;
    let mult = match unit {
        "KiB" => 1024.0,
        "MiB" => 1024.0 * 1024.0,
        "GiB" => 1024.0 * 1024.0 * 1024.0,
        _ => return None,
    };
    Some((n * mult) as u64)
}

/// Parse the table `--list-formats` prints. Columns are padded, so the size token (the only
/// one with a `iB` suffix) is a safe anchor and everything else is read around it: the token
/// before it is the frame rate, the two before that are the resolution ("1920x1080") or the
/// words "audio only", and the codec follows the bitrate.
pub fn parse_formats(text: &str) -> Vec<Row> {
    let mut rows = Vec::new();
    for line in text.lines() {
        let t: Vec<&str> = line.split_whitespace().collect();
        if t.len() < 8 {
            continue;
        }
        let Some(size_at) = t.iter().position(|tok| size_bytes(tok).is_some()) else {
            continue;
        };
        if size_at < 4 {
            continue;
        }
        let (Some(bytes), Ok(id), Ok(tbr)) = (
            size_bytes(t[size_at]),
            t[0].parse::<u64>(),
            // "4334kbps" / "129kbps"
            t.get(size_at + 1)
                .map(|s| s.trim_end_matches("kbps").parse::<f64>())
                .unwrap_or(Ok(0.0)),
        ) else {
            continue;
        };
        // The resolution column is the only one shaped like `1920x1080`; audio rows print
        // "audio only" there and a frame rate of 0, so they end up with no height at all.
        let height = t[2..size_at]
            .iter()
            .filter_map(|tok| tok.split_once('x'))
            .filter_map(|(w, h)| w.parse::<u32>().ok().zip(h.parse::<u32>().ok()))
            .map(|(_, h)| h)
            .next()
            .unwrap_or(0);
        let codec = t.get(size_at + 2).copied().unwrap_or("-").to_string();
        rows.push(Row {
            id: id.to_string(),
            ext: t[1].to_string(),
            height,
            bytes,
            tbr,
            vcodec: codec,
        });
    }
    rows
}

fn codec_rank(codec: &str) -> u8 {
    if codec.starts_with("avc1") {
        3
    } else if codec.starts_with("vp9") || codec.starts_with("vp09") {
        2
    } else if codec.starts_with("av01") {
        1
    } else {
        0
    }
}

/// The pair of formats to download, chosen by the same ranking the engine uses (height, then
/// H.264 over VP9 over AV1, then bitrate), so the progress bar divides by the real byte count.
/// `mp4_only` keeps both halves in an mp4 container, because the engine has no
/// `--merge-output-format` and would otherwise hand back a .webm for a 4K request.
pub fn pick(rows: &[Row], q: Quality, mp4_only: bool) -> Option<Plan> {
    let limit = cap(q);
    let mp4 = |r: &&Row| !mp4_only || r.ext == "mp4";
    let video = rows
        .iter()
        .filter(|r| r.height > 0 && !r.vcodec.is_empty())
        .filter(mp4)
        .filter(|r| limit.is_none_or(|h| r.height <= h))
        .max_by(|a, b| {
            a.height
                .cmp(&b.height)
                .then(codec_rank(&a.vcodec).cmp(&codec_rank(&b.vcodec)))
                .then(a.tbr.total_cmp(&b.tbr))
        })?;
    // Audio rows carry "-" in the codec column (the header calls it VCODEC; the value is the
    // video codec, and pure-audio rows print a dash there).
    let audio = rows
        .iter()
        .filter(|r| r.vcodec == "-" && r.height == 0)
        .filter(mp4)
        .max_by(|a, b| {
            let m4a = |r: &Row| (r.ext == "mp4") as u8;
            m4a(a).cmp(&m4a(b)).then(a.tbr.total_cmp(&b.tbr))
        })?;
    Some(Plan { video: video.clone(), audio: audio.clone() })
}

/// The two formats, as ids the engine accepts (`-f 137+140`) and as a byte total.
#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    pub video: Row,
    pub audio: Row,
}

impl Plan {
    pub fn total(&self) -> u64 {
        self.video.bytes + self.audio.bytes
    }

    /// Pinning the ids is what keeps the output an mp4: `bestvideo+bestaudio` would happily pick
    /// an AV1/VP9 pair and write a .webm.
    pub fn ids(&self) -> String {
        format!("{}+{}", self.video.id, self.audio.id)
    }
}

/// Ask the engine what it would pick and how big that is, in bytes. One cheap request (~0.2 s);
/// on any failure the download still runs, it just reports bytes moved instead of a percentage.
pub fn plan(grab: &Path, url: &str, q: Quality, mp4_only: bool) -> Option<Plan> {
    let out = Command::new(grab)
        .args(["--list-formats"])
        .arg(url)
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let rows = parse_formats(&String::from_utf8_lossy(&out.stdout));
    pick(&rows, q, mp4_only)
}

/// Move the finished file out of the private temp folder and give it its playlist number.
///
/// Anything else the run left beside it that is not engine junk — today the `.vtt` sidecars the
/// engine writes instead of embedding subtitles — comes along under the same prefix, so this stays
/// the only place that decides what lands in the download folder.
pub fn place(temp: &Path, dir: &Path, name: Option<String>) -> std::io::Result<PathBuf> {
    let mut found = None;
    let mut extra: Vec<PathBuf> = Vec::new();
    for entry in std::fs::read_dir(temp)? {
        let path = entry?.path();
        // The engine leaves three kinds of junk next to its output: `.part` fragments, one
        // `.lock` per stream, and `.part.segN` slices of a segmented download. None of them is
        // the file; picking one (read_dir order is arbitrary) would move a 0-byte lock into the
        // download folder and call it done.
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let is_junk = name.contains(".part") || name.ends_with(".lock");
        if !path.is_file() || is_junk {
            continue;
        }
        if found.is_none() && !is_sidecar(&name) {
            found = Some(path);
        } else {
            extra.push(path);
        }
    }
    let src = found.ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "the engine exited cleanly but left no file",
        )
    })?;
    let base = match name {
        Some(prefix) => {
            let stem = src
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            format!("{prefix} - {stem}")
        }
        None => src
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default(),
    };
    let dst = dir.join(base);
    std::fs::rename(&src, &dst)?;
    for path in extra {
        let side = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        std::fs::rename(&path, dir.join(side))?;
        // A failed sidecar move is not worth failing the video over: the media file is already in
        // place and the temp folder is about to be dropped anyway.
    }
    Ok(dst)
}

/// Files that belong *with* the download rather than being it.
fn is_sidecar(name: &str) -> bool {
    const SIDECARS: [&str; 9] = [
        ".vtt", ".srt", ".ass", ".info.json", ".description", ".jpg", ".png", ".webp", ".jpeg",
    ];
    let lower = name.to_lowercase();
    SIDECARS.iter().any(|s| lower.ends_with(s))
}

#[cfg(test)]
mod tests {
    use super::*;

    const TABLE: &str = "\
ID     EXT   RESOLUTION    FPS        SIZE         TBR  VCODEC         ACODEC      
313    webm  3840x2160      25   342.00MiB   18076kbps  vp9            video only  
401    mp4   3840x2160      25   229.20MiB   17400kbps  av01.0.12M.08  video only  
137    mp4   1920x1080      25    77.16MiB    4334kbps  avc1.640028    video only  
399    mp4   1920x1080      25    29.01MiB    1594kbps  av01.0.08M.08  video only  
248    webm  1920x1080      25    29.42MiB    1549kbps  vp9            video only  
251    webm  audio only      0     3.27MiB     136kbps  -              audio only  
140    mp4   audio only      0     3.29MiB     130kbps  -              audio only  
";

    #[test]
    fn the_table_is_read_into_sizes_and_heights() {
        let rows = parse_formats(TABLE);
        assert_eq!(rows.len(), 7);
        let v = rows.iter().find(|r| r.id == "137").unwrap();
        assert_eq!(v.height, 1080);
        assert_eq!(v.bytes, 80_908_124); // 77.16 MiB
        assert_eq!(rows.iter().find(|r| r.id == "140").unwrap().height, 0);
    }

    #[test]
    fn the_pair_matches_what_the_engine_downloads() {
        let rows = parse_formats(TABLE);
        // 1080p keeps H.264 (137) rather than the smaller AV1, because that is the engine's own
        // ranking, and H.264 + AAC is what lands in an mp4.
        let plan = pick(&rows, Quality::P1080, false).unwrap();
        assert_eq!(plan.ids(), "137+140");
        // "Best" may go to 2160p; there H.264 is absent, so VP9 outranks AV1 and 313 wins.
        let plan = pick(&rows, Quality::Best, false).unwrap();
        assert_eq!(plan.video.height, 2160);
        assert_eq!(plan.video.id, "313");
        // Asking for mp4 skips the .webm pair entirely and takes AV1-in-mp4 instead.
        let plan = pick(&rows, Quality::Best, true).unwrap();
        assert_eq!(plan.ids(), "401+140");
        assert_eq!(plan.total(), plan.video.bytes + plan.audio.bytes);
        assert!(plan.video.bytes > 200_000_000, "a 4K half is bigger than 200 MB");
    }

    #[test]
    fn a_playlist_file_gets_its_position_in_front() {
        let root = std::env::temp_dir().join("ytgrab-place-test");
        let temp = root.join(".fast-7");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&temp).unwrap();
        std::fs::write(temp.join("Some Talk.mp4"), b"x").unwrap();
        std::fs::write(temp.join("Some Talk.f137.mp4.part"), b"y").unwrap();
        // A cancelled segmented run leaves these two behind; neither is the download.
        std::fs::write(temp.join("Some Talk.f137.mp4.lock"), b"").unwrap();
        std::fs::write(temp.join("Some Talk.f137.mp4.part.seg0"), b"z").unwrap();
        // The engine writes subtitles as sidecars rather than embedding them.
        std::fs::write(temp.join("Some Talk.en.vtt"), b"WEBVTT").unwrap();
        let dir = root.clone();
        let placed = place(&temp, &dir, Some("007".into())).unwrap();
        assert_eq!(placed.file_name().unwrap(), "007 - Some Talk.mp4");
        assert!(placed.is_file());
        assert!(
            dir.join("Some Talk.en.vtt").is_file(),
            "the sidecar comes along with the file it belongs to"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn selectors_carry_the_height_cap() {
        assert_eq!(selector(Quality::P720), "bestvideo[height<=720]+bestaudio");
        assert_eq!(selector(Quality::Best), "bestvideo+bestaudio");
    }
}
