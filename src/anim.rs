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
    div, ease_in_out, ease_out_quint, pulsating_between, px, relative, rgb, rgba, Animation,
    AnimationExt, AnyElement, ElementId, IntoElement, ParentElement, Styled,
};

use std::sync::atomic::{AtomicBool, Ordering};

// ───────────────────────────── the motion switch ─────────────────────────────

/// Settings → Animations. Kept here rather than threaded through every widget, because the
/// helpers below are free functions called from a dozen places and a bool argument at each call
/// site would be four fifths noise. `set_palette` owns writing it, at boot and on every edit.
static MOTION: AtomicBool = AtomicBool::new(true);

pub fn set_motion(on: bool) {
    MOTION.store(on, Ordering::Relaxed);
}

/// Whether motion is allowed. The smoothing in `step_animations` reads `settings.animations`
/// directly; this is for the declarative helpers (fades, pops, rings, confetti).
pub fn motion() -> bool {
    MOTION.load(Ordering::Relaxed)
}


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

/// A state-keyed move: the switch knob travelling across its track, a pill settling into
/// place. Long enough to read as motion, short enough that a rapid toggle still feels direct.
pub const KNOB: Duration = Duration::from_millis(160);

/// Time constant (seconds) for the sliding tab indicator — it chases the active tab rather
/// than running a fixed curve, so clicking two tabs in a row bends the path instead of
/// queueing a second animation.
pub const TAB_TAU: f32 = 0.07;

/// One sweep of the shine across a filled progress bar (bars that are actually working).
pub const SHINE_PERIOD: Duration = Duration::from_millis(1600);
/// Width of the shine as a fraction of the filled part.
pub const SHINE_WIDTH: f32 = 0.35;

/// A completion ring: grows out of the ✓ badge and fades away. Fires once per completion.
pub const RING: Duration = Duration::from_millis(560);
/// How long after a row is marked done its ring is still worth drawing. Anything older is a
/// repaint (scroll, theme change) replaying an animation that already happened.
pub const RING_FRESH: Duration = Duration::from_millis(1200);

/// The green wash over the summary card when the whole queue finishes.
pub const FLASH: Duration = Duration::from_millis(700);

/// Extra delay per row so a pasted playlist cascades in rather than appearing as one block.
pub const STAGGER: Duration = Duration::from_millis(40);
/// The stagger wraps after this many rows — a 600-video playlist must not wait 24 seconds for
/// its last row, and rows past the first screenful only replay as they scroll into view anyway.
pub const STAGGER_WRAP: usize = 8;

/// How long the confetti falls.
pub const PARTY: Duration = Duration::from_millis(700);
/// How many dots.
pub const PARTY_DOTS: usize = 14;

/// Length of one bob of an empty-state glyph.
pub const BOB_PERIOD: Duration = Duration::from_millis(2600);
/// How far (px) the bob travels, each way.
pub const BOB_PX: f32 = 3.0;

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

/// `fade`, but held invisible for `delay` first. Used to cascade a freshly loaded queue in:
/// row `n` waits `(n % STAGGER_WRAP) * STAGGER`, so a playlist arrives as a run of rows rather
/// than one block. The delay is folded into the animation's duration and undone in the easing,
/// because `with_animation` has no start offset.
pub fn fade_after<E>(
    el: E,
    id: impl Into<ElementId>,
    on: bool,
    delay: Duration,
    max_opacity: f32,
    slide: f32,
) -> AnyElement
where
    E: Styled + IntoElement + 'static,
{
    if !on || delay.is_zero() {
        return fade(el, id, on, max_opacity, slide);
    }
    let total = (FADE_IN + delay).as_secs_f32();
    let hold = delay.as_secs_f32();
    let run = FADE_IN.as_secs_f32();
    el.with_animation(
        id,
        Animation::new(FADE_IN + delay).with_easing(move |t| {
            let p = ((t * total - hold) / run).clamp(0.0, 1.0);
            ease_out_quint()(p)
        }),
        move |el, t| el.opacity(t * max_opacity).relative().top(px((1.0 - t) * slide)),
    )
    .into_any_element()
}

/// A one-shot settle for something that just changed state — a status pill going
/// Active → Done, a badge appearing. Drops in from a few px and fades up.
pub fn pop<E>(el: E, id: impl Into<ElementId>, on: bool) -> AnyElement
where
    E: Styled + IntoElement + 'static,
{
    if !on || !motion() {
        return el.into_any_element();
    }
    el.with_animation(
        id,
        Animation::new(KNOB).with_easing(ease_out_quint()),
        move |el, t| el.opacity(0.35 + 0.65 * t).relative().top(px(-3.0 * (1.0 - t))),
    )
    .into_any_element()
}

/// The moving highlight that rides inside a filled, overflowing bar. Give it a container with
/// `overflow_hidden()` and the accent-sized fill; this adds the light.
pub fn shine(on: bool) -> AnyElement {
    let strip = div()
        .h_full()
        .w(relative(SHINE_WIDTH))
        .bg(rgba(0xffffff38));
    if !on || !motion() {
        return strip.into_any_element();
    }
    strip
        .with_animation(
            "bar-shine",
            Animation::new(SHINE_PERIOD).repeat().with_easing(ease_in_out),
            |strip, t| strip.ml(relative(t * (1.0 + SHINE_WIDTH))),
        )
        .into_any_element()
}

/// A slow drift up and down, for an empty-state glyph that should look alive but idle.
pub fn bob<E>(el: E, id: impl Into<ElementId>, on: bool) -> AnyElement
where
    E: Styled + IntoElement + 'static,
{
    if !on || !motion() {
        return el.into_any_element();
    }
    el.with_animation(
        id,
        Animation::new(BOB_PERIOD)
            .repeat()
            .with_easing(pulsating_between(0.0, 1.0)),
        // gpui asserts the eased value stays inside 0..=1, so the drift is mapped back out to
        // ±BOB_PX here rather than by handing the easing a negative range.
        |el, v| el.relative().top(px((v * 2.0 - 1.0) * BOB_PX)),
    )
    .into_any_element()
}

