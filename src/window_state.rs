//! Where the window was last time.
//!
//! The app used to open at a fixed 980×800 in the middle of the primary display, every launch.
//! The bounds are written to the data dir as they change (at most once a second) and read back
//! at startup; anything that does not land on a display that exists now is ignored, so
//! unplugging the second monitor cannot open the window off-screen.

use std::path::{Path, PathBuf};

use crate::tools;

/// Below this the layout stops fitting (the sidebar plus the option cards).
pub const MIN_W: f32 = 760.0;
pub const MIN_H: f32 = 600.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WinState {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl WinState {
    pub fn clamp(self) -> Self {
        Self {
            w: self.w.max(MIN_W),
            h: self.h.max(MIN_H),
            ..self
        }
    }

    /// Whether a rectangle at this size would touch the screen at `display` (origin + size).
    /// Two rectangles overlap when neither is entirely to one side of the other.
    pub fn touches(&self, display: (f32, f32, f32, f32)) -> bool {
        let (dx, dy, dw, dh) = display;
        self.x < dx + dw && self.x + self.w > dx && self.y < dy + dh && self.y + self.h > dy
    }

    pub fn load() -> Option<Self> {
        Self::load_from(&path())
    }

    pub fn load_from(p: &Path) -> Option<Self> {
        let text = std::fs::read_to_string(p).ok()?;
        let v: serde_json::Value = serde_json::from_str(&text).ok()?;
        let num = |k: &str| v.get(k)?.as_f64().map(|n| n as f32);
        let s = Self {
            x: num("x")?,
            y: num("y")?,
            w: num("w")?,
            h: num("h")?,
        };
        // A half-written or nonsense file must not produce a window nobody can reach.
        if !s.x.is_finite() || !s.y.is_finite() || !s.w.is_finite() || !s.h.is_finite() {
            return None;
        }
        Some(s.clamp())
    }

    pub fn save(self) {
        let _ = self.save_to(&path());
    }

    pub fn save_to(self, p: &Path) -> std::io::Result<()> {
        if let Some(dir) = p.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        std::fs::write(
            p,
            format!(
                "{{\"x\":{},\"y\":{},\"w\":{},\"h\":{}}}",
                self.x.round(),
                self.y.round(),
                self.w.round(),
                self.h.round()
            ),
        )
    }
}

fn path() -> PathBuf {
    tools::data_dir().join("window.json")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join("ytgrab-window-test");
        let _ = std::fs::create_dir_all(&dir);
        dir.join(name)
    }

    #[test]
    fn bounds_survive_a_round_trip() {
        let p = scratch("round.json");
        let _ = std::fs::remove_file(&p);
        let s = WinState {
            x: 120.0,
            y: 60.0,
            w: 1440.0,
            h: 900.0,
        };
        s.save_to(&p).unwrap();
        assert_eq!(WinState::load_from(&p), Some(s));
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn a_window_too_small_to_fit_is_grown_back() {
        let p = scratch("small.json");
        let _ = std::fs::remove_file(&p);
        WinState {
            x: 0.0,
            y: 0.0,
            w: 200.0,
            h: 100.0,
        }
        .save_to(&p)
        .unwrap();
        let back = WinState::load_from(&p).unwrap();
        assert_eq!((back.w, back.h), (MIN_W, MIN_H));
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn a_missing_or_broken_file_is_no_answer() {
        let p = scratch("broken.json");
        let _ = std::fs::remove_file(&p);
        assert_eq!(WinState::load_from(&p), None, "missing");
        std::fs::write(&p, "{\"x\":1,\"y\":2").unwrap();
        assert_eq!(WinState::load_from(&p), None, "half written");
        std::fs::write(&p, "{\"x\":1,\"y\":2,\"w\":900,\"h\":700}").unwrap();
        assert!(WinState::load_from(&p).is_some(), "complete");
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn a_window_on_a_display_that_is_gone_does_not_touch() {
        let on = WinState {
            x: 100.0,
            y: 100.0,
            w: 900.0,
            h: 700.0,
        };
        assert!(on.touches((0.0, 0.0, 1920.0, 1080.0)), "on the primary");
        let left = WinState {
            x: -1800.0,
            y: 100.0,
            w: 900.0,
            h: 700.0,
        };
        assert!(left.touches((-1920.0, 0.0, 1920.0, 1080.0)), "on a monitor to the left");
        let gone = WinState {
            x: 3000.0,
            y: 100.0,
            w: 900.0,
            h: 700.0,
        };
        assert!(!gone.touches((0.0, 0.0, 1920.0, 1080.0)), "off to the right");
    }
}
