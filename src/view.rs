// SPDX-License-Identifier: GPL-3.0-only
// Copyright (c) 2026 Jakob Kastelic
//
// The frame the window shows, drawn pixel by pixel, and the plots of the
// three kinds of data the SR835 streams.

use crate::font;
use std::collections::VecDeque;
use std::time::{Duration, Instant};
use sr835::FFT_TOP;
use sr835::convert::{Curves, Reading, log_y, record};
use sr835::stream::{Chunk, Conversions, Pane, PaneType, Spectrum, Waiting};

pub const BACK: u32 = 0x00_00_00;
// The instrument's own colours.
pub const TEXT: u32 = 0xE1_E1_E1;
pub const WHITE: u32 = 0xFF_FF_FF;
pub const DIM: u32 = 0xAA_AA_AA;
pub const CAPTION: u32 = 0x96_96_96;
pub const YELLOW: u32 = 0xDC_C8_00;
/// The border around the active pane.
pub const ACTIVE: u32 = 0x96_96_96;
pub const GRID: u32 = 0x37_37_37;
pub const BAD: u32 = 0xF8_51_49;
pub const MARK: u32 = 0xD2_99_22;
pub const TRACES: [u32; 2] = [0x5A_96_FF, 0x46_E6_8C];

#[derive(Clone, Copy)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub fn has(&self, x: i32, y: i32) -> bool {
        x >= self.x && y >= self.y && x < self.x + self.w && y < self.y + self.h
    }

    fn inset(&self, d: i32) -> Rect {
        Rect { x: self.x + d, y: self.y + d, w: self.w - 2 * d, h: self.h - 2 * d }
    }
}

/// A frame to draw on, pw by ph screen pixels, each 0xRRGGBB.  It is laid
/// out in units of z pixels, w by h of them, so that the text and the
/// controls keep their size on a large screen; the plots' traces are drawn
/// in screen pixels, as finely as the screen shows them.
pub struct Canvas<'a> {
    pub w: i32,
    pub h: i32,
    pub z: i32,
    pw: i32,
    ph: i32,
    px: &'a mut [u32],
}

impl<'a> Canvas<'a> {
    pub fn new(px: &'a mut [u32], pw: i32, ph: i32, z: i32) -> Canvas<'a> {
        px.fill(BACK);
        Canvas { w: (pw + z - 1) / z, h: (ph + z - 1) / z, z, pw, ph, px }
    }

    /// `r`, in units, in screen pixels.
    pub fn phys(&self, r: Rect) -> Rect {
        Rect { x: r.x * self.z, y: r.y * self.z, w: r.w * self.z, h: r.h * self.z }
    }

    pub fn fill(&mut self, r: Rect, c: u32) {
        let p = self.phys(r);
        self.fill_px(p, c);
    }

    /// Fills `r`, in screen pixels.
    fn fill_px(&mut self, r: Rect, c: u32) {
        let (x0, x1) = (r.x.max(0), (r.x + r.w).min(self.pw));
        for y in r.y.max(0)..(r.y + r.h).min(self.ph) {
            if x0 < x1 {
                self.px[(y * self.pw + x0) as usize..(y * self.pw + x1) as usize].fill(c);
            }
        }
    }

    /// A one-pixel stroke from `top` to `bottom`, pixel centres, its left
    /// edge at `x`: the pixels it partly covers take part of its colour,
    /// so that it moves smoothly by less than a pixel.  Only inside `clip`.
    fn stroke(&mut self, x: f32, top: f32, bottom: f32, c: u32, clip: Rect) {
        let (y0, y1) = (top - 0.5, bottom + 0.5);
        let fx = x - x.floor();
        for (xi, wx) in [(x.floor() as i32, 1.0 - fx), (x.floor() as i32 + 1, fx)] {
            if wx < 1.0 / 256.0 || xi < clip.x || xi >= clip.x + clip.w {
                continue;
            }
            for yi in (y0.floor() as i32).max(clip.y)..(y1.ceil() as i32).min(clip.y + clip.h) {
                let cover = (y1.min(yi as f32 + 1.0) - y0.max(yi as f32)).clamp(0.0, 1.0);
                self.blend(xi, yi, c, (wx * cover * 256.0) as u32);
            }
        }
    }

    /// Mixes `a` / 256 of `c` into the pixel at `x, y`, in light rather
    /// than in pixel values, so that a pixel half covered looks half as
    /// bright: each value taken as the square root of its light.
    fn blend(&mut self, x: i32, y: i32, c: u32, a: u32) {
        let a = a.min(256);
        let p = &mut self.px[(y * self.pw + x) as usize];
        let mix = |shift: u32| {
            let (d, s) = ((*p >> shift) & 0xFF, (c >> shift) & 0xFF);
            ((((d * d * (256 - a) + s * s * a) >> 8) as f32).sqrt() as u32).min(255) << shift
        };
        *p = mix(16) | mix(8) | mix(0);
    }

    /// An antialiased line from `a` to `b`, `alpha` / 256 strong, inside
    /// `clip`: a point every pixel along it, each shared out among the
    /// four pixels about it.
    pub fn line(&mut self, a: (f32, f32), b: (f32, f32), c: u32, alpha: u32, clip: Rect) {
        let n = (b.0 - a.0).abs().max((b.1 - a.1).abs()).ceil().max(1.0) as usize;
        for k in 1..=n {
            let t = k as f32 / n as f32;
            let (x, y) = (a.0 + (b.0 - a.0) * t - 0.5, a.1 + (b.1 - a.1) * t - 0.5);
            let (fx, fy) = (x - x.floor(), y - y.floor());
            for (xi, yi, w) in [(0, 0, (1.0 - fx) * (1.0 - fy)), (1, 0, fx * (1.0 - fy)), (0, 1, (1.0 - fx) * fy), (1, 1, fx * fy)] {
                let (px, py) = (x.floor() as i32 + xi, y.floor() as i32 + yi);
                if clip.has(px, py) {
                    self.blend(px, py, c, (w * alpha as f32) as u32);
                }
            }
        }
    }

    /// A line one screen pixel wide at `x`, from `y0` to `y1`, all in
    /// screen pixels.
    fn vline(&mut self, x: i32, y0: i32, y1: i32, c: u32) {
        self.fill_px(Rect { x, y: y0.min(y1), w: 1, h: (y1 - y0).abs() + 1 }, c);
    }

    /// `s` with its top left at `x, y`, each font pixel `size` square.
    pub fn text(&mut self, x: i32, y: i32, size: i32, s: &str, c: u32) {
        for (i, ch) in s.chars().enumerate() {
            let left = x + i as i32 * 6 * size;
            for (row, bits) in font::glyph(ch).iter().enumerate() {
                for col in 0..5 {
                    if bits & (0x10 >> col) != 0 {
                        self.fill(Rect { x: left + col * size, y: y + row as i32 * size, w: size, h: size }, c);
                    }
                }
            }
        }
    }

    pub fn button(&mut self, r: Rect, label: &str, on: bool) {
        self.fill(r, if on { 0x1F_6F_EB } else { 0x33_33_33 });
        self.text(r.x + 8, r.y + (r.h - 14) / 2, 2, label, TEXT);
    }

    /// A plot's frame and its grid, `nx` divisions across and `ny` down,
    /// in lines one screen pixel wide.
    pub fn grid(&mut self, r: Rect, nx: i32, ny: i32) {
        let r = self.phys(r);
        self.fill_px(r, GRID);
        self.fill_px(r.inset(1), BACK);
        for i in 1..nx {
            self.fill_px(Rect { x: r.x + r.w * i / nx, y: r.y + 1, w: 1, h: r.h - 2 }, GRID);
        }
        for i in 1..ny {
            self.fill_px(Rect { x: r.x + 1, y: r.y + r.h * i / ny, w: r.w - 2, h: 1 }, GRID);
        }
    }

    /// The time plots' frame: 5 divisions across, 4 down.
    pub fn frame(&mut self, r: Rect) {
        self.grid(r, 5, 4);
    }
}

/// `v` in engineering notation with six significant digits, so that the
/// digits stay in their places as the value changes.
pub fn eng(v: f64, unit: &str) -> String {
    if !v.is_finite() {
        return format!("{v:>9} {unit}");
    }
    let digits = |v: f64| if v == 0.0 { 0 } else { v.abs().log10().floor() as i32 };
    let quantum = 10f64.powi(digits(v) - 5);
    let v = (v / quantum).round() * quantum;
    let e = (digits(v).div_euclid(3) * 3).clamp(-15, 6);
    let prefix = ["f", "p", "n", "µ", "m", "", "k", "M"][((e + 15) / 3) as usize];
    let m = v / 10f64.powi(e);
    let decimals = (5 - digits(m)).max(0) as usize;
    format!("{m:+9.decimals$} {prefix}{unit}")
}

/// Short engineering notation for axis labels.
fn short(v: f64, unit: &str) -> String {
    eng(v, unit).trim().trim_start_matches('+').to_string()
}

/// The lowest and highest of `v`, with a margin, never an empty range.
fn range(lo: f32, hi: f32) -> (f32, f32) {
    if !(lo.is_finite() && hi.is_finite()) || lo > hi {
        return (-1.0, 1.0);
    }
    let m = ((hi - lo) * 0.05).max(hi.abs().max(lo.abs()) * 1e-6).max(f32::MIN_POSITIVE);
    (lo - m, hi + m)
}

/// Where `v` goes on the plot `r`: a pixel centre, not rounded.
fn to_yf(r: Rect, (lo, hi): (f32, f32), v: f32) -> f32 {
    let f = ((v - lo) / (hi - lo)).clamp(0.0, 1.0);
    (r.y + r.h - 2) as f32 + 0.5 - f * (r.h - 3) as f32
}

/// Traces drawn column by column, each column on a whole pixel: where a
/// column's points span less than a pixel, a line from the last column's
/// middle, antialiased; where they span more, from the lowest to the
/// highest, so that no spike between pixels is lost.  A trace is its lows
/// and its highs, the same slice twice for raw points; NaN marks data
/// that is missing, and the trace breaks there.
fn columns(c: &mut Canvas, r: Rect, scale: (f32, f32), traces: &[(&[f32], &[f32], u32)]) {
    let r = c.phys(r);
    let w = inside(r);
    for &(lows, highs, color) in traces {
        let n = lows.len();
        if n == 0 {
            continue;
        }
        let mut last: Option<f32> = None;
        for col in 0..w {
            let a = col * n / w;
            let b = ((col + 1) * n / w).max(a + 1).min(n);
            if lows[a..b].iter().any(|x| x.is_nan()) {
                last = None;
                continue;
            }
            let lo = lows[a..b].iter().cloned().fold(f32::INFINITY, f32::min);
            let hi = highs[a..b].iter().cloned().fold(f32::NEG_INFINITY, f32::max);
            let (ylo, yhi) = (to_yf(r, scale, lo), to_yf(r, scale, hi));
            let (x, mid) = ((r.x + 1 + col as i32) as f32 + 0.5, (ylo + yhi) / 2.0);
            match last {
                Some(l) if ylo - yhi < 1.0 => c.line((x - 1.0, l), (x, mid), color, 256, r.inset(1)),
                Some(l) => c.stroke(x - 0.5, yhi.min(l), ylo.max(l), color, r.inset(1)),
                None => c.stroke(x - 0.5, yhi, ylo, color, r.inset(1)),
            }
            last = Some(mid);
        }
    }
}

fn axis_labels(c: &mut Canvas, r: Rect, (lo, hi): (f32, f32), unit: &str, x: &str) {
    c.text(r.x + 4, r.y + 4, 1, &short(hi as f64, unit), DIM);
    c.text(r.x + 4, r.y + r.h - 12, 1, &short(lo as f64, unit), DIM);
    c.text(r.x + r.w - (6 * x.chars().count() as i32 + 4), r.y + r.h - 12, 1, x, DIM);
}

/// The columns inside a plot's frame: none for a plot too small to hold
/// any.
fn inside(r: Rect) -> usize {
    (r.w - 2).max(0) as usize
}

/// What part of its data a plot shows: the ranges the mouse wheel set, or
/// where none is set, the plot's own.  The x axis counts in the plot's
/// own units: records, conversions or points.
#[derive(Default)]
pub struct View {
    x: Option<(f64, f64)>,
    y: Option<(f32, f32)>,
    /// Where the plot was last drawn, the pane the pointer acts on in it;
    /// its traces' area, in screen pixels; the ranges it showed and the
    /// most of x it has.
    pub at: Option<Rect>,
    area: Option<Rect>,
    shown: ((f64, f64), (f32, f32)),
    most: (f64, f64),
}

impl View {
    /// The x range to show: `own` unless the wheel set one, within `most`.
    fn x(&mut self, own: (f64, f64), most: (f64, f64)) -> (f64, f64) {
        let (lo, hi) = self.x.unwrap_or(own);
        let w = (hi - lo).min(most.1 - most.0);
        let lo = lo.clamp(most.0, most.1 - w);
        self.most = most;
        self.shown.0 = (lo, lo + w);
        self.shown.0
    }

    /// The y range to show: `own` unless the wheel set one.
    fn y(&mut self, own: (f32, f32)) -> (f32, f32) {
        self.shown.1 = self.y.unwrap_or(own);
        self.shown.1
    }

    /// Where the plot is drawn: `at` the pane the pointer acts on, `area`
    /// its traces' area in screen pixels.
    pub fn drawn(&mut self, at: Rect, area: Rect) {
        (self.at, self.area) = (Some(at), Some(area));
    }

    /// One turn of the wheel at screen pixel `x, y`: in, or out, about the
    /// value under it, which stays under it, across or up and down.
    pub fn wheel(&mut self, x: f64, y: f64, zoom_in: bool, across: bool) {
        let Some(r) = self.area else { return };
        let k = if zoom_in { 0.8 } else { 1.25 };
        if across {
            // As the traces place their columns: one a pixel inside the frame.
            let (lo, hi) = self.shown.0;
            let f = ((x - (r.x + 1) as f64) / inside(r) as f64).clamp(0.0, 1.0);
            let c = lo + f * (hi - lo);
            let w = ((hi - lo) * k).max(4.0).min(self.most.1 - self.most.0);
            self.set_x(c - f * w, w);
        } else {
            // The inverse of to_yf.
            let (lo, hi) = self.shown.1;
            let f = ((((r.y + r.h - 2) as f64 + 0.5 - y) / (r.h - 3) as f64) as f32).clamp(0.0, 1.0);
            let c = lo + f * (hi - lo);
            let w = (hi - lo) * k as f32;
            self.set_y((c - f * w, c - f * w + w));
        }
    }

    /// One turn of the wheel that moves what is shown by a tenth: away
    /// from the user to later or higher, across or up and down.
    pub fn step(&mut self, away: bool, across: bool) {
        let Some(r) = self.at else { return };
        let d = if away { -0.1 } else { 0.1 };
        match across {
            true => self.pan(d * r.w as f64, 0.0),
            false => self.pan(0.0, -d * r.h as f64),
        }
    }

    /// Moves what is shown with the pointer, which moved `dx` or `dy`
    /// pixels.
    pub fn pan(&mut self, dx: f64, dy: f64) {
        let Some(r) = self.at else { return };
        let ((x0, x1), (y0, y1)) = self.shown;
        if dx != 0.0 {
            self.set_x(x0 - dx / r.w as f64 * (x1 - x0), x1 - x0);
        }
        if dy != 0.0 {
            let d = (dy / r.h as f64) as f32 * (y1 - y0);
            self.set_y((y0 + d, y1 + d));
        }
    }

    /// Shows `w` of x from `lo`, as far as there is any, until the next
    /// frame draws it; one turn or move after another builds on it.
    fn set_x(&mut self, lo: f64, w: f64) {
        let lo = lo.clamp(self.most.0, self.most.1 - w);
        self.shown.0 = (lo, lo + w);
        self.x = Some(self.shown.0);
    }

    fn set_y(&mut self, y: (f32, f32)) {
        self.shown.1 = y;
        self.y = Some(y);
    }

    /// The x range the wheel or a drag set, if one did.
    pub fn x_set(&self) -> Option<(f64, f64)> {
        self.x
    }

    /// Back to the plot's own x range.
    pub fn reset_x(&mut self) {
        self.x = None;
    }

    /// The y range the wheel or a drag set, if they did.
    pub fn y_set(&self) -> Option<(f32, f32)> {
        self.y
    }

    pub fn reset_y(&mut self) {
        self.y = None;
    }

    /// Shows values `lo` to `hi` as a quarter of the height, about their
    /// middle.
    pub fn quarter(&mut self, lo: f32, hi: f32) {
        let (mid, span) = ((lo + hi) / 2.0, (hi - lo).max(f32::EPSILON * hi.abs().max(1.0)));
        self.y = Some((mid - 2.0 * span, mid + 2.0 * span));
    }

    /// Back to the plot's own ranges.
    pub fn reset(&mut self) {
        (self.x, self.y) = (None, None);
    }
}

/// Bins the chart keeps over the screen its time base spans, more than it
/// has columns.
const BINS: usize = 16384;
/// The fewest records a screen of the strip chart holds.
const FEWEST: f64 = 20.0;
/// How far behind the newest record the chart's right edge runs, so that it
/// moves with the clock while records come a chunk at a time.
const DELAY: f64 = 0.1;
/// The X-Y plot's trail: the points it keeps, at most this many a second.
const TRAIL: usize = 4096;
const TRAIL_RATE: f64 = 4096.0;

/// The extremes of X and Y over one bin's records.
#[derive(Clone, Copy)]
struct Bin {
    lo: [f32; 2],
    hi: [f32; 2],
    restart: bool,
    /// How many records' time the bin spans.
    n: u64,
}

impl Bin {
    fn merge(&mut self, o: &Bin) {
        self.lo = [self.lo[0].min(o.lo[0]), self.lo[1].min(o.lo[1])];
        self.hi = [self.hi[0].max(o.hi[0]), self.hi[1].max(o.hi[1])];
        self.restart |= o.restart;
    }
}

/// One demodulator's last two screens as bins, each at the index of its
/// first record, and where X + jY has been lately; its time base in an
/// oscilloscope's steps.
pub struct Trace {
    bins: VecDeque<(u64, Bin)>,
    open: Option<(u64, Bin)>,
    per_bin: u64,
    rate: f64,
    /// The record after the newest, as the stream counts and as the chart
    /// counts, which runs on past the stream's 32 bits.
    next: Option<(u32, u64)>,
    heard: Instant,
    /// The chart's right edge, in records, and when it was drawn there.
    head: f64,
    drawn: Instant,
    pub lost: u64,
    /// X + jY lately, the newest last, and the records between two points.
    trail: VecDeque<[f32; 2]>,
    every: u64,
    /// The y range the chart and the X-Y plot are drawn on, and since when
    /// the data fill less than half of it.
    fit: Option<(f32, f32)>,
    slack: Option<Instant>,
    pub view: View,
    /// Which of TIME_DIV the time base is.
    div: usize,
    /// The values' unit and the two traces' names; and whether the X-Y
    /// plot goes beside the chart.
    unit: &'static str,
    names: [&'static str; 2],
    xy: bool,
    /// The next chart with values sets the y range to show them as a
    /// quarter of its height.
    quarter: bool,
}

impl Trace {
    pub fn new() -> Trace {
        Trace {
            bins: VecDeque::new(),
            open: None,
            per_bin: 1,
            rate: 0.0,
            next: None,
            heard: Instant::now(),
            head: 0.0,
            drawn: Instant::now(),
            lost: 0,
            trail: VecDeque::new(),
            every: 1,
            fit: None,
            slack: None,
            view: View::default(),
            div: TRACE_START,
            unit: "V",
            names: ["X", "Y"],
            xy: true,
            quarter: false,
        }
    }

    /// A strip chart of the ADC's codes, A and B, with no X-Y plot.
    fn adc() -> Trace {
        Trace { unit: "", names: ["A", "B"], xy: false, ..Trace::new() }
    }

    /// Starts again for records that come `rate` a second, the time base
    /// kept.
    pub fn rate(&mut self, rate: f64) {
        let (lost, view, div) = (self.lost, std::mem::take(&mut self.view), self.div);
        *self = Trace { unit: self.unit, names: self.names, xy: self.xy, ..Trace::new() };
        (self.lost, self.view, self.div) = (lost, view, div);
        self.per_bin = ((rate * TIME_DIV[div] * DIVS / BINS as f64).round() as u64).max(1);
        self.every = ((rate / TRAIL_RATE).round() as u64).max(1);
        self.rate = rate;
    }

    /// One step of the time base, slower or faster, down to a screen of
    /// FEWEST records.  The records already binned stay: slower, their
    /// bins merge into the wider ones; faster, they stay as wide as they
    /// were, and only new records fill the narrower ones.
    pub fn time_base(&mut self, slower: bool) {
        let fastest = TIME_DIV.iter().position(|&t| t * DIVS * self.rate >= FEWEST).unwrap_or(0);
        self.set_time_base(match slower {
            true => (self.div + 1).min(TIME_DIV.len() - 1),
            false => self.div.saturating_sub(1).max(fastest),
        });
    }

    /// The time base TIME_DIV[div], the records binned kept as
    /// `time_base` keeps them.
    fn set_time_base(&mut self, div: usize) {
        self.div = div;
        let per = ((self.rate * TIME_DIV[self.div] * DIVS / BINS as f64).round() as u64).max(1);
        self.bins.extend(self.open.take());
        if per > self.per_bin {
            let mut wide: VecDeque<(u64, Bin)> = VecDeque::new();
            for (start, b) in self.bins.drain(..) {
                let s = start / per * per;
                match wide.back_mut() {
                    Some((ws, w)) if *ws == s => w.merge(&b),
                    _ => wide.push_back((s, Bin { n: per, ..b })),
                }
            }
            self.bins = wide;
        }
        self.per_bin = per;
    }

    /// The records a screen holds: the time base's, whatever whole number
    /// of records a bin takes.
    fn span(&self) -> f64 {
        match self.rate > 0.0 {
            true => self.rate * TIME_DIV[self.div] * DIVS,
            false => (BINS as u64 * self.per_bin) as f64,
        }
    }

    pub fn add(&mut self, k: &Chunk) {
        self.lost += k.lost as u64;
        // An index behind the last means the stream started again, counting
        // from 0, as it does when it is turned on again or the link was
        // made again: the chart goes on after a break as long as the time
        // without records.
        let (mut at, restart) = match self.next {
            Some((n, at)) if k.index.wrapping_sub(n) < 1 << 31 => (at + k.index.wrapping_sub(n) as u64, k.restart),
            Some((_, at)) => (at + (self.heard.elapsed().as_secs_f64() * self.rate) as u64, true),
            None => (0, k.restart),
        };
        for (i, &[x, y]) in k.records.iter().enumerate() {
            let start = at / self.per_bin * self.per_bin;
            if self.open.is_some_and(|(s, _)| s != start) || (restart && i == 0) {
                self.bins.extend(self.open.take());
            }
            let (_, b) = self.open.get_or_insert((start, Bin { lo: [x, y], hi: [x, y], restart: restart && i == 0, n: self.per_bin }));
            b.lo = [b.lo[0].min(x), b.lo[1].min(y)];
            b.hi = [b.hi[0].max(x), b.hi[1].max(y)];
            if at % self.every == 0 {
                self.trail.push_back([x, y]);
            }
            at += 1;
        }
        while self.trail.len() > TRAIL {
            self.trail.pop_front();
        }
        self.next = Some((k.index.wrapping_add(k.records.len() as u32), at));
        self.heard = Instant::now();
        while self.bins.front().is_some_and(|(s, _)| (s + 2 * self.span() as u64) < at) {
            self.bins.pop_front();
        }
    }

    /// Where the right edge goes now: DELAY behind the newest record as the
    /// clock runs, eased toward that from where it was so that the chart
    /// moves evenly however the chunks come, and never past the newest.
    fn advance(&mut self) -> f64 {
        let newest = self.next.map_or(0, |(_, at)| at) as f64;
        let now = Instant::now();
        let target = match self.rate > 0.0 {
            true => newest + (now - self.heard).as_secs_f64().min(DELAY) * self.rate - DELAY * self.rate,
            false => newest,
        };
        let moved = self.head + (now - self.drawn).as_secs_f64() * self.rate;
        self.head = match (moved - target).abs() < self.span() / 4.0 {
            true => moved + (target - moved) * 0.1,
            false => target,
        }
        .min(newest);
        self.drawn = now;
        self.head
    }

    pub fn draw(&mut self, c: &mut Canvas, r: Rect, name: &str) {
        // The phasor is square, and takes at most a third of the width.
        let side = if self.xy { r.h.min(r.w / 3) } else { -8 };
        let chart = Rect { w: r.w - side - 8, ..r };
        let head = self.advance();
        let span = self.span();
        // A column for each screen pixel across the chart.
        let cols = inside(c.phys(chart));
        if cols == 0 || chart.h < 3 {
            return;
        }
        // The x axis counts records back from the right edge, a screen of
        // the time base.
        let (x0, x1) = (-span, 0.0);
        let (left, width) = (head + x0, x1 - x0);
        let mut lows = [vec![f32::NAN; cols], vec![f32::NAN; cols]];
        let mut highs = lows.clone();
        let mut restarts = Vec::new();
        // Columns on a grid fixed to the records, so that a bin stays in
        // its column as the chart moves a whole column at a time.
        let grid = left / width * cols as f64;
        let col = |at: f64| at / width * cols as f64 - grid.floor();
        for (start, b) in self.bins.iter().chain(self.open.iter()) {
            // Every column the bin's records fall in: one or more.
            let (a, z) = (col(*start as f64).floor(), col((start + b.n) as f64).ceil());
            if *start as f64 > head || z <= 0.0 || a >= cols as f64 {
                continue;
            }
            let a = a.max(0.0) as usize;
            if b.restart {
                restarts.push(a);
            }
            for col in a..(z as usize).clamp(a + 1, cols) {
                for i in 0..2 {
                    lows[i][col] = if lows[i][col].is_nan() { b.lo[i] } else { lows[i][col].min(b.lo[i]) };
                    highs[i][col] = if highs[i][col].is_nan() { b.hi[i] } else { highs[i][col].max(b.hi[i]) };
                }
            }
        }
        let lo = lows.iter().flatten().filter(|v| v.is_finite()).fold(f32::INFINITY, |a, &v| a.min(v));
        let hi = highs.iter().flatten().filter(|v| v.is_finite()).fold(f32::NEG_INFINITY, |a, &v| a.max(v));
        if self.quarter && lo <= hi {
            self.view.quarter(lo, hi);
            self.quarter = false;
        }
        let steady = self.steady(lo, hi);
        let scale = self.view.y(steady);
        let area = c.phys(chart);
        self.view.drawn(chart, area);
        c.frame(chart);
        let pc = c.phys(chart);
        for col in restarts {
            c.vline(pc.x + 1 + col as i32, pc.y + 1, pc.y + pc.h - 2, MARK);
        }
        columns(c, chart, scale, &[(&lows[0], &highs[0], TRACES[0]), (&lows[1], &highs[1], TRACES[1])]);
        axis_labels(c, chart, scale, self.unit, &per_div(TIME_DIV[self.div]));
        c.text(chart.x + 6 * 16, chart.y + 4, 1, name, TEXT);
        c.text(chart.x + 6 * 25, chart.y + 4, 1, self.names[0], TRACES[0]);
        c.text(chart.x + 6 * 27, chart.y + 4, 1, self.names[1], TRACES[1]);
        if !self.xy {
            return;
        }
        if self.lost > 0 {
            c.text(chart.x + 6 * 30, chart.y + 4, 1, &format!("{} records lost", self.lost), BAD);
        }

        // X against Y on the chart's range, the trail fading with age.
        let p = Rect { x: r.x + r.w - side, y: r.y, w: side, h: side };
        c.frame(p);
        let reach = scale.0.abs().max(scale.1.abs());
        let pp = c.phys(p);
        let (cx, cy, s) = ((pp.x + pp.w / 2) as f32, (pp.y + pp.h / 2) as f32, (pp.w - 4) as f32 / 2.0 / reach);
        let n = self.trail.len();
        let mut last: Option<(f32, f32)> = None;
        for (i, &[x, y]) in self.trail.iter().enumerate() {
            let at = (cx + x * s, cy - y * s);
            if let Some(from) = last {
                c.line(from, at, TRACES[0], (32 + 224 * i / n.max(1)) as u32, pp.inset(1));
            }
            last = Some(at);
        }
        c.text(p.x + 4, p.y + 4, 1, &format!("X-Y ±{}", short(reach as f64, "V")), DIM);
    }

    /// The range to draw `lo` to `hi` on: one that changes only when the
    /// data leave it, or fill less than half of it for two seconds, so
    /// that the plot does not jump about with the noise; its ends on
    /// whole divisions of 1, 2 or 5 times a power of ten.
    fn steady(&mut self, lo: f32, hi: f32) -> (f32, f32) {
        if !(lo.is_finite() && hi.is_finite()) {
            return self.fit.unwrap_or((-1.0, 1.0));
        }
        let fits = self.fit.is_some_and(|(a, b)| a <= lo && hi <= b);
        let slack = self.fit.is_some_and(|(a, b)| hi - lo < (b - a) / 2.0);
        let since = *self.slack.get_or_insert_with(Instant::now);
        if !slack {
            self.slack = None;
        }
        if !fits || (slack && since.elapsed() > Duration::from_secs(2)) {
            let (a, b) = range(lo, hi);
            let raw = (b - a) / 4.0;
            let p = 10f32.powf(raw.log10().floor());
            let div = [1.0, 2.0, 5.0, 10.0].into_iter().map(|m| m * p).find(|&d| d >= raw).unwrap_or(10.0 * p);
            self.fit = Some(((a / div).floor() * div, (b / div).ceil() * div));
            self.slack = None;
        }
        self.fit.expect("set")
    }
}

/// The ADC's conversions, shown as an oscilloscope triggered on channel A
/// rising through its mean, the trigger in the middle unless moved.  Fast
/// time bases show the conversions themselves, slow ones each BIN of them
/// as its lowest and highest, so that no spike is lost.
pub struct Scope {
    raw: VecDeque<[i16; 2]>,
    /// The lowest and highest of A and B over each whole BIN of the
    /// conversions, and the BIN being filled.
    bins: VecDeque<[[i16; 2]; 2]>,
    filling: (usize, [[i16; 2]; 2]),
    pub lost: u64,
    view: View,
    /// Which of TIME_DIV the time base is.
    div: usize,
    /// The conversions as a strip chart, for the time bases from ROLL on,
    /// where an oscilloscope stops triggering and rolls.
    roll: Trace,
    /// As a trace's: the next screen with conversions sets the y range.
    quarter: bool,
}

/// The first of TIME_DIV the scope rolls at, 100 ms/div.
const ROLL: usize = 15;

/// Conversions a second, 2^22.
pub const ADC_RATE: f64 = 4_194_304.0;
/// The conversions kept as they are, 0.5 s of them, and as bins, 16 s.
const RAW: usize = 1 << 21;
const BIN: usize = 256;
const KEPT: usize = 1 << 18;
/// An oscilloscope's time bases, per division: 1, 2, 5 times each power
/// of ten from 1 µs to 1 s.
/// Past a second, in seconds, minutes and hours, up to 200 h a division:
/// 1000 h on the screen.
const TIME_DIV: [f64; 38] = [
    1e-6, 2e-6, 5e-6, 1e-5, 2e-5, 5e-5, 1e-4, 2e-4, 5e-4, 1e-3, 2e-3, 5e-3, 1e-2, 2e-2, 5e-2, 0.1, 0.2, 0.5,
    1.0, 2.0, 5.0, 10.0, 20.0, 50.0,
    60.0, 120.0, 300.0, 600.0, 1200.0, 1800.0,
    3600.0, 7200.0, 18000.0, 36000.0, 72000.0, 180000.0, 360000.0, 720000.0,
];
/// The strip chart's time base at the start, 1 s/div.
const TRACE_START: usize = 18;

/// A time base as an oscilloscope writes it: 50 ms/div, 2 min/div, 5 h/div.
fn per_div(t: f64) -> String {
    match t {
        t if t >= 3600.0 => format!("{} h/div", t / 3600.0),
        t if t >= 60.0 => format!("{} min/div", t / 60.0),
        t => {
            let (m, unit) = short(t, "s").split_once(' ').map(|(m, u)| (m.to_string(), u.to_string())).expect("a number and its unit");
            format!("{} {unit}/div", m.trim_end_matches('0').trim_end_matches('.'))
        }
    }
}
/// Divisions across the plot, as `Canvas::frame` draws them.
const DIVS: f64 = 5.0;

impl Scope {
    pub fn new() -> Scope {
        let filling = (0, [[i16::MAX; 2], [i16::MIN; 2]]);
        let mut roll = Trace::adc();
        roll.rate(ADC_RATE);
        Scope { raw: VecDeque::new(), bins: VecDeque::new(), filling, lost: 0, view: View::default(), div: 6, roll, quarter: true }
    }

    /// The view on the screen: the strip chart's while it rolls.
    pub fn view(&mut self) -> &mut View {
        if self.div >= ROLL { &mut self.roll.view } else { &mut self.view }
    }

    /// Sets the y range once, when the screen next has conversions, to
    /// show them as a quarter of its height.
    pub fn fit(&mut self) {
        self.quarter = true;
        self.roll.quarter = true;
    }

    pub fn add(&mut self, k: &Conversions) {
        self.lost += k.lost as u64;
        if k.lost > 0 || k.restart {
            self.raw.clear();
            self.bins.clear();
            self.filling.0 = 0;
        }
        for &ab in &k.ab {
            self.raw.push_back(ab);
            let (n, [lo, hi]) = &mut self.filling;
            if *n == 0 {
                (*lo, *hi) = (ab, ab);
            }
            for i in 0..2 {
                lo[i] = lo[i].min(ab[i]);
                hi[i] = hi[i].max(ab[i]);
            }
            *n += 1;
            if *n == BIN {
                self.bins.push_back([*lo, *hi]);
                *n = 0;
            }
        }
        while self.raw.len() > RAW {
            self.raw.pop_front();
        }
        while self.bins.len() > KEPT {
            self.bins.pop_front();
        }
        if self.div >= ROLL {
            let records = k.ab.iter().map(|ab| [f32::from(ab[0]), f32::from(ab[1])]).collect();
            self.roll.add(&Chunk { demod: 0, restart: k.restart, index: k.index, lost: k.lost, records });
        }
    }

    /// One step of the time base, slower or faster.  From ROLL on the
    /// strip chart takes the conversions, starting afresh when the scope
    /// starts rolling.
    pub fn time_base(&mut self, slower: bool) {
        let was = self.div;
        self.div = match slower {
            true => (self.div + 1).min(TIME_DIV.len() - 1),
            false => self.div.saturating_sub(1),
        };
        if self.div >= ROLL && was < ROLL {
            self.roll.rate(ADC_RATE);
        }
        self.roll.set_time_base(self.div);
        self.view.x = None;
    }

    pub fn draw(&mut self, c: &mut Canvas, r: Rect) {
        if self.div >= ROLL {
            return self.roll.draw(c, r, "ADC codes");
        }
        c.frame(r);
        let cols = inside(c.phys(r));
        let area = c.phys(r);
        // The x axis counts conversions from the trigger.
        let width = TIME_DIV[self.div] * DIVS * ADC_RATE;
        let (x0, x1) = self.view.x((-width / 2.0, width / 2.0), (-width, width));
        let shown = match cols > 0 && width / cols as f64 <= BIN as f64 {
            true => shown(self.raw.len(), |i| [self.raw[i]; 2], x0, x1),
            false => shown(self.bins.len(), |i| self.bins[i], x0 / BIN as f64, x1 / BIN as f64),
        };
        if let Some([a_lo, a_hi, b_lo, b_hi]) = shown.as_ref().filter(|_| self.quarter) {
            let lo = a_lo.iter().chain(b_lo).fold(f32::INFINITY, |a, &v| a.min(v));
            let hi = a_hi.iter().chain(b_hi).fold(f32::NEG_INFINITY, |a, &v| a.max(v));
            self.view.quarter(lo, hi);
            self.quarter = false;
        }
        let scale = self.view.y((-32768.0, 32767.0));
        self.view.drawn(r, area);
        if let Some([a_lo, a_hi, b_lo, b_hi]) = &shown {
            columns(c, r, scale, &[(a_lo, a_hi, TRACES[0]), (b_lo, b_hi, TRACES[1])]);
        }
        c.text(r.x + 4, r.y + 4, 1, &format!("{:.0}", scale.1), DIM);
        c.text(r.x + 4, r.y + r.h - 12, 1, &format!("{:.0}", scale.0), DIM);
        let x = per_div(TIME_DIV[self.div]);
        c.text(r.x + r.w - 6 * x.chars().count() as i32 - 4, r.y + r.h - 12, 1, &x, DIM);
        c.text(r.x + 6 * 10, r.y + 4, 1, "ADC codes", TEXT);
        c.text(r.x + 6 * 22, r.y + 4, 1, "A", TRACES[0]);
        c.text(r.x + 6 * 24, r.y + 4, 1, "B", TRACES[1]);
        match (&shown, self.lost) {
            (None, _) => c.text(r.x + 6 * 28, r.y + 4, 1, "waiting for a screen of conversions", DIM),
            (_, 0) => {}
            (_, lost) => c.text(r.x + 6 * 28, r.y + 4, 1, &format!("{lost} conversions lost"), BAD),
        }
    }

}

/// A's and B's lows and highs from `x0` to `x1` points about the latest
/// trigger among `n` points, `point(i)` the lowest and highest of A and B
/// at the i-th; none until there are enough.  With no crossing, the newest
/// points.
fn shown(n: usize, point: impl Fn(usize) -> [[i16; 2]; 2], x0: f64, x1: f64) -> Option<[Vec<f32>; 4]> {
    let (before, after) = ((-x0).ceil().max(0.0) as usize, x1.ceil().max(1.0) as usize);
    if n < before + after + 1 {
        return None;
    }
    let a = |i: usize| {
        let p = point(i);
        (p[0][0] as f64 + p[1][0] as f64) / 2.0
    };
    let recent = (2 * (before + after)).min(n);
    let mean = (n - recent..n).map(a).sum::<f64>() / recent as f64;
    // The latest rising crossing with enough on both sides, sought no
    // further back than two screens.
    let last = n - after;
    let trigger = (before.max(1)..=last).rev().take(2 * (before + after)).find(|&i| a(i - 1) < mean && a(i) >= mean).unwrap_or(last);
    let from = (trigger as f64 + x0).max(0.0) as usize;
    let to = ((trigger as f64 + x1) as usize).clamp(from + 1, n);
    let take = |which: usize, ch: usize| (from..to).map(|i| point(i)[which][ch] as f32).collect();
    Some([take(0, 0), take(1, 0), take(0, 1), take(1, 1)])
}

/// The newest spectrum: powers and the cross spectrum's magnitude in dB
/// relative to 1 V², a time record in volts.
/// Where the last spectrum drawn spread its x axis over the plot, and
/// where its markers' triangles stand: each marker's number and the tip.
pub struct Placed {
    pub r: Rect,
    first: f64,
    end: f64,
    pub marks: Vec<(usize, i32, i32)>,
}

impl Placed {
    /// The frequency (or time) at `x`, within what is shown.
    pub fn at(&self, x: i32) -> f64 {
        let f = ((x - self.r.x - 1) as f64 / inside(self.r) as f64).clamp(0.0, 1.0);
        self.first + f * (self.end - self.first)
    }

    /// The marker whose triangle or number is nearest `x, y`, if one is
    /// within `near` of them.
    pub fn marker(&self, x: i32, y: i32, near: i32) -> Option<usize> {
        let d = |&&(_, mx, my): &&(usize, i32, i32)| (mx - x).abs().max(my - 20 - y).max(y - my);
        self.marks.iter().filter(|m| d(m) <= near).min_by_key(d).map(|m| m.0)
    }
}

/// A marker's triangle, its tip at `x, y` and its number above.
fn triangle(c: &mut Canvas, x: i32, y: i32, n: usize, color: u32) {
    for k in 0..7 {
        c.fill(Rect { x: x - k, y: y - 1 - k, w: 2 * k + 1, h: 1 }, color);
    }
    c.text(x - 5, y - 26, 2, &n.to_string(), WHITE);
}

/// The instrument's waterfall settings: the spectra kept; the spectra in
/// 3-D, their skew in degrees and their height as a fraction of the plot;
/// and the fraction of the scale drawn as background.
#[derive(Clone, Default)]
pub struct WfSet {
    pub depth: usize,
    pub traces: usize,
    pub skew: f64,
    pub height: f64,
    pub floor: f64,
    /// Write the age of the oldest row shown, at the bottom left.
    pub stamp: bool,
}

/// The last spectra, newest first, as the waterfall shows them: when each
/// came, its first frequency and spacing, and its levels in dB.
#[derive(Default)]
pub struct Waterfall {
    rows: VecDeque<(Instant, f64, f64, Vec<f32>)>,
}

/// The spectra the instrument keeps for its waterfall.
const WF_KEPT: usize = 256;

impl Waterfall {
    /// Keeps curve `at` of the upper pane as the plot draws it, on a log
    /// axis with `log`.
    pub fn add(&mut self, c: &Curves, at: usize, log: bool) {
        let (Some(y), None) = (c.y.get(at), &c.xs) else { return };
        let v = y.iter().map(|&v| if log { v.log10() } else { v }).collect();
        self.rows.push_front((Instant::now(), c.x0, c.step, v));
        self.rows.truncate(WF_KEPT);
    }

    pub fn clear(&mut self) {
        self.rows.clear();
    }
}

/// A level's color on the scale: black at the bottom through blue, cyan,
/// yellow and red to white at the top; the scale's bottom `floor` drawn as
/// background, the rest colored over what remains.
fn heat(f: f32, floor: f32) -> Option<u32> {
    const STOPS: [[f32; 3]; 6] = [[0.0, 0.0, 0.0], [0.0, 0.0, 255.0], [0.0, 255.0, 255.0], [255.0, 255.0, 0.0], [255.0, 0.0, 0.0], [255.0, 255.0, 255.0]];
    let t = (f - floor) / (1.0 - floor);
    if !(t > 0.0) {
        return None;
    }
    let x = t.min(1.0) * 5.0;
    let (k, u) = ((x as usize).min(4), x - (x as usize).min(4) as f32);
    let c = |j: usize| (STOPS[k][j] + u * (STOPS[k + 1][j] - STOPS[k][j])) as u32;
    Some(c(0) << 16 | c(1) << 8 | c(2))
}

/// A row's highest level over `lo..hi` Hz, where it has data.
fn level(row: &(Instant, f64, f64, Vec<f32>), lo: f64, hi: f64) -> Option<f32> {
    let (_, f0, step, v) = row;
    let i = ((lo - f0) / step).floor().max(0.0) as usize;
    let j = (((hi - f0) / step).ceil().max(0.0) as usize).min(v.len());
    (i < j).then(|| v[i..j].iter().cloned().fold(f32::NEG_INFINITY, f32::max))
}

/// The rows as the instrument's waterfall draws them in `r`: the newest
/// at the top, the spectra kept sharing the height, their ages down the
/// left.
fn rows(c: &mut Canvas, r: Rect, wf: &Waterfall, set: &WfSet, (first, end): (f64, f64), (lo, hi): (f32, f32)) {
    c.frame(r);
    let (w, depth) = (inside(r), set.depth.max(2) as i32);
    let f = |k: usize| first + k as f64 / w as f64 * (end - first);
    for (k, row) in wf.rows.iter().take(depth as usize).enumerate() {
        let (y0, y1) = (r.y + 1 + k as i32 * (r.h - 2) / depth, r.y + 1 + (k as i32 + 1) * (r.h - 2) / depth);
        for col in 0..w {
            let color = level(row, f(col), f(col + 1)).and_then(|v| heat((v - lo) / (hi - lo), set.floor as f32));
            if let Some(color) = color {
                c.fill(Rect { x: r.x + 1 + col as i32, y: y0, w: 1, h: (y1 - y0).max(1) }, color);
            }
        }
    }
    stamp(c, r, wf, set, depth as usize);
}

/// With the pane's timestamp on, the age of the oldest of the `n` rows
/// shown, at the bottom left, as the panel writes it.
fn stamp(c: &mut Canvas, r: Rect, wf: &Waterfall, set: &WfSet, n: usize) {
    if let Some(row) = wf.rows.iter().take(n).last().filter(|_| set.stamp) {
        let age = eng(row.0.elapsed().as_secs_f64(), "s");
        c.text(r.x + 3, r.y + r.h - 17, 2, &format!("\u{2212}{}", age.trim().trim_start_matches('+')), TEXT);
    }
}

/// The last spectra in perspective, each a line colored by its level: the
/// newest at the front, each older one a step up and to the right and
/// fainter, a nearer line hiding what lies behind it.
fn perspective(c: &mut Canvas, r: Rect, wf: &Waterfall, set: &WfSet, (first, end): (f64, f64), (lo, hi): (f32, f32)) {
    c.frame(r);
    let n = set.traces.clamp(2, 100).min(wf.rows.len());
    if n == 0 {
        return;
    }
    let tall = (r.h - 2) as f64 * set.height.clamp(0.1, 0.9);
    let dy = ((r.h - 2) as f64 - tall) / n as f64;
    let dx = dy * set.skew.to_radians().tan();
    let w = ((inside(r) as f64 - dx * (n - 1) as f64).max(2.0)) as usize;
    let f = |k: usize| first + k as f64 / w as f64 * (end - first);
    // The highest point drawn in each screen column so far.
    let mut horizon = vec![i32::MAX; inside(r)];
    for (k, row) in wf.rows.iter().take(n).enumerate() {
        let (x0, base) = (r.x + 1 + (k as f64 * dx) as i32, (r.y + r.h - 2) as f64 - k as f64 * dy);
        let fade = 1.0 - 0.7 * k as f32 / n as f32;
        let mut last: Option<i32> = None;
        for col in 0..w {
            let Some(v) = level(row, f(col), f(col + 1)) else {
                last = None;
                continue;
            };
            let t = ((v - lo) / (hi - lo)).clamp(0.0, 1.0);
            let up = ((t - set.floor as f32) / (1.0 - set.floor as f32)).max(0.0);
            let y = (base - up as f64 * tall) as i32;
            let color = heat(t, set.floor as f32).unwrap_or(GRID);
            let faded = [16, 8, 0].iter().fold(0, |a, &s| a | ((((color >> s) & 0xFF) as f32 * fade) as u32) << s);
            let x = x0 + col as i32;
            let Some(h) = horizon.get_mut((x - r.x - 1) as usize) else { continue };
            let (top, bottom) = match last {
                Some(l) => (y.min(l), y.max(l)),
                None => (y, y),
            };
            let bottom = bottom.min(*h - 1);
            if top <= bottom {
                c.fill(Rect { x, y: top, w: 1, h: bottom - top + 1 }, faded);
            }
            *h = (*h).min(top);
            last = Some(y);
        }
    }
    stamp(c, r, wf, set, n);
}

/// What FFT mode's plot shows: the newest spectrum and the spectra lost;
/// the analyzer's markers, unit, and the frequencies it shows, which the
/// points may reach beyond; and the waterfall's spectra and settings.
/// The panel's message on the top row of the plot `r`, and a block's
/// countdown in its lower right corner: the seconds left over a line that
/// grows with the share gathered, the line as long as the block's whole
/// count so that neither moves as it goes down.
pub fn waiting(c: &mut Canvas, r: Rect, w: &Waiting) {
    // The messages are joined on the top row; while a block is gathered
    // its countdown stands for those that say the plot waits.
    let shown: Vec<&str> = w.messages.iter().map(String::as_str).filter(|m| w.gather.is_none() || !m.starts_with("Waiting")).collect();
    let note = shown.join("  \u{b7}  ");
    if !note.is_empty() {
        let width = 12 * note.chars().count() as i32 + 12;
        let x = r.x + (r.w - width).max(0) / 2;
        c.fill(Rect { x, y: r.y + 2, w: width, h: 22 }, BACK);
        c.text(x + 6, r.y + 6, 2, &note, WHITE);
    }
    if let Some((share, block)) = w.gather {
        let secs = |t: f64| format!("{t:.1} s");
        let full = 12 * secs(block).chars().count() as i32;
        let left = secs((1.0 - share) * block);
        let (x, y) = (r.x + r.w - full - 10, r.y + r.h - 40);
        c.text(x + full - 12 * left.chars().count() as i32, y, 2, &left, DIM);
        c.fill(Rect { x, y: y + 18, w: (full as f64 * share).round() as i32, h: 2 }, DIM);
    }
}

pub struct Analyzed<'a> {
    pub s: &'a Spectrum,
    pub pane: &'a Pane,
    pub curves: &'a Result<Curves, String>,
    pub readings: &'a [Reading],
    pub wf: &'a Waterfall,
}

/// The panes' rectangles in `whole`, top down, 4 units apart, sharing its
/// height in the ratio of their sizes.
pub fn stack(whole: Rect, sizes: &[f64]) -> Vec<Rect> {
    let gaps = 4 * (sizes.len() as i32 - 1);
    let total: f64 = sizes.iter().sum();
    let mut y = whole.y;
    sizes
        .iter()
        .enumerate()
        .map(|(i, &size)| {
            let h = match i + 1 == sizes.len() {
                true => whole.y + whole.h - y,
                false => ((whole.h - gaps) as f64 * size / total).round() as i32,
            };
            let r = Rect { y, h, ..whole };
            y += h + 4;
            r
        })
        .collect()
}

/// One pane of the analyzer's plot as the instrument draws it: a curve
/// with its markers and their readings at its top right, a waterfall, or
/// a 3-D view.
/// A measurement of both inputs together, the panel's amber.
const BOTH: u32 = 0xF0_BE_3C;

/// The colours of a pane's curves: each input's own in every pane, A's
/// and B's as the lock-in's demodulators, and amber for a measurement of
/// both inputs together.
fn curve_colors(p: &Pane) -> [u32; 2] {
    match p.inputs.as_str() {
        "A" => [TRACES[0]; 2],
        "B" => [TRACES[1]; 2],
        "AB" => TRACES,
        _ => [BOTH; 2],
    }
}

pub fn pane(c: &mut Canvas, r: Rect, view: &mut View, an: &Analyzed) -> Placed {
    let Analyzed { s, pane, curves, readings: marks, wf } = *an;
    let log_y = log_y(pane);
    // Why the pane has no points: the converter's reason, or points the
    // plot cannot place.
    let why = match curves {
        Ok(c) if c.xs.is_some() => Some("blitscope does not draw segmented spectra yet"),
        Ok(_) => None,
        Err(e) => Some(e.as_str()),
    };
    let curves = curves.as_ref().ok().filter(|c| c.xs.is_none());
    let record = record(pane);
    let mut traces: Vec<Vec<f32>> = Vec::new();
    // The x axis is in Hz (seconds on a record), over what the analyzer
    // can show, so that the view may reach past the points that came.
    let (mut f0, mut step) = (s.f0, s.step);
    if let Some(cv) = curves {
        let log = |v: f32| if log_y { v.log10() } else { v };
        traces = cv.y.iter().map(|c| c.iter().map(|&v| log(v)).collect()).collect();
        (f0, step) = (cv.x0, cv.step);
    }
    let points = traces.first().map_or(0, |t| t.len());
    let measured = (f0, f0 + step * points as f64);
    let (own, most) = match record {
        false => (pane.x_shown, (0.0, FFT_TOP)),
        true => (measured, measured),
    };
    let (first, end) = view.x(own, most);
    let index = |f: f64| ((f - f0) / step).clamp(0.0, points as f64);
    let (a, z) = (index(first).floor() as usize, index(end).ceil() as usize);
    let (lo, hi) = traces.iter().flat_map(|t| &t[a..z.max(a)]).filter(|v| v.is_finite()).fold((f32::INFINITY, f32::NEG_INFINITY), |(a, b), &v| (a.min(v), b.max(v)));
    // The instrument's scale, once it has laid the pane out; else one
    // that fits the points shown.
    let scale = match pane.scale {
        Some((lo, hi)) if log_y => (lo.log10(), hi.log10()),
        Some(r) => r,
        None => {
            let (lo, hi) = range(lo, hi);
            (lo as f64, hi as f64)
        }
    };
    let scale = view.y((scale.0 as f32, scale.1 as f32));
    view.drawn(r, c.phys(r));
    let mut placed = Placed { r, first, end, marks: Vec::new() };
    let [depth, traces_3d, skew, height, floor] = pane.waterfall;
    let set = WfSet { depth: depth as usize, traces: traces_3d as usize, skew, height: height / 100.0, floor: floor / 100.0, stamp: pane.stamp };
    match pane.kind {
        PaneType::Waterfall => {
            rows(c, r, wf, &set, (first, end), scale);
            return placed;
        }
        PaneType::Perspective => {
            perspective(c, r, wf, &set, (first, end), scale);
            return placed;
        }
        PaneType::Curve => c.grid(r, 10, pane.divisions as i32),
    }
    // A column for each screen pixel across the plot.
    let w = inside(c.phys(r));
    let colors = curve_colors(pane);
    for (t, &color) in traces.iter().zip(&colors) {
        // Each column's lowest and highest of the points under it, or of
        // the one it lies on.
        let (mut lows, mut highs) = (vec![f32::NAN; w], vec![f32::NAN; w]);
        for col in 0..w {
            let f = |k: usize| first + k as f64 / w as f64 * (end - first);
            let (i, j) = (index(f(col)).floor() as usize, (index(f(col + 1)).ceil() as usize).min(points));
            if i < j && ((f(col) - f0) / step) < points as f64 && f(col + 1) >= f0 {
                lows[col] = t[i..j].iter().cloned().fold(f32::INFINITY, f32::min);
                highs[col] = t[i..j].iter().cloned().fold(f32::NEG_INFINITY, f32::max);
            }
        }
        columns(c, r, scale, &[(&lows, &highs, color)]);
    }
    if let Some(why) = why.filter(|w| !w.is_empty()) {
        let w = 12 * why.chars().count() as i32;
        c.text(r.x + (r.w - w) / 2, r.y + r.h / 2 - 7, 2, why, YELLOW);
    }
    let (x_unit, per) = if record { ("s", 1.0) } else { (pane.x_unit.as_str(), pane.x_per_hz) };
    let mut table = Vec::new();
    for m in marks {
        let i = ((m.at - f0) / step).round();
        if (first..end).contains(&m.at) && (0.0..points as f64).contains(&i) {
            let x = r.x + 1 + ((m.at - first) / (end - first) * inside(r) as f64) as i32;
            let y = to_yf(r, scale, traces[m.curve][i as usize]) as i32;
            triangle(c, x, y, m.n, colors[m.curve.min(1)]);
            placed.marks.push((m.n, x, y));
        }
        table.push(reading(m, pane.markers[m.n - 1].relative, &pane.y_unit, x_unit, per));
    }
    readings(c, r, &table);
    placed
}

/// `v` in engineering notation of `unit`, four significant digits, as
/// the panel writes a marker's place; a level in dB takes no prefix.
fn eng4(v: f64, unit: &str) -> String {
    if !v.is_finite() {
        return "---".into();
    }
    let e = if v == 0.0 || unit.starts_with("dB") { 0 } else { ((v.abs().log10() / 3.0).floor() as i32).clamp(-4, 3) };
    let m = v / 10f64.powi(3 * e);
    let decimals = 3 - (m.abs().max(1.0).log10().floor() as usize).min(3);
    let prefix = ["p", "n", "µ", "m", "", "k", "M", "G"][(e + 4) as usize];
    format!("{m:.decimals$} {prefix}{unit}").replace('-', "−")
}

/// `v` to three significant digits, as the panel writes a marker's value.
fn three(v: f64) -> String {
    let d = if v == 0.0 { 2 } else { (2 - v.abs().log10().floor() as i32).clamp(0, 6) as usize };
    format!("{v:.d$}").replace('-', "−")
}

/// A marker's reading, the `line`th at the top right of the plot `r`, as
/// the panel writes it: its number and place on the left, its value and
/// unit flush right, or a dash off the frequencies shown.
/// The markers' readings at the top right of `r` as the panel lays them
/// out: a table on black, each row's position in one column and its value
/// ending at the right.
pub fn readings(c: &mut Canvas, r: Rect, rows: &[(String, String)]) {
    if rows.is_empty() {
        return;
    }
    let width = |t: &String| 12 * t.chars().count() as i32;
    let w0 = rows.iter().map(|(p, _)| width(p)).max().unwrap_or(0);
    let w1 = rows.iter().map(|(_, v)| width(v)).max().unwrap_or(0);
    let x = r.x + r.w - 8;
    let wide = w0 + 24 + w1;
    c.fill(Rect { x: x - wide - 6, y: r.y + 1, w: wide + 13, h: 20 * rows.len() as i32 + 12 }, BACK);
    for (line, (place, val)) in rows.iter().enumerate() {
        let y = r.y + 8 + 20 * line as i32;
        c.text(x - wide, y, 2, place, WHITE);
        c.text(x - width(val), y, 2, val, WHITE);
    }
}

/// A marker's reading: its position and its value; relative to marker
/// `relative` (9 the offset point), the differences.  `per` converts its
/// frequency to `x_unit`.
pub fn reading(m: &Reading, relative: u8, unit: &str, x_unit: &str, per: f64) -> (String, String) {
    match m.difference {
        Some((dx, dv)) => {
            let against = if relative == 9 { "O".to_string() } else { relative.to_string() };
            // Off the frequencies shown, either has no value.  Two levels
            // in a dB unit differ by plain dB.
            let unit = if unit.starts_with("dB") { "dB" } else { unit };
            let val = if dv.is_finite() { format!("{} {unit}", three(dv)) } else { "—".into() };
            (format!("{}−{against}:  {}", m.n, eng4(dx * per, x_unit)), val)
        }
        None => {
            let v: Vec<String> = m.values.iter().filter(|v| v.is_finite()).map(|&v| three(v)).collect();
            let val = match v.len() == m.values.len() && !v.is_empty() {
                true => format!("{} {unit}", v.join(" / ")),
                false => "—".into(),
            };
            (format!("{}:  {}", m.n, eng4(m.at * per, x_unit)), val)
        }
    }
}
