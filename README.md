# ytgrab

Paste one or more YouTube video or playlist links, get the files. A GPUI desktop app that
drives yt-dlp. First launch downloads yt-dlp, ffmpeg and Deno for you.

## Run

    cargo run --release

Linux build deps for GPUI: `pkg-config cmake clang libfontconfig-dev libxkbcommon-dev
libxkbcommon-x11-dev libwayland-dev libxcb1-dev libvulkan-dev libssl-dev`.

## Using it

- **Several links at once:** paste a list (spaces, commas or newlines). Links are fetched in
  turn, duplicates are dropped, playlists go into their own subfolder.
- **Review step:** playlists and multi-link pastes stop at a checklist so you can untick
  videos. Change this under *More options > Playlists*.
- **History tab:** every finished download, with *Open* and *Download again*, in local time.
  *Download again* warns up front when *skip already downloaded* will make yt-dlp skip it.
- **Row controls:** once a session is over, each row gets *Retry* (that one video only) and
  *✕* (drop it from the list).
- **Notifications:** a desktop notification when a session finishes while the window is in
  the background. *Open folder* appears on the summary card when it's done.
- **More options:** subtitles, embedded cover + tags, skip-already-downloaded archive,
  browser cookies, speed limit (per download), SponsorBlock (mark chapters or remove
  segments), clipboard watcher, MKV output, and *Copy diagnostics*.
- **Logs:** every command the app runs, its full stderr and its exit status go to
  `<data dir>/ytgrab/ytgrab.log` (rotated at 2 MB). *More options > Copy diagnostics* puts the
  versions, tool paths and the last 200 log lines on the clipboard for a bug report.
- **Thumbnails** load only for rows on screen, a few at a time, so a 1,000-video playlist no
  longer fires 1,000 requests. The on-disk cache is trimmed back to the newest 2,500 images
  once it passes 4,000, instead of growing with every playlist you ever looked at.
- **File names** number playlist videos by their position (`07 - Title.mp4`), zero-padded to the
  playlist's length so a 120-video course sorts 001…120 rather than 1, 10, 100. Videos already
  queued from an earlier link are dropped first, so the numbering has no gaps.
- **Honest progress:** the bar is scaled to the number of streams yt-dlp actually opens, read
  from its own `Downloading N format(s)` line. A single-file fallback fills the bar once instead
  of parking it at 50% until the merge.
- **Retry means retry:** the row's *Retry* drops `--download-archive` for that one video, so a
  video already in the skip list is fetched again instead of being reported as skipped.
- **Playlists download in batches:** up to six consecutive videos from the same playlist share
  one yt-dlp process (one page fetch instead of six). Numbering still comes from each video's
  position, and Cancel still stops the batch — only videos that had not started stay unfinished.
- **yt-dlp update check:** once a day the app asks GitHub for the latest release and labels the
  update chip with the version (`Update yt-dlp → 2026.10.26`). A pip- or distro-installed yt-dlp
  cannot update itself, so the app then installs a checksum-verified copy into its own `bin`
  directory and uses that from then on.
- **Two engines:** *More options > Engine* picks between yt-dlp and the optional fast engine
  ([ytgrab-rs](https://github.com/fitzypopper/ytgrab-rs), MIT). On the same 80.5 MB video here:
  yt-dlp 11.9 s, fast engine 4.3 s. The gap is structural — yt-dlp spends 4.7 s on metadata and
  the JS challenge before its first byte, then pulls one connection at ~11 MB/s; the fast engine
  spends 0.15 s and fetches eight bounded 8 MiB ranges at ~28 MB/s. *Auto* uses the fast engine
  whenever the job loses nothing by it (no subtitles, no SponsorBlock, not an MP3, video over
  eight minutes) and the row says which engine ran and why. It keeps yt-dlp for the rest because
  the fast engine cannot embed tags or thumbnails, and it has no `--limit-rate`. A fast download
  that fails falls back to yt-dlp for that video rather than losing it. `-N 8 --http-chunk-size`
  is not an alternative: measured at 1.00x, because yt-dlp hands aria2c unbounded ranges that
  googlevideo refuses (126 s for the same file).
- **Where the fast engine goes:** the project ships no Windows or macOS build, so the app never
  downloads it. Drop `ytgrab.exe` into `%APPDATA%\ytgrab\bin` (the same folder the app keeps its
  own yt-dlp) and it is picked up on the next start; *More options* shows when it is missing.
- **Speed limit** switches downloads to a single connection: `--limit-rate` is per connection,
  so parallel fragments would otherwise multiply the cap by four.
- **Keys:** Enter starts a download (or starts the selection), Escape cancels a running session
  or leaves the playlist review, Ctrl+H switches tabs, Ctrl+1/Ctrl+2 picks one.
- **Text field:** mouse selection, double/triple-click, drag-select, word jumps
  (Ctrl/Alt+arrows), Home/End, Ctrl+Backspace/Ctrl+Delete by word, clipboard, IME composition.

## Files

| Path | What |
|---|---|
| `src/main.rs` | UI, state machine, setup screen, tabs |
| `src/engine.rs` | yt-dlp sessions, worker pool, progress parsing; every message is tagged with its session id |
| `src/tools.rs` | detect / install / update yt-dlp, ffmpeg, Deno; downloads are checksum-verified |
| `src/thumbs.rs` | on-demand thumbnail cache, keyed by video id |
| `src/logfile.rs` | rotating log at `<data dir>/ytgrab/ytgrab.log` |
| `src/textinput.rs` | text input, adapted from GPUI's own `input.rs` example |
| `src/settings.rs` | settings (`<config dir>/ytgrab/settings.json`) |
| `src/history.rs` | download history (`<data dir>/ytgrab/history.jsonl`) |
| `src/notify.rs` | desktop notifications |
| `src/util.rs` | URL splitting, word boundaries, dates (unit tests) |
| `vendor/xattr` | patched `xattr` 0.2.3: upstream fails on Linux with recent `libc` (`ENOATTR`). Delete once gpui's dependency updates |

`Cargo.lock` is included on purpose: it pins versions known to compile together.

## Packaging

    cargo install cargo-packager --locked
    cargo packager --release        # installers land in ./dist

Builds the native format for the OS you run it on (NSIS `.exe`, `.app`/`.dmg`, `.deb`/AppImage).
The GitHub workflow `.github/workflows/release.yml` does this for Windows, macOS (Apple
Silicon and Intel) and Linux whenever you push a tag such as `v0.4.0`, and attaches the
results to the release.

## Downloaded tools

Setup fetches the tools from their official releases and prefers a managed copy in
`<data dir>/ytgrab/bin` over anything on `PATH`. Each download is checked against the hash
the publisher ships — yt-dlp's `SHA2-256SUMS`, Deno's per-asset `.sha256sum`, BtbN's
`checksums.sha256` — and then run once with `--version` to prove it actually starts.

ffmpeg is the exception on macOS: BtbN publishes no macOS builds and the alternatives ship
no hashes, so the macOS copy is unverified. It is taken from `ffmpeg-static`, which has a
native arm64 build (no Rosetta), but a Homebrew ffmpeg in `/opt/homebrew/bin` or
`/usr/local/bin` is always preferred. If you want a verified macOS ffmpeg, run
`brew install ffmpeg`.

## Code signing

Unsigned installers work, but Windows SmartScreen and macOS Gatekeeper will warn users.
Signing needs certificates that only you can obtain. The workflow signs automatically when
these repository secrets exist, and skips signing when they don't.

**macOS** (Apple Developer Program, about $99/year)

| Secret | Value |
|---|---|
| `APPLE_CERTIFICATE` | your *Developer ID Application* certificate exported as .p12, base64-encoded (`base64 -i cert.p12`) |
| `APPLE_CERTIFICATE_PASSWORD` | password you set when exporting the .p12 |
| `APPLE_SIGNING_IDENTITY` | e.g. `Developer ID Application: Your Name (TEAMID)` |
| `APPLE_ID` | your Apple ID email (notarization) |
| `APPLE_PASSWORD` | an *app-specific* password from appleid.apple.com |
| `APPLE_TEAM_ID` | your 10-character team ID |

**Windows** (an OV/EV code-signing certificate from a CA)

| Secret | Value |
|---|---|
| `WINDOWS_CERTIFICATE` | the .pfx file, base64-encoded (PowerShell: `[Convert]::ToBase64String([IO.File]::ReadAllBytes("cert.pfx"))`) |
| `WINDOWS_CERTIFICATE_PASSWORD` | the .pfx password |

Cloud signing services (Azure Trusted Signing, DigiCert KeyLocker, ...) don't hand out a
.pfx. For those, replace the "Configure Windows signing" step with a
`[package.metadata.packager.windows]` entry that sets `sign-command` to your signing tool
(`%1` stands for the file to sign).

SmartScreen reputation also builds over time: even a signed installer may warn at first
unless it carries an EV certificate.

## Data locations

- Settings: `<config dir>/ytgrab/settings.json`
- Tools, download archive, history, log: `<data dir>/ytgrab/`
- Thumbnail cache: `<cache dir>/ytgrab/thumbs`
