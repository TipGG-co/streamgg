//! Audio meters (CLAUDE.md, Hard rules): one custom element per panel, painted from the batched meter frame
//! the engine sends about 30 times a second. A frame is never stored per sample and never becomes
//! one element per channel: [`Meters`] decodes it once, keeps the last levels of each channel in a
//! [`MeterModel`] and its canvas paints every meter of its panel in one pass. The dB readouts change
//! a few times a second, not with every frame.
//!
//! A panel lays out one empty placeholder per meter with [`Meters::slot`] (where the meter goes and
//! what shape it has) and puts the `Entity<Meters>` itself **last** in the same `relative`
//! container: it fills the container and paints over the placeholders, whose bounds were recorded
//! while the frame was laid out, so there is no measuring on resize either.
//!
//! The frame layout is documented in `streamgg_engine::meters`. Nothing here invents a level: a
//! channel without a recent frame reads "idle".

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{
    App, Bounds, Context, EventEmitter, Hsla, InteractiveElement as _, IntoElement,
    ParentElement as _, Pixels, Render, SharedString, Styled as _, Subscription, Task, Window,
    canvas, div, fill, point, px, size,
};
use streamgg_engine::{ChannelLevels, SourceId};

use crate::services::AppHandle;
use crate::services::meters::{AudioMeters, MeterSwitch};
use crate::theme::Palette;

/// The id the stream mix (what viewers hear) uses in a frame.
pub use streamgg_engine::STREAM_MIX;

/// The meter scale: -60 dBFS is an empty bar, 0 dBFS a full one.
const FLOOR_DB: f32 = -60.;
/// Level zones, as in common broadcast meters: green to -20 dBFS, yellow to -9, red above.
const YELLOW_DB: f32 = -20.;
const PENDING_DB: f32 = -9.;
const DANGER_DB: f32 = -1.;
/// How long a peak marker stays before it falls to the current peak.
const PEAK_HOLD: Duration = Duration::from_millis(1000);
/// A peak at or above `DANGER_DB` lights a channel's clip mark for this long after the last one.
const CLIP_HOLD: Duration = Duration::from_millis(3000);
/// The clip mark: a `danger` cap this thick at the loud end of the meter.
const CLIP_SIZE: f32 = 3.;
/// Readouts and the idle check run this often; with reduce motion on, the meters too.
const SLOW: Duration = Duration::from_millis(250);
/// A channel with no frame for this long reads idle.
const IDLE_AFTER: Duration = Duration::from_millis(750);
const BAR_HEIGHT: f32 = 8.;
const PEAK_WIDTH: f32 = 2.;
/// Gap between the left and right bar of a stereo meter.
const STEREO_GAP: f32 = 6.;

// ---- The frame -----------------------------------------------------------------------------------

/// Decodes one frame. A frame of an unknown version decodes to nothing rather than to wrong levels;
/// a truncated one gives the channels it holds completely.
pub fn decode_frame(frame: &[u8]) -> Vec<ChannelLevels> {
    const HEADER: usize = 2;
    const CHANNEL: usize = 8;
    // `0 - x`, so full scale is 0 and not -0.
    let level = |byte: u8| {
        if byte == 255 {
            f32::NEG_INFINITY
        } else {
            0. - f32::from(byte) / 2.
        }
    };
    if frame.first() != Some(&streamgg_engine::METER_FRAME_VERSION) || frame.len() < HEADER {
        return Vec::new();
    }
    let complete = (frame.len() - HEADER) / CHANNEL;
    let count = usize::from(frame[1]).min(complete);
    frame[HEADER..HEADER + count * CHANNEL]
        .as_chunks::<CHANNEL>()
        .0
        .iter()
        .map(|record| ChannelLevels {
            source: SourceId(u32::from_le_bytes([
                record[0], record[1], record[2], record[3],
            ])),
            peak: [level(record[4]), level(record[5])],
            rms: [level(record[6]), level(record[7])],
        })
        .collect()
}

/// `−14 dB`, `0 dB`, `−∞ dB` for silence, `< −60 dB` below the meter's floor.
pub fn format_db(db: f32) -> String {
    let rounded = db.round();
    if !rounded.is_finite() {
        return "−∞ dB".into();
    }
    if rounded < FLOOR_DB {
        return format!("< −{} dB", -FLOOR_DB);
    }
    format!(
        "{}{} dB",
        if rounded < 0. { "−" } else { "" },
        rounded.abs()
    )
}

fn loudest(pair: [f32; 2]) -> f32 {
    pair[0].max(pair[1])
}

// ---- Painting, as rectangles -----------------------------------------------------------------------

/// What colour a rectangle gets; [`Tone::color`] maps it onto the palette.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    /// The empty bar of a row or a stereo meter.
    Track,
    /// The darker well of a single column.
    Well,
    /// The peak marker below the yellow zone: text.
    Level,
    /// The green zone of the level bar.
    Ok,
    Pending,
    Danger,
}

impl Tone {
    fn color(self, p: &Palette) -> Hsla {
        match self {
            Self::Track => p.surface_raised,
            Self::Well => p.ground,
            Self::Level => p.text,
            Self::Ok => p.accent,
            Self::Pending => p.pending,
            Self::Danger => p.danger,
        }
    }
}

/// The shape of one meter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shape {
    /// A horizontal bar, 8 px tall in the middle of its slot, filling from the left (the Studio's
    /// dock rows and the filters page).
    Row,
    /// A vertical bar of a strip mixer, filling from the bottom: one bar for both sides.
    Column,
    /// Two vertical bars, left and right.
    Stereo,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }
}

fn fraction(db: f32) -> f32 {
    ((db - FLOOR_DB) / -FLOOR_DB).clamp(0., 1.)
}

const ZONES: [(f32, f32, Tone); 3] = [
    (FLOOR_DB, YELLOW_DB, Tone::Ok),
    (YELLOW_DB, PENDING_DB, Tone::Pending),
    (PENDING_DB, 0., Tone::Danger),
];

/// Fills a level bar from the floor up to `db`, one rectangle per zone it reaches. `rect` maps a
/// span of the scale (fractions 0–1) to the rectangle for this bar's orientation.
fn fill_level(db: f32, rect: impl Fn(f32, f32) -> Rect, out: &mut Vec<(Rect, Tone)>) {
    let top = fraction(db);
    for (low, high, tone) in ZONES {
        let from = fraction(low);
        let to = top.min(fraction(high));
        if to <= from {
            break;
        }
        out.push((rect(from, to), tone));
    }
}

/// The peak marker colour: text, then `pending`, then `danger` at clipping. Never the only signal:
/// the readout has dB.
fn peak_tone(db: f32) -> Tone {
    if db >= DANGER_DB {
        Tone::Danger
    } else if db >= PENDING_DB {
        Tone::Pending
    } else {
        Tone::Level
    }
}

/// The rectangles of one meter in `slot`, back to front. A channel without `levels` keeps an empty
/// track. `held` is the held peak of the channel, if any; `clipped` lights the clip mark at the
/// loud end.
pub fn paint_slot(
    shape: Shape,
    slot: Rect,
    levels: Option<&ChannelLevels>,
    held: Option<f32>,
    clipped: bool,
) -> Vec<(Rect, Tone)> {
    let mut out = Vec::new();
    match shape {
        Shape::Row => {
            let y = slot.y + (slot.h - BAR_HEIGHT) / 2.;
            out.push((Rect::new(slot.x, y, slot.w, BAR_HEIGHT), Tone::Track));
            let Some(channel) = levels else { return out };
            fill_level(
                loudest(channel.rms),
                |from, to| Rect::new(slot.x + slot.w * from, y, slot.w * (to - from), BAR_HEIGHT),
                &mut out,
            );
            let peak = held.unwrap_or_else(|| loudest(channel.peak));
            let x = (slot.w * fraction(peak) - PEAK_WIDTH).max(0.);
            out.push((
                Rect::new(slot.x + x, y, PEAK_WIDTH, BAR_HEIGHT),
                peak_tone(peak),
            ));
            if clipped {
                out.push((
                    Rect::new(slot.x + slot.w - CLIP_SIZE, y, CLIP_SIZE, BAR_HEIGHT),
                    Tone::Danger,
                ));
            }
        }
        Shape::Column | Shape::Stereo => {
            let stereo = shape == Shape::Stereo;
            let bars = if stereo { 2 } else { 1 };
            let width = (slot.w - STEREO_GAP * (bars - 1) as f32) / bars as f32;
            for bar in 0..bars {
                let x = slot.x + bar as f32 * (width + STEREO_GAP);
                let tone = if stereo { Tone::Track } else { Tone::Well };
                out.push((Rect::new(x, slot.y, width, slot.h), tone));
                let Some(channel) = levels else { continue };
                let (rms, peak) = if stereo {
                    (channel.rms[bar], channel.peak[bar])
                } else {
                    (
                        loudest(channel.rms),
                        held.unwrap_or_else(|| loudest(channel.peak)),
                    )
                };
                fill_level(
                    rms,
                    |from, to| {
                        Rect::new(x, slot.y + slot.h * (1. - to), width, slot.h * (to - from))
                    },
                    &mut out,
                );
                let top =
                    (slot.y + slot.h - PEAK_WIDTH).min(slot.y + slot.h * (1. - fraction(peak)));
                out.push((Rect::new(x, top, width, PEAK_WIDTH), peak_tone(peak)));
                if clipped {
                    out.push((Rect::new(x, slot.y, width, CLIP_SIZE), Tone::Danger));
                }
            }
        }
    }
    out
}

// ---- The levels ------------------------------------------------------------------------------------

/// The last levels of every channel, with the held peaks, the clip marks and what has gone idle.
/// Pure state, driven by [`MeterModel::frame`] and [`MeterModel::tick`] with the time given, so it
/// is testable without a clock.
#[derive(Default)]
pub struct MeterModel {
    levels: HashMap<SourceId, ChannelLevels>,
    seen: HashMap<SourceId, Instant>,
    held: HashMap<SourceId, (f32, Instant)>,
    clip_at: HashMap<SourceId, Instant>,
    clipped: HashSet<SourceId>,
}

impl MeterModel {
    pub fn frame(&mut self, frame: &[ChannelLevels], now: Instant) {
        for channel in frame {
            let id = channel.source;
            self.levels.insert(id, *channel);
            self.seen.insert(id, now);
            let peak = loudest(channel.peak);
            if peak >= DANGER_DB {
                self.clip_at.insert(id, now);
                self.clipped.insert(id);
            }
            let keep = self
                .held
                .get(&id)
                .is_some_and(|(held, at)| peak < *held && now - *at <= PEAK_HOLD);
            if !keep {
                self.held.insert(id, (peak, now));
            }
        }
    }

    /// Drops what has gone idle and lets clip marks expire. True when something visible changed.
    pub fn tick(&mut self, now: Instant) -> bool {
        let mut changed = false;
        let stale: Vec<_> = self
            .seen
            .iter()
            .filter(|(_, at)| now - **at >= IDLE_AFTER)
            .map(|(id, _)| *id)
            .collect();
        for id in stale {
            self.seen.remove(&id);
            self.held.remove(&id);
            changed |= self.levels.remove(&id).is_some();
        }
        let clipping: Vec<_> = self.clip_at.keys().copied().collect();
        for id in clipping {
            if now - self.clip_at[&id] < CLIP_HOLD {
                continue;
            }
            self.clip_at.remove(&id);
            changed |= self.clipped.remove(&id);
        }
        changed
    }

    /// Whether anything still moves: a channel with levels or a clip mark to expire.
    pub fn active(&self) -> bool {
        !self.levels.is_empty() || !self.clip_at.is_empty()
    }

    pub fn levels(&self, id: SourceId) -> Option<&ChannelLevels> {
        self.levels.get(&id)
    }

    pub fn held_peak(&self, id: SourceId) -> Option<f32> {
        self.held.get(&id).map(|(db, _)| *db)
    }

    pub fn is_clipped(&self, id: SourceId) -> bool {
        self.clipped.contains(&id)
    }

    /// The dB readout of a channel; `None` while it is idle.
    pub fn readout(&self, id: SourceId) -> Option<String> {
        self.levels
            .get(&id)
            .map(|channel| format_db(loudest(channel.peak)))
    }
}

// ---- The panel ---------------------------------------------------------------------------------------

/// The dB readouts or a clip mark changed: re-render what shows them. Sent a few times a second at
/// most while a channel moves, never once per frame.
pub struct ReadoutsChanged;

type Slots = Rc<RefCell<Vec<(SourceId, Shape, Bounds<Pixels>)>>>;

/// The meters of one panel. Create it with `cx.new(Meters::new)` where the panel is built; it asks
/// the meter service for frames while it exists and stops asking when it is dropped.
pub struct Meters {
    model: MeterModel,
    readouts: HashMap<SourceId, SharedString>,
    shown_clips: HashSet<SourceId>,
    slots: Slots,
    key: String,
    switch: Option<Arc<MeterSwitch>>,
    slow: Option<Task<()>>,
    /// Whether the panel's window can be seen; asked once a second while the panel is drawn.
    seen: bool,
    watch: Option<Task<()>>,
    _frames: Option<Subscription>,
}

/// How often a panel asks whether its window can still be seen.
const WATCH: Duration = Duration::from_secs(1);

impl EventEmitter<ReadoutsChanged> for Meters {}

impl Meters {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let key = format!("meters-{}", cx.entity_id().as_u64());
        let app = AppHandle::try_global(cx).cloned();
        let switch = app.as_ref().and_then(|app| app.try_state::<MeterSwitch>());
        if let Some(switch) = &switch {
            switch.set(&key, true);
        }
        let frames = app.map(|app| {
            cx.subscribe(app.events(), |this, _, frame: &AudioMeters, cx| {
                this.push_frame(&frame.0, cx);
            })
        });
        Self {
            model: MeterModel::default(),
            readouts: HashMap::new(),
            shown_clips: HashSet::new(),
            slots: Rc::default(),
            key,
            switch,
            slow: None,
            seen: true,
            watch: None,
            _frames: frames,
        }
    }

    /// Leaves the meter switch while nobody can see the panel's window (minimised, hidden, or on
    /// macOS wholly covered), and joins again when it shows: the engine meters only for someone.
    /// gpui has no event for this, so the window is asked once a second, as the previews are.
    fn watch_window(&mut self, window: &Window, cx: &mut Context<Self>) {
        if self.watch.is_some() {
            return;
        }
        let handle = window.window_handle();
        self.watch = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(WATCH).await;
                let Ok(seen) = gpui::AppContext::update_window(cx, handle, |_, window, _| {
                    crate::preview::window_seen(window)
                }) else {
                    return;
                };
                let Ok(()) = this.update(cx, |this, _| this.set_seen(seen)) else {
                    return;
                };
            }
        }));
    }

    fn set_seen(&mut self, seen: bool) {
        if seen != self.seen {
            self.seen = seen;
            if let Some(switch) = &self.switch {
                switch.set(&self.key, seen);
            }
        }
    }

    /// Takes one frame as the engine sends it.
    pub fn push_frame(&mut self, frame: &[u8], cx: &mut Context<Self>) {
        self.model.frame(&decode_frame(frame), Instant::now());
        if self.slow.is_none() {
            self.refresh_readouts(cx);
            self.slow = Some(cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(SLOW).await;
                    let Ok(running) = this.update(cx, |this, cx| this.slow_tick(cx)) else {
                        break;
                    };
                    if !running {
                        break;
                    }
                }
            }));
        }
        // With the OS's reduce motion on, the meters move only with the readouts, 4 times a
        // second (`slow_tick`).
        if !cx.reduce_motion() {
            cx.notify();
        }
    }

    fn slow_tick(&mut self, cx: &mut Context<Self>) -> bool {
        let changed = self.model.tick(Instant::now());
        self.refresh_readouts(cx);
        if changed || cx.reduce_motion() {
            cx.notify();
        }
        let active = self.model.active();
        if !active {
            // The task ends by itself; leave its handle for the next frame to replace.
            self.slow = None;
        }
        active
    }

    /// Takes the readouts and clip marks the panel shows from the model, and says so when they
    /// changed.
    fn refresh_readouts(&mut self, cx: &mut Context<Self>) {
        let next: HashMap<SourceId, SharedString> = self
            .model
            .levels
            .keys()
            .filter_map(|id| Some((*id, self.model.readout(*id)?.into())))
            .collect();
        if next != self.readouts || self.model.clipped != self.shown_clips {
            self.readouts = next;
            self.shown_clips = self.model.clipped.clone();
            cx.emit(ReadoutsChanged);
        }
    }

    /// The readout of a channel, or `None` for "idle".
    pub fn readout(&self, id: SourceId) -> Option<SharedString> {
        self.readouts.get(&id).cloned()
    }

    /// Whether the channel's clip mark is lit (its readout turns `danger`).
    pub fn clipped(&self, id: SourceId) -> bool {
        self.model.is_clipped(id)
    }

    /// The placeholder of one meter: size it like the meter. It records where it is laid out; the
    /// panel's `Entity<Meters>` paints the meter there.
    pub fn slot(&self, id: SourceId, shape: Shape) -> gpui::Div {
        let slots = self.slots.clone();
        div().relative().flex_none().child(
            canvas(
                move |bounds, _, _| slots.borrow_mut().push((id, shape, bounds)),
                |_, (), _, _| {},
            )
            .absolute()
            .size_full(),
        )
    }
}

impl Drop for Meters {
    fn drop(&mut self) {
        if let Some(switch) = &self.switch {
            switch.set(&self.key, false);
        }
    }
}

impl Render for Meters {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.watch_window(window, cx);
        let this = cx.entity();
        let slots = self.slots.clone();
        // One canvas for the whole panel: it fills its container and paints every meter, once per
        // frame, after the placeholders have recorded where they are.
        div()
            .absolute()
            .size_full()
            .debug_selector(|| "meters".into())
            .child(
                canvas(
                    |_, _, _| (),
                    move |_, (), window, cx: &mut App| {
                        let p = *Palette::global(cx);
                        let meters = this.read(cx);
                        for (id, shape, bounds) in slots.borrow_mut().drain(..) {
                            let slot = Rect::new(
                                f32::from(bounds.origin.x),
                                f32::from(bounds.origin.y),
                                f32::from(bounds.size.width),
                                f32::from(bounds.size.height),
                            );
                            let model = &meters.model;
                            for (rect, tone) in paint_slot(
                                shape,
                                slot,
                                model.levels(id),
                                model.held_peak(id),
                                model.is_clipped(id),
                            ) {
                                window.paint_quad(fill(
                                    Bounds::new(
                                        point(px(rect.x), px(rect.y)),
                                        size(px(rect.w), px(rect.h)),
                                    ),
                                    tone.color(&p),
                                ));
                            }
                        }
                    },
                )
                .size_full(),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn level(source: u32, peak: [f32; 2], rms: [f32; 2]) -> ChannelLevels {
        ChannelLevels {
            source: SourceId(source),
            peak,
            rms,
        }
    }

    fn tones(rects: &[(Rect, Tone)]) -> Vec<Tone> {
        rects.iter().map(|(_, tone)| *tone).collect()
    }

    #[test]
    fn decodes_what_the_engine_encodes() {
        let sent = [
            level(0, [0., -6.], [-12.5, f32::NEG_INFINITY]),
            level(0x0102_0304, [3., -127.], [-200., f32::NAN]),
        ];
        let frame = streamgg_engine::encode_meter_frame(&sent);
        let got = decode_frame(&frame);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].source, STREAM_MIX);
        assert_eq!(got[0].peak, [0., -6.]);
        assert_eq!(got[0].rms, [-12.5, f32::NEG_INFINITY]);
        assert_eq!(got[1].source, SourceId(0x0102_0304));
        // Above full scale clamps to 0 and below -127 is silence.
        assert_eq!(got[1].peak, [0., -127.]);
        assert_eq!(got[1].rms, [f32::NEG_INFINITY, f32::NEG_INFINITY]);
    }

    #[test]
    fn a_frame_of_an_unknown_version_or_a_cut_one_never_gives_wrong_levels() {
        assert!(decode_frame(&[]).is_empty());
        assert!(decode_frame(&[2, 1, 10, 0, 0, 0, 28, 28, 40, 40]).is_empty());
        // Two channels announced, one complete.
        let frame = [1, 2, 10, 0, 0, 0, 28, 28, 40, 40, 11, 0, 0];
        assert_eq!(decode_frame(&frame).len(), 1);
        assert_eq!(streamgg_engine::encode_meter_frame(&[]), [1, 0]);
        assert!(decode_frame(&[1, 0]).is_empty());
    }

    #[test]
    fn formats_db_readouts() {
        assert_eq!(
            [
                format_db(-14.),
                format_db(-0.2),
                format_db(0.),
                format_db(f32::NEG_INFINITY),
                format_db(-91.),
            ],
            ["−14 dB", "0 dB", "0 dB", "−∞ dB", "< −60 dB"]
        );
    }

    #[test]
    fn paints_vertical_meters_from_the_bottom_of_each_slot_and_a_stereo_slot_as_two_bars() {
        let mic = level(1, [-20., -90.], [-30., -30.]);
        let mono = paint_slot(
            Shape::Column,
            Rect::new(10., 20., 8., 100.),
            Some(&mic),
            None,
            false,
        );
        // A well, a half-height level bar standing on the slot's bottom edge, a peak marker.
        assert_eq!(mono[0], (Rect::new(10., 20., 8., 100.), Tone::Well));
        assert_eq!(mono[1], (Rect::new(10., 70., 8., 50.), Tone::Ok));
        assert_eq!(mono[2].1, Tone::Level);
        // The stereo slot has no levels: two empty tracks, 12 px each with a 6 px gap.
        let stereo = paint_slot(
            Shape::Stereo,
            Rect::new(60., 20., 30., 100.),
            None,
            None,
            false,
        );
        assert_eq!(
            stereo,
            [
                (Rect::new(60., 20., 12., 100.), Tone::Track),
                (Rect::new(78., 20., 12., 100.), Tone::Track)
            ]
        );
    }

    #[test]
    fn paints_peaks_in_text_then_pending_then_danger_and_leaves_rows_without_levels_empty() {
        for (peak, expected) in [
            (-20., Tone::Level),
            (-6., Tone::Pending),
            (0., Tone::Danger),
        ] {
            let channel = level(1, [peak, -90.], [-30., -30.]);
            let rects = paint_slot(
                Shape::Row,
                Rect::new(0., 0., 300., 44.),
                Some(&channel),
                None,
                false,
            );
            assert_eq!(rects.last().map(|(_, tone)| *tone), Some(expected));
        }
        let empty = paint_slot(Shape::Row, Rect::new(0., 0., 300., 44.), None, None, false);
        assert_eq!(tones(&empty), [Tone::Track]);
    }

    #[test]
    fn fills_a_loud_level_green_then_yellow_from_minus_20_db_then_red_from_minus_9_db() {
        let loud = level(1, [-1., -90.], [-3., -3.]);
        let rects = paint_slot(
            Shape::Row,
            Rect::new(0., 0., 600., 44.),
            Some(&loud),
            None,
            false,
        );
        // The track, three zones (60 dB over 600 px: 10 px per dB), then the peak marker.
        let round = |(r, tone): (Rect, Tone)| ((r.x.round(), r.y, r.w.round(), r.h), tone);
        assert_eq!(
            rects[1..4].iter().copied().map(round).collect::<Vec<_>>(),
            [
                ((0., 18., 400., 8.), Tone::Ok),
                ((400., 18., 110., 8.), Tone::Pending),
                ((510., 18., 60., 8.), Tone::Danger)
            ]
        );
    }

    #[test]
    fn marks_a_clipped_channel_at_the_loud_end_the_right_of_a_row_and_the_top_of_a_strip() {
        let channel = level(1, [-30., -30.], [-30., -30.]);
        let row = paint_slot(
            Shape::Row,
            Rect::new(0., 0., 300., 44.),
            Some(&channel),
            None,
            true,
        );
        assert_eq!(
            row.last(),
            Some(&(Rect::new(297., 18., 3., 8.), Tone::Danger))
        );
        let column = paint_slot(
            Shape::Column,
            Rect::new(10., 20., 8., 240.),
            Some(&channel),
            None,
            true,
        );
        assert_eq!(
            column.last(),
            Some(&(Rect::new(10., 20., 8., 3.), Tone::Danger))
        );
    }

    #[test]
    fn holds_a_peak_for_a_second_lights_a_clip_for_three_and_calls_a_silent_channel_idle() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut model = MeterModel::default();
        let mic = SourceId(10);

        // Nothing is invented: no frame, no readout.
        assert_eq!(model.readout(mic), None);
        model.frame(&[level(10, [-14., -14.], [-20., -20.])], at(0));
        assert_eq!(model.readout(mic).as_deref(), Some("−14 dB"));

        // A quieter frame within the hold keeps the held peak; after it the peak falls.
        model.frame(&[level(10, [-30., -30.], [-40., -40.])], at(500));
        assert_eq!(model.held_peak(mic), Some(-14.));
        model.frame(&[level(10, [-30., -30.], [-40., -40.])], at(1_200));
        assert_eq!(model.held_peak(mic), Some(-30.));

        // A peak at 0 dBFS lights the clip mark, which holds for three seconds after the last one.
        model.frame(&[level(10, [0., 0.], [-20., -20.])], at(1_300));
        assert!(model.is_clipped(mic));
        assert!(!model.tick(at(2_000)));
        assert!(model.is_clipped(mic));
        // No frame since 1.3 s: idle at 2.05 s (the readout goes), the mark lasts until 4.3 s.
        assert!(model.tick(at(2_050)));
        assert_eq!(model.readout(mic), None);
        assert!(model.active());
        assert!(model.tick(at(4_400)));
        assert!(!model.is_clipped(mic));
        assert!(!model.active());
    }
}
