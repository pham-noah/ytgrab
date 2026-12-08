# ytgrab

Paste one or more YouTube video or playlist links, get the files. A GPUI desktop app that
drives yt-dlp. First launch downloads yt-dlp, ffmpeg and Deno for you.

![ytgrab](assets/screenshot.png)

## Install

Windows: take `ytgrab_<version>_x64-setup.exe` from
[Releases](https://github.com/pham-noah/ytgrab/releases/latest). Nothing else to set up: the first
launch fetches yt-dlp, ffmpeg and Deno into the app's own folder and keeps them updated.

Only the Windows build has been run end to end. A macOS `.dmg` is attached to each release, but it
is packaged by hand and has not been exercised here; the Linux packages come from the same build
script and are equally untested. To build from source, see [Run](#run) and [Packaging](#packaging).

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
  wherever the job would not lose a capability — it has no `--limit-rate`, no SponsorBlock and no
  `--merge-output-format`, it will not embed subtitles (it writes `.srt` beside the file instead),
  and it is skipped for short videos where its own retry costs more than the time it saves. The row
  under each title says which engine ran and why, e.g. `yt-dlp · the speed limit` or
  `fast engine · tagged`. A fast download that fails falls back to yt-dlp for that video rather
  than losing it.
  `-N 8 --http-chunk-size` is not an alternative: measured at 1.00x, because yt-dlp hands aria2c
  unbounded ranges that googlevideo refuses (126 s for the same file).
- **Music, fast too:** the engine extracts the audio itself (`-x --audio-format mp3`) at a fixed
  192k CBR where yt-dlp's default is V0. On a 3:33 track here: fast engine **5 s, 5.1 MB,
  192,049 bps**; yt-dlp `-x --audio-format mp3 --audio-quality 0` **13 s, 7.0 MB, 264,569 bps**.
  Because that is a quality-for-speed trade it happens only when *Engine* says **Fast**; *Auto*
  leaves music to yt-dlp. The row then says `fast engine · 192k`, and the cover art is attached
  afterwards as an ID3 APIC frame (`-c:v mjpeg -id3v2_version 3`) rather than copied the way a
  video's poster frame is.
- **Subtitles on the fast path** are files, not tracks: `--write-subs --write-auto-subs
  --sub-lang en` gives `Title.en.srt` next to the video and the row says `fast engine · subs as
  .srt`. Asking for subtitles *and* audio stays on yt-dlp: in audio mode the engine downloads the
  subtitle and never writes it out, so the pair would deliver half of what was asked.
- **Tags, on the fast path too:** the fast engine writes no metadata, so when *Embed metadata* is
  on the app appends the title and attaches the cached thumbnail itself — `ffmpeg -c copy`, no
  re-encode, the same result `--embed-metadata --embed-thumbnail` produces. A failure there is
  logged and the video is kept.
- **Where `Auto` stays on yt-dlp, measured:** the eight-minute floor is a rule of thumb from two
  points (4.5 MB: 10.1 s against 6.4 s; 80.5 MB: 4.3 s against 11.9 s), not a fitted curve — when
  it was re-measured YouTube had started answering the fast engine with "sign in to confirm
  you're not a bot" for three of four test videos while yt-dlp succeeded on all four with the
  same cookies, so the curve could not be completed honestly. Cookies from Firefox used to keep it
  on yt-dlp — the engine looked for `~/.mozilla/firefox`, a Linux path, on every platform, and on
  Windows found no profile at all. The 0.2.2 build beside it fixes that lookup, and it also trims
  the jar to the YouTube hosts with a 512-byte value cap: a real profile carries ~1085 cookies,
  around a hundred of them `ST-*` blobs of 1–4 KB, and handing all of them over got the player
  request answered `HTTP 413 Payload Too Large` until they were dropped. Verified here by the log
  line `Read 1085 cookies from firefox` followed by a successful 7 s download.
- **Parallel downloads are safe, and nearly pointless:** three fast downloads at once (24
  connections) returned no 403 and no refusals, and moved three 80.9 MB files in 7.5 s against
  8.5 s one after another — 1.13x, because the link is already saturated at eight ranges.
- **Getting the fast engine:** upstream ([ytgrab-rs](https://github.com/fitzypopper/ytgrab-rs),
  MIT) 0.2.1 is the base, and this project serves builds of 0.2.2 for Windows (`x64`, built here)
  and Linux (`x86_64`, built from the same patched source in WSL) from its own `fast-engine`
  release. The two patches are the Firefox cookie lookup and jar trim described above. *Settings >
  Download* has a **Download** chip beside *Engine*: it shows the percentage while it runs, checks
  the published sha256 before writing, and proves the binary with `--version`. It lands in
  `%APPDATA%\ytgrab\bin` next to the managed yt-dlp and is picked up on the next start, and the
  managed `bin` folder is put first on the engine's `PATH`, so the ffmpeg the app installed is the
  one audio extraction uses. Dropping your own `ytgrab.exe` there still works.
  A cancelled fast download keeps what it wrote in `.fast-<video id>/`, and the retry resumes it
  (the log says `resuming 56.0 MB left by the last attempt`); those folders age out after a week.
- **Speed limit** switches downloads to a single connection: `--limit-rate` is per connection,
  so parallel fragments would otherwise multiply the cap by four.
- **Keys:** Enter starts a download (or starts the selection); Escape closes the keyboard sheet
  first, then cancels a running session or leaves the playlist review. Ctrl+1 to Ctrl+4 pick a
  tab, Ctrl+H flips between Downloads and History, Ctrl+F puts the caret in the list on screen,
  Ctrl+O opens the download folder, and Ctrl+/ — or the **?** in the header — swaps the tab for
  a sheet listing exactly these keys.
- **The Downloads queue filters like History:** the field above it keeps only rows whose title
  or playlist matches, with a live count (`3 of 12`) and a ✕ to clear. Playlist bands step aside
  while a filter is on, so no heading ever hangs over nothing.
- **Drop a link on the window** and it fills the field. A browser hands over a `.url` or `.webloc`
  shortcut and those are read for the link inside; a `.txt` of links is read line by line. Files
  over 1 MiB are skipped rather than read into memory, and repeat links are dropped. Enter still
  decides — unless *Start automatically* is on, in which case the drop starts the download.
- **The window reopens where it was left.** Size and position go to `window.json` about once a
  second while they change and not at all while the window sits still; the saved spot is clamped
  to 760x600 and thrown away when it belongs to a monitor that is no longer attached.
- **The app checks its own version** once a day, the same way it checks yt-dlp: a `↑ ytgrab X`
  chip in the header opens that release's page. It does not swap the binary under itself — an
  update chain without signatures would be a worse habit than a chip.
- **Text field:** mouse selection, double/triple-click, drag-select, word jumps
  (Ctrl/Alt+arrows), Home/End, Ctrl+Backspace/Ctrl+Delete by word, Ctrl+Z/Ctrl+Y undo and redo
  (a burst of typing undoes as one step), clipboard, IME composition.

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
| `src/window_state.rs` | window size and position across launches (`<data dir>/ytgrab/window.json`) |
| `src/update.rs` | the once-a-day check of this project's own releases |
| `src/history.rs` | download history (`<data dir>/ytgrab/history.jsonl`) |
| `src/grab.rs` | the optional fast engine: format table, private temp folder, byte-watching progress |
| `src/notify.rs` | desktop notifications |
| `src/util.rs` | URL splitting, word boundaries, dates (unit tests) |
| `vendor/xattr` | patched `xattr` 0.2.3: upstream fails on Linux with recent `libc` (`ENOATTR`). Delete once gpui's dependency updates |

`Cargo.lock` is included on purpose: it pins versions known to compile together.

## Packaging

    cargo install cargo-packager --locked
    cargo packager --release        # installers land in ./dist

Builds the native format for the OS you run it on (NSIS `.exe`, `.app`/`.dmg`, `.deb`/AppImage).
`.github/workflows/release.yml` is meant to do all three on a tag, but on this account it stops on
billing/quota, so releases are cut locally with `cargo packager` and the installers attached with
`gh release upload`.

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
- Window size and position: `<data dir>/ytgrab/window.json`
- Update-check stamps: `<data dir>/ytgrab/ytdlp-checked` and `app-checked` (unix seconds, so a
  check happens at most once a day per thing)
- Thumbnail cache: `<cache dir>/ytgrab/thumbs`
- Partly-downloaded files: `.ytgrab-tmp/` inside the download folder — fragments live in that
  hidden subfolder instead of beside the finished videos, which keeps yt-dlp's resume working
  across restarts; anything still half-written, and any empty folder it leaves, is cleared when
  a session ends. It sits on the download folder's own volume on purpose: yt-dlp merges in its
  temp folder and then *moves* the result, and a move across volumes is a full second copy of
  the file.

## License

MIT — see [LICENSE](LICENSE). yt-dlp, ffmpeg and Deno are downloaded at runtime and keep
their own licenses; nothing of theirs is compiled into this binary. The optional fast engine is
[ytgrab-rs](https://github.com/fitzypopper/ytgrab-rs) (MIT), rebuilt from its v0.2.1 source with
the two cookie patches in [`engine/firefox-cookies.patch`](engine/firefox-cookies.patch) and
downloaded on request; it is not linked into the app either.
