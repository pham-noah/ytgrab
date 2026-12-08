//! Is there a newer ytgrab?
//!
//! yt-dlp keeps itself fresh (`tools::newer_ytdlp`), but the app is what ties the pieces
//! together: when YouTube moves and the interface needs a fix, this is the only way the app
//! can say so. One request a day against the releases API, stamped in the data dir so a
//! launch loop does not turn into a request loop.

use std::io::Read;
use std::path::PathBuf;
use std::time::Duration;

use crate::tools;

/// The repo whose releases are the app's own releases.
const SLUG: &str = "pham-noah/ytgrab";
const API: &str = "https://api.github.com/repos/pham-noah/ytgrab/releases/latest";
const CHECK_EVERY: Duration = Duration::from_secs(24 * 60 * 60);

fn stamp_path() -> PathBuf {
    tools::data_dir().join("app-checked")
}

fn checked_at() -> Option<u64> {
    std::fs::read_to_string(stamp_path()).ok()?.trim().parse().ok()
}

fn mark_checked(now: u64) {
    let _ = std::fs::write(stamp_path(), now.to_string());
}

/// Should the check run at all, given when it last ran? A clock that has gone backwards counts
/// as "not due", which is the quiet answer.
pub fn due(checked: Option<u64>, now: u64) -> bool {
    checked.is_none_or(|t| now.saturating_sub(t) >= CHECK_EVERY.as_secs())
}

/// The tag out of the releases JSON. `releases/latest` never answers with a draft or a
/// prerelease, so whatever comes back is what a user should be running.
pub fn tag_of(json: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    let tag = v.get("tag_name")?.as_str()?.trim();
    if tag.is_empty() {
        None
    } else {
        Some(tag.to_string())
    }
}

/// `Some(version)` when `tag` is a later release than `current`; both are `0.7.0`-shaped, and
/// a tag may carry its `v`.
pub fn newer(current: &str, tag: &str) -> Option<String> {
    let want = tag.trim().trim_start_matches('v').trim();
    if want.is_empty() || want == current {
        return None;
    }
    if tools::version_newer(want, current) {
        Some(want.to_string())
    } else {
        None
    }
}

/// Where the chip goes when it is clicked.
pub fn url(version: &str) -> String {
    format!(
        "https://github.com/{SLUG}/releases/tag/v{}",
        version.trim().trim_start_matches('v')
    )
}

/// The whole check, meant to run off the UI thread: once a day, and quiet about every failure —
/// a machine with no network is not something to warn the user about.
pub fn check(now: u64, current: &str) -> Option<String> {
    if !due(checked_at(), now) {
        return None;
    }
    let found = fetch_tag().and_then(|tag| newer(current, &tag));
    mark_checked(now);
    found
}

fn fetch_tag() -> Option<String> {
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(10))
        .timeout_read(Duration::from_secs(15))
        .build();
    let resp = agent
        .get(API)
        .set("User-Agent", "ytgrab")
        .set("Accept", "application/vnd.github+json")
        .call()
        .ok()?;
    let mut text = String::new();
    resp.into_reader()
        .take(1 << 18)
        .read_to_string(&mut text)
        .ok()?;
    tag_of(&text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_check_runs_once_a_day() {
        let now = 1_000_000u64;
        assert!(due(None, now), "never checked means check");
        assert!(!due(Some(now - 60), now), "a minute later is not due");
        assert!(!due(Some(now - 3600 * 23), now), "23 hours is not due");
        assert!(due(Some(now - 3600 * 25), now), "25 hours is due");
        assert!(!due(Some(now + 3600), now), "a clock gone backwards is not due");
    }

    #[test]
    fn the_tag_comes_out_of_the_release_json() {
        let json = r#"{"tag_name":"v0.7.0","name":"ytgrab 0.7.0","draft":false}"#;
        assert_eq!(tag_of(json).as_deref(), Some("v0.7.0"));
        assert_eq!(tag_of(r#"{"tag_name":""}"#), None);
        assert_eq!(tag_of(r#"{"message":"Not Found"}"#), None, "an error body is not a tag");
        assert_eq!(tag_of("not json at all"), None);
    }

    #[test]
    fn only_a_later_release_is_newer() {
        assert_eq!(newer("0.6.0", "v0.7.0").as_deref(), Some("0.7.0"));
        assert_eq!(newer("0.6.0", "0.7.0").as_deref(), Some("0.7.0"), "a tag without v");
        assert_eq!(newer("0.7.0", "v0.7.0"), None, "the version we are running");
        assert_eq!(newer("0.7.0", "v0.6.9"), None, "an older release");
        assert_eq!(newer("0.7.0", "v"), None, "an empty tag");
        assert_eq!(newer("0.7.0", "nightly"), None, "an unparseable tag");
        // 0.10.0 is later than 0.9.0; a string compare would say otherwise.
        assert_eq!(newer("0.9.0", "v0.10.0").as_deref(), Some("0.10.0"));
    }

    #[test]
    fn the_chip_points_at_the_tag_it_names() {
        assert_eq!(
            url("0.7.0"),
            "https://github.com/pham-noah/ytgrab/releases/tag/v0.7.0"
        );
        assert_eq!(url("v0.7.0"), url("0.7.0"), "a v in the version is not doubled");
    }

    /// The real request, ignored by default so the suite stays offline: this is what shows the
    /// URL, the headers and the parsing still line up with what GitHub actually answers.
    #[test]
    #[ignore]
    fn the_release_api_answers_with_a_tag() {
        let tag = fetch_tag().expect("the releases API should answer");
        assert!(
            tag.trim_start_matches('v')
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_digit()),
            "a release tag looks like v0.7.0, got {tag:?}"
        );
    }
}
