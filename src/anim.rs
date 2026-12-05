//! Every animation parameter in one place, plus the small helpers that apply them.
//!
//! Two techniques are used:
//!
//! 1. **Declarative, time-based** (`with_animation`): fades, slides, pulses, the
//!    indeterminate bar. GPUI keys the animation's start time by element id, so it starts
//!    when the element first appears and replays whenever it disappears and comes back.
//! 2. **State-based smoothing** (`util::smooth`, stepped once per frame in the app): progress
//!    bars and hover. These values *chase a moving target*, which `with_animation` cannot
//!    do (it always runs from 0 to 1).

use std::time::Duration;

use gpui::{
    div, ease_in_out, ease_out_quint, pulsating_between, px, relative, rgb, Animation,
    AnimationExt, AnyElement, ElementId, IntoElement, ParentElement, Styled,
};

// ───────────────────────────── tunable parameters ─────────────────────────────

/// Fade/slide-in length for panels, banners, rows. 150–250 ms feels responsive;
/// above ~300 ms it starts to feel sluggish.
pub const FADE_IN: Duration = Duration::from_millis(180);

/// How far (px) a panel travels while sliding in. 6–12 is subtle; 0 = fade only.
pub const SLIDE_PX: f32 = 8.0;

/// Length of one "breath" of the pulsing glyph / fetching text.
pub const PULSE_PERIOD: Duration = Duration::from_millis(1100);
/// Opacity range of the pulse (must stay within 0.0..=1.0).
pub const PULSE_MIN: f32 = 0.35;
pub const PULSE_MAX: f32 = 1.0;

/// Time for the indeterminate bar's highlight to sweep across once.
pub const INDET_PERIOD: Duration = Duration::from_millis(1400);
/// Width of the sweeping highlight as a fraction of the track.
pub const INDET_WIDTH: f32 = 0.3;

/// Time constant (seconds) for progress bars: they cover ~63% of the gap every `BAR_TAU`
/// and ~95% after `3 * BAR_TAU` (0.36 s). Smaller = snappier, larger = floatier.
/// Progress updates arrive ~8x/second, so values below ~0.06 make the bar look steppy.
pub const BAR_TAU: f32 = 0.12;

/// Time constant (seconds) for the hover fade on the main button.
pub const HOVER_TAU: f32 = 0.08;
/// How much the main button dims at full hover (0.15 = down to 85% opacity).
pub const HOVER_DIM: f32 = 0.15;

/// Longest frame step (seconds) fed into the smoothing. After a pause (window hidden, app
/// busy) the first frame would otherwise jump almost to the target.
pub const MAX_DT: f32 = 0.05;

// ───────────────────────────── helpers ─────────────────────────────

/// Fade an element in from transparent to `max_opacity`, optionally sliding it up from
/// `slide` px below its final position. With `on == false` it is drawn in its end state.
///
/// `id` must be unique among elements on screen at the same time. Reuse the same id for an
/// element that should *not* replay while it stays visible; the animation restarts only
/// after the element has been absent for a frame.
pub fn fade<E>(el: E, id: impl Into<ElementId>, on: bool, max_opacity: f32, slide: f32) -> AnyElement
where
    E: Styled + IntoElement + 'static,
{
    if !on {
        return el.opacity(max_opacity).into_any_element();
    }
    el.with_animation(
        id,
        Animation::new(FADE_IN).with_easing(ease_out_quint()),
        move |el, t| {
            // `relative` + `top` shifts the drawing without pushing siblings around
            el.opacity(t * max_opacity).relative().top(px((1.0 - t) * slide))
        },
    )
    .into_any_element()
}

/// Loop an element's opacity between `PULSE_MIN` and `PULSE_MAX` ("breathing").
pub fn pulse<E>(el: E, id: impl Into<ElementId>, on: bool) -> AnyElement
where
    E: Styled + IntoElement + 'static,
{
    if !on {
        return el.into_any_element();
    }
    el.with_animation(
        id,
        Animation::new(PULSE_PERIOD)
            .repeat()
            .with_easing(pulsating_between(PULSE_MIN, PULSE_MAX)),
        |el, v| el.opacity(v),
    )
    .into_any_element()
}

/// A progress track with a highlight that sweeps left to right forever, for work whose
/// length is unknown (looking up a playlist).
pub fn indeterminate_bar(on: bool, color: u32) -> AnyElement {
    let track = div()
        .h(px(8.))
        .w_full()
        .rounded_full()
        .bg(rgb(crate::pal().surface0))
        .overflow_hidden();
    let seg = div().h_full().w(relative(INDET_WIDTH)).rounded_full().bg(rgb(color));
    if on {
        track
            .child(seg.with_animation(
                "indeterminate",
                Animation::new(INDET_PERIOD).repeat().with_easing(ease_in_out),
                |seg, t| seg.ml(relative(t * (1.0 - INDET_WIDTH))),
            ))
            .into_any_element()
    } else {
        track.child(seg).into_any_element()
    }
}
