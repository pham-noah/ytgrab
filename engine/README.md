# The fast engine builds

The optional fast engine is [fitzypopper/ytgrab-rs](https://github.com/fitzypopper/ytgrab-rs)
(MIT). This app does not ship upstream's binary: its Firefox cookie reader looks in
`~/.mozilla/firefox` on every platform and hands the player every cookie it finds, which on Windows
means no profile at all and, once the path is fixed, `HTTP 413 Payload Too Large`. The app serves
its own builds from the `fast-engine` release instead.

## What is patched

`firefox-cookies.patch` (applies to `v0.2.1`, and bumps the crate to `0.2.2`):

- `firefox_root()` — `%APPDATA%\Mozilla\Firefox` on Windows, `~/.mozilla/firefox` elsewhere.
- `take_profile()` — reads `profiles.ini`, including the `Default=` that is a flag under
  `[Profile*]` but a path under `[Install*]`, and falls back to scanning for a profile that has a
  `cookies.sqlite`.
- `to_jar()` — keeps the YouTube/Google hosts and drops values over 512 bytes. A real profile
  carries ~1085 cookies, about a hundred of them 1–4 KB `ST-*` blobs; sending all of them gets the
  player request refused with 413. The trim leaves ~213 cookies / 36 KB with every session cookie
  (`SID`, `HSID`, `SSID`, `APISID`, `SAPISID`, `__Secure-1PSID`, `__Secure-3PSID`, …) intact.

## Rebuilding both assets

```sh
# Windows
curl -sL -o src.tar.gz https://codeload.github.com/fitzypopper/ytgrab-rs/tar.gz/refs/tags/v0.2.1
tar xzf src.tar.gz && cd ytgrab-rs-0.2.1
git init -q . && git apply /path/to/engine/firefox-cookies.patch
cargo build --release          # -> target/release/ytgrab.exe, serve as ytgrab-fast-x64.exe

# Linux, from the same patched tree (WSL is enough; cc/ld come with build-essential)
CARGO_TARGET_DIR=~/ytgrab-target cargo build --release
# -> ~/ytgrab-target/release/ytgrab, serve as ytgrab-fast-x86_64
```

Then publish the three assets and their checksums:

```sh
sha256sum ytgrab-fast-x64.exe ytgrab-fast-x86_64 > SHA256SUMS
gh release upload fast-engine ytgrab-fast-x64.exe ytgrab-fast-x86_64 SHA256SUMS --clobber
```

`src/tools.rs` pins the asset names and `FAST_VERSION`; the sha256 the app checks comes from
`SHA256SUMS` itself, so a new build needs the three files uploaded together and nothing else.
The Linux binary needs ffmpeg for `-x`; the app puts its managed `bin` folder first on the engine's
`PATH`, so the ffmpeg it installed is the one it finds.
