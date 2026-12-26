// Ink layer: hand-drawn marks and handwriting written straight onto the desktop, with no box behind them.
// Strokes draw on like a pen, text writes itself letter by letter with a sparkle at the pen tip, and each line of
// text picks dark or light ink from the brightness of the screen under it.

use std::f32::consts::PI;
use std::time::Instant;

use windows::core::PCWSTR;
use windows::Win32::Foundation::SIZE;
use windows::Win32::Graphics::Gdi::{
    GetTextExtentExPointW, GetTextExtentPoint32W, SelectObject, TextOutW, HDC, HFONT,
};

use crate::desktop::overlay::{
    blend_over, compute_target_rect, ease_out_cubic, rounded_box_sdf, Anchor, Canvas, CaptionKind,
    DpiMetrics,
};

pub(crate) type Rgb = (f32, f32, f32);
pub(crate) type Pt = (f32, f32);

const DARK_INK: Rgb = (28.0, 28.0, 34.0);
const LIGHT_INK: Rgb = (252.0, 250.0, 245.0);
const LIGHT_BACKDROP: f32 = 0.55; // mean luma (0..1) above which text is written in dark ink
const PEN_SPEED: f32 = 1100.0; // stroke draw-on speed, px/s at 96 DPI
const WRITE_CPS: f32 = 40.0; // letters written per second
const CATCH_UP_CHARS: f32 = 60.0; // further behind than this, writing speeds up so it never lags a long reply
const FADE_S: f32 = 0.4;
const SPARK_LIFE: f32 = 0.7;
const MAX_SPARKS: usize = 160;
const DIM_ALPHA: f32 = 0.55;
const POINTER_CYCLE: f32 = 2.4;
const STEP_STAGGER: f32 = 0.25;
pub(crate) const REPLY_LINES: usize = 4;
pub(crate) const LABEL_LINES: usize = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Shape {
    Text,
    Circle,
    Arrow,
    Underline,
    Box,
    Highlight,
    Spotlight,
    Steps,
    Pointer,
    Tick,
    Cross,
    Bracket,
    Freehand,
}

impl Shape {
    pub(crate) fn parse(s: &str) -> Option<Self> {
        Some(match s.trim().to_ascii_lowercase().as_str() {
            "text" => Self::Text,
            "circle" => Self::Circle,
            "arrow" => Self::Arrow,
            "underline" => Self::Underline,
            "box" => Self::Box,
            "highlight" => Self::Highlight,
            "spotlight" => Self::Spotlight,
            "steps" => Self::Steps,
            "pointer" => Self::Pointer,
            "tick" => Self::Tick,
            "cross" => Self::Cross,
            "bracket" => Self::Bracket,
            "freehand" => Self::Freehand,
            _ => return None,
        })
    }

    fn default_rgb(self) -> Rgb {
        match self {
            Self::Underline => (255.0, 183.0, 3.0),
            Self::Highlight => (255.0, 224.0, 102.0),
            Self::Box => (42.0, 157.0, 143.0),
            Self::Tick => (46.0, 160.0, 67.0),
            Self::Bracket => (124.0, 92.0, 196.0),
            _ => (230.0, 57.0, 70.0),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Place {
    Above,
    Below,
    Right,
}

#[derive(Clone, Debug)]
pub(crate) struct Stroke {
    pts: Vec<Pt>,
    width: f32,
    rgb: Rgb,
    opacity: f32,
    halo: bool,
    t0: f32,
    dur: f32,
}

#[derive(Clone, Debug)]
pub(crate) enum Prim {
    Stroke(Stroke),
    Dim { rect: [f32; 4], t0: f32 },
    Badge { c: Pt, r: f32, rgb: Rgb, n: u32, t0: f32 },
    Pointer { to: Pt, rgb: Rgb },
}

#[derive(Clone, Debug)]
pub(crate) struct Built {
    pub(crate) prims: Vec<Prim>,
    pub(crate) label_at: Option<(Pt, Place)>,
    pub(crate) end_t: f32, // when the strokes are done and a label starts writing
}

// Lays strokes end to end in time, like one pen drawing them in order.
struct Pen {
    t: f32,
    s: f32,
    rgb: Rgb,
    prims: Vec<Prim>,
}

impl Pen {
    fn stroke(&mut self, pts: Vec<Pt>, width: f32, opacity: f32, halo: bool) {
        if pts.is_empty() {
            return;
        }
        let dur = (poly_len(&pts) / (PEN_SPEED * self.s)).clamp(0.12, 0.7);
        self.prims.push(Prim::Stroke(Stroke { pts, width, rgb: self.rgb, opacity, halo, t0: self.t, dur }));
        self.t += dur + 0.04;
    }

    fn line(&mut self, pts: Vec<Pt>) {
        let w = 3.5 * self.s;
        self.stroke(pts, w, 1.0, true);
    }
}

fn poly_len(pts: &[Pt]) -> f32 {
    pts.windows(2).map(|w| dist(w[0], w[1])).sum()
}

fn dist(a: Pt, b: Pt) -> f32 {
    ((b.0 - a.0).powi(2) + (b.1 - a.1).powi(2)).sqrt()
}

fn lerp(a: Pt, b: Pt, t: f32) -> Pt {
    (a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t)
}

fn quad(p0: Pt, p1: Pt, p2: Pt, n: usize) -> Vec<Pt> {
    (0..=n)
        .map(|i| {
            let t = i as f32 / n as f32;
            lerp(lerp(p0, p1, t), lerp(p1, p2, t), t)
        })
        .collect()
}

fn cubic(p0: Pt, p1: Pt, p2: Pt, p3: Pt, n: usize) -> Vec<Pt> {
    (0..=n)
        .map(|i| {
            let t = i as f32 / n as f32;
            let a = lerp(lerp(p0, p1, t), lerp(p1, p2, t), t);
            let b = lerp(lerp(p1, p2, t), lerp(p2, p3, t), t);
            lerp(a, b, t)
        })
        .collect()
}

// A loose, slightly spiralling loop that overshoots its start, the way a hand circles something.
fn ellipse_loop(c: Pt, rx: f32, ry: f32) -> Vec<Pt> {
    let n = 72;
    let start = -0.6 * PI;
    let sweep = 2.0 * PI * 1.08;
    (0..=n)
        .map(|i| {
            let u = i as f32 / n as f32;
            let th = start + sweep * u;
            let k = 1.0 + 0.035 * (3.0 * th + 0.7).sin() + 0.06 * u;
            (c.0 + rx * k * th.cos(), c.1 + ry * k * th.sin())
        })
        .collect()
}

fn catmull_rom(pts: &[Pt], per_seg: usize) -> Vec<Pt> {
    if pts.len() < 3 {
        return pts.to_vec();
    }
    let at = |i: isize| pts[i.clamp(0, pts.len() as isize - 1) as usize];
    let mut out = Vec::with_capacity(pts.len() * per_seg);
    for i in 0..pts.len() as isize - 1 {
        let (p0, p1, p2, p3) = (at(i - 1), at(i), at(i + 1), at(i + 2));
        for k in 0..per_seg {
            let t = k as f32 / per_seg as f32;
            let (t2, t3) = (t * t, t * t * t);
            let f = |a: f32, b: f32, c: f32, d: f32| {
                0.5 * (2.0 * b + (c - a) * t + (2.0 * a - 5.0 * b + 4.0 * c - d) * t2 + (3.0 * b - a - 3.0 * c + d) * t3)
            };
            out.push((f(p0.0, p1.0, p2.0, p3.0), f(p0.1, p1.1, p2.1, p3.1)));
        }
    }
    out.push(pts[pts.len() - 1]);
    out
}

fn rect_of(p0: Pt, p1: Option<Pt>, half_w: f32, half_h: f32) -> [f32; 4] {
    match p1 {
        Some(q) => [p0.0.min(q.0), p0.1.min(q.1), p0.0.max(q.0), p0.1.max(q.1)],
        None => [p0.0 - half_w, p0.1 - half_h, p0.0 + half_w, p0.1 + half_h],
    }
}

// Turns a shape and its points (canvas pixels) into timed primitives. Pure, so it is unit-tested.
pub(crate) fn build(shape: Shape, pts: &[Pt], rgb: Option<Rgb>, size: (f32, f32), s: f32) -> Built {
    let rgb = rgb.unwrap_or(shape.default_rgb());
    let mut pen = Pen { t: 0.0, s, rgb, prims: Vec::new() };
    let Some(&p0) = pts.first() else {
        return Built { prims: Vec::new(), label_at: None, end_t: 0.0 };
    };
    let p1 = pts.get(1).copied();
    let label_at = match shape {
        Shape::Text => Some((p0, Place::Above)),
        Shape::Circle => {
            let r = rect_of(p0, p1, 0.0, 0.0);
            let c = ((r[0] + r[2]) / 2.0, (r[1] + r[3]) / 2.0);
            let pad = if p1.is_some() { 12.0 * s } else { 34.0 * s };
            let rx = ((r[2] - r[0]) / 2.0 + pad).max(16.0 * s);
            let ry = ((r[3] - r[1]) / 2.0 + pad).max(16.0 * s);
            pen.line(ellipse_loop(c, rx, ry));
            Some(((c.0, c.1 - ry * 1.06), Place::Above))
        }
        Shape::Arrow => {
            let tip = p0;
            let tail = p1.unwrap_or_else(|| {
                let v = (size.0 / 2.0 - tip.0, size.1 / 2.0 - tip.1);
                let len = (v.0 * v.0 + v.1 * v.1).sqrt();
                let v = if len < 1.0 { (-0.82, -0.57) } else { (v.0 / len, v.1 / len) };
                (tip.0 + v.0 * 150.0 * s, tip.1 + v.1 * 150.0 * s)
            });
            let len = dist(tail, tip).max(1.0);
            let perp = (-(tip.1 - tail.1) / len, (tip.0 - tail.0) / len);
            let mid = lerp(tail, tip, 0.5);
            let ctrl = (mid.0 + perp.0 * 0.18 * len, mid.1 + perp.1 * 0.18 * len);
            let shaft = quad(tail, ctrl, tip, 24);
            let prev = shaft[shaft.len() - 2];
            let d = dist(prev, tip).max(0.001);
            let back = ((prev.0 - tip.0) / d, (prev.1 - tip.1) / d);
            let rot = |a: f32| (back.0 * a.cos() - back.1 * a.sin(), back.0 * a.sin() + back.1 * a.cos());
            let (h1, h2) = (rot(0.5), rot(-0.5));
            let head = 16.0 * s;
            pen.line(shaft);
            pen.line(vec![(tip.0 + h1.0 * head, tip.1 + h1.1 * head), tip, (tip.0 + h2.0 * head, tip.1 + h2.1 * head)]);
            Some((tail, if tail.1 <= tip.1 { Place::Above } else { Place::Below }))
        }
        Shape::Underline => {
            let b = p1.unwrap_or((p0.0 + 160.0 * s, p0.1));
            let mid = lerp(p0, b, 0.5);
            pen.line(quad(p0, (mid.0, mid.1 + 4.0 * s), b, 16));
            Some(((mid.0, p0.1.max(b.1) + 4.0 * s), Place::Below))
        }
        Shape::Box => {
            let [l, t, r, b] = rect_of(p0, p1, 60.0 * s, 32.0 * s);
            let (l, t, r, b) = (l - 6.0 * s, t - 6.0 * s, r + 6.0 * s, b + 6.0 * s);
            let j = s;
            pen.line(vec![(l + 2.0 * j, t), (r, t + j), (r - j, b), (l, b - j), (l + j, t - j), (l + 18.0 * s, t - j)]);
            Some((((l + r) / 2.0, t), Place::Above))
        }
        Shape::Highlight => {
            let [l, t, r, b] = rect_of(p0, p1, 70.0 * s, 10.0 * s);
            let h = (b - t).max(14.0 * s);
            let y = (t + b) / 2.0;
            pen.stroke(vec![(l, y), (r, y)], h, 0.4, false);
            Some((((l + r) / 2.0, y + h / 2.0), Place::Below))
        }
        Shape::Spotlight => {
            let [l, t, r, b] = rect_of(p0, p1, 70.0 * s, 70.0 * s);
            let pad = 10.0 * s;
            pen.prims.push(Prim::Dim { rect: [l - pad, t - pad, r + pad, b + pad], t0: 0.0 });
            pen.t = 0.4;
            Some((((l + r) / 2.0, t - pad), Place::Above))
        }
        Shape::Steps => {
            for (i, &c) in pts.iter().enumerate() {
                let t0 = i as f32 * STEP_STAGGER;
                pen.prims.push(Prim::Badge { c, r: 13.0 * s, rgb, n: i as u32 + 1, t0 });
            }
            pen.t = pts.len() as f32 * STEP_STAGGER + 0.2;
            Some(((p0.0, p0.1 - 15.0 * s), Place::Above))
        }
        Shape::Pointer => {
            pen.prims.push(Prim::Pointer { to: p0, rgb });
            pen.t = 0.9;
            Some(((p0.0, p0.1 - 10.0 * s), Place::Above))
        }
        Shape::Tick => {
            let k = 1.2 * s;
            pen.line(vec![(p0.0 - 10.0 * k, p0.1), (p0.0 - 3.0 * k, p0.1 + 8.0 * k), (p0.0 + 13.0 * k, p0.1 - 12.0 * k)]);
            Some(((p0.0, p0.1 - 14.0 * k), Place::Above))
        }
        Shape::Cross => {
            let k = 10.0 * s;
            pen.line(vec![(p0.0 - k, p0.1 - k), (p0.0 + k, p0.1 + k)]);
            pen.line(vec![(p0.0 + k, p0.1 - k), (p0.0 - k, p0.1 + k)]);
            Some(((p0.0, p0.1 - k * 1.4), Place::Above))
        }
        Shape::Bracket => {
            let q = p1.unwrap_or((p0.0, p0.1 + 120.0 * s));
            let x = p0.0.max(q.0) + 8.0 * s;
            let (y0, y1) = (p0.1.min(q.1), p0.1.max(q.1));
            let ym = (y0 + y1) / 2.0;
            let mut pts = cubic((x, y0), (x + 12.0 * s, y0), (x + 8.0 * s, ym), (x + 18.0 * s, ym), 16);
            pts.extend(cubic((x + 18.0 * s, ym), (x + 8.0 * s, ym), (x + 12.0 * s, y1), (x, y1), 16).into_iter().skip(1));
            pen.line(pts);
            Some(((x + 24.0 * s, ym), Place::Right))
        }
        Shape::Freehand => {
            if pts.len() >= 2 {
                pen.line(catmull_rom(pts, 8));
            }
            Some((p0, Place::Above))
        }
    };
    Built { prims: pen.prims, label_at, end_t: pen.t }
}

fn luma(c: Rgb) -> f32 {
    (0.2126 * c.0 + 0.7152 * c.1 + 0.0722 * c.2) / 255.0
}

// The colour that keeps ink of this colour readable when glowing around it.
fn halo_for(c: Rgb) -> Rgb {
    if luma(c) > 0.6 {
        (18.0, 18.0, 22.0)
    } else {
        (255.0, 255.0, 255.0)
    }
}

// Dark ink over a light backdrop, light ink over a dark one; unknown (no capture yet) is treated as dark.
pub(crate) fn ink_for_backdrop(backdrop_luma: Option<f32>) -> Rgb {
    match backdrop_luma {
        Some(l) if l > LIGHT_BACKDROP => DARK_INK,
        _ => LIGHT_INK,
    }
}

fn ease_in_out(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

fn ease_out_back(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0) - 1.0;
    1.0 + 2.2 * t * t * t + 1.2 * t * t
}

fn hash01(i: u32, k: u32) -> f32 {
    let mut x = i.wrapping_mul(0x9E37_79B9) ^ k.wrapping_mul(0x85EB_CA6B);
    x ^= x >> 15;
    x = x.wrapping_mul(0x2C1B_3C6D);
    x ^= x >> 12;
    (x & 0xFFFF) as f32 / 65535.0
}

fn truncate(pts: &[Pt], len: f32) -> Vec<Pt> {
    let mut out = vec![pts[0]];
    let mut left = len;
    for w in pts.windows(2) {
        let d = dist(w[0], w[1]);
        if d >= left {
            if d > 0.0 {
                out.push(lerp(w[0], w[1], left / d));
            }
            return out;
        }
        left -= d;
        out.push(w[1]);
    }
    out
}

fn seg_dist(p: Pt, a: Pt, b: Pt) -> f32 {
    let (abx, aby) = (b.0 - a.0, b.1 - a.1);
    let len2 = abx * abx + aby * aby;
    let t = if len2 > 0.0 { (((p.0 - a.0) * abx + (p.1 - a.1) * aby) / len2).clamp(0.0, 1.0) } else { 0.0 };
    dist(p, (a.0 + abx * t, a.1 + aby * t))
}

fn plot(cv: &mut Canvas, x: i32, y: i32, rgb: Rgb, a: f32) {
    if a > 0.002 {
        let idx = (y * cv.w + x) as usize;
        cv.px[idx] = blend_over(cv.px[idx], rgb.0, rgb.1, rgb.2, a);
    }
}

// Antialiased pen line with round caps; each pixel takes its distance to the nearest segment, so joints never
// double-blend. An optional soft halo in the contrasting colour keeps it readable on any backdrop.
fn render_polyline(cv: &mut Canvas, pts: &[Pt], width: f32, rgb: Rgb, a: f32, halo: bool, s: f32) {
    if pts.is_empty() || a <= 0.002 || cv.w <= 0 || cv.h <= 0 {
        return;
    }
    let hw = width / 2.0;
    let hr = if halo { 3.0 * s } else { 0.0 };
    let reach = hw + hr + 1.0;
    let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
    for p in pts {
        x0 = x0.min(p.0);
        y0 = y0.min(p.1);
        x1 = x1.max(p.0);
        y1 = y1.max(p.1);
    }
    let bx0 = ((x0 - reach).floor() as i32).max(0);
    let by0 = ((y0 - reach).floor() as i32).max(0);
    let bx1 = ((x1 + reach).ceil() as i32).min(cv.w - 1);
    let by1 = ((y1 + reach).ceil() as i32).min(cv.h - 1);
    if bx1 < bx0 || by1 < by0 {
        return;
    }
    let bw = (bx1 - bx0 + 1) as usize;
    let mut dmin = vec![f32::MAX; bw * (by1 - by0 + 1) as usize];
    let segs: Vec<(Pt, Pt)> = if pts.len() == 1 { vec![(pts[0], pts[0])] } else { pts.windows(2).map(|w| (w[0], w[1])).collect() };
    for (a0, a1) in segs {
        let sx0 = ((a0.0.min(a1.0) - reach).floor() as i32).max(bx0);
        let sy0 = ((a0.1.min(a1.1) - reach).floor() as i32).max(by0);
        let sx1 = ((a0.0.max(a1.0) + reach).ceil() as i32).min(bx1);
        let sy1 = ((a0.1.max(a1.1) + reach).ceil() as i32).min(by1);
        for y in sy0..=sy1 {
            for x in sx0..=sx1 {
                let d = seg_dist((x as f32 + 0.5, y as f32 + 0.5), a0, a1);
                let i = (y - by0) as usize * bw + (x - bx0) as usize;
                if d < dmin[i] {
                    dmin[i] = d;
                }
            }
        }
    }
    let halo_rgb = halo_for(rgb);
    for y in by0..=by1 {
        for x in bx0..=bx1 {
            let d = dmin[(y - by0) as usize * bw + (x - bx0) as usize];
            if d >= reach {
                continue;
            }
            if halo {
                let h = (1.0 - ((d - hw) / hr).max(0.0)).clamp(0.0, 1.0);
                plot(cv, x, y, halo_rgb, h * h * 0.35 * a);
            }
            plot(cv, x, y, rgb, (hw + 0.5 - d).clamp(0.0, 1.0) * a);
        }
    }
}

fn draw_stroke(cv: &mut Canvas, st: &Stroke, t: f32, alpha: f32, s: f32) -> bool {
    let p = (t - st.t0) / st.dur;
    if p <= 0.0 {
        return true;
    }
    let visible = truncate(&st.pts, poly_len(&st.pts) * ease_in_out(p));
    render_polyline(cv, &visible, st.width, st.rgb, st.opacity * alpha, st.halo, s);
    p < 1.0
}

fn draw_dim(cv: &mut Canvas, rect: [f32; 4], t0: f32, t: f32, alpha: f32, s: f32) {
    let a = ease_out_cubic((t - t0) / 0.4) * DIM_ALPHA * alpha;
    if a <= 0.002 {
        return;
    }
    let feather = 8.0 * s;
    let (cx, cy) = ((rect[0] + rect[2]) / 2.0, (rect[1] + rect[3]) / 2.0);
    let (hx, hy) = ((rect[2] - rect[0]) / 2.0, (rect[3] - rect[1]) / 2.0);
    let r = (14.0 * s).min(hx).min(hy).max(0.0);
    let band = (cx - hx - feather, cy - hy - feather, cx + hx + feather, cy + hy + feather);
    for y in 0..cv.h {
        let py = y as f32 + 0.5;
        for x in 0..cv.w {
            let px = x as f32 + 0.5;
            let cov = if px < band.0 || px > band.2 || py < band.1 || py > band.3 {
                1.0
            } else {
                (rounded_box_sdf(px, py, cx, cy, hx, hy, r) / feather + 0.5).clamp(0.0, 1.0)
            };
            plot(cv, x, y, (0.0, 0.0, 0.0), a * cov);
        }
    }
}

fn fill_disc(cv: &mut Canvas, c: Pt, r: f32, rgb: Rgb, a: f32) {
    let x0 = ((c.0 - r - 1.0).floor() as i32).max(0);
    let x1 = ((c.0 + r + 1.0).ceil() as i32).min(cv.w - 1);
    let y0 = ((c.1 - r - 1.0).floor() as i32).max(0);
    let y1 = ((c.1 + r + 1.0).ceil() as i32).min(cv.h - 1);
    for y in y0..=y1 {
        for x in x0..=x1 {
            let d = dist((x as f32 + 0.5, y as f32 + 0.5), c);
            plot(cv, x, y, rgb, (r + 0.5 - d).clamp(0.0, 1.0) * a);
        }
    }
}

// A cached coverage bitmap (0..255) of GDI-rendered glyphs.
#[derive(Clone, Debug, Default)]
pub(crate) struct Glyph {
    cov: Vec<u8>,
    w: i32,
    h: i32,
}

fn blit(cv: &mut Canvas, g: &Glyph, left: i32, top: i32, rgb: Rgb, a: f32) {
    for gy in 0..g.h {
        let y = top + gy;
        if y < 0 || y >= cv.h {
            continue;
        }
        for gx in 0..g.w {
            let x = left + gx;
            if x >= 0 && x < cv.w {
                let c = g.cov[(gy * g.w + gx) as usize];
                if c > 0 {
                    plot(cv, x, y, rgb, c as f32 / 255.0 * a);
                }
            }
        }
    }
}

fn draw_badge(cv: &mut Canvas, (c, r, rgb): (Pt, f32, Rgb), glyph: Option<&Glyph>, t: f32, alpha: f32, s: f32) -> bool {
    let p = t / 0.35;
    if p <= 0.0 {
        return true;
    }
    let rr = r * ease_out_back(p);
    let a = p.min(1.0) * alpha;
    fill_disc(cv, (c.0, c.1 + 2.0 * s), rr + 2.0 * s, (0.0, 0.0, 0.0), 0.25 * a);
    fill_disc(cv, c, rr + 1.5 * s, (255.0, 255.0, 255.0), a);
    fill_disc(cv, c, rr, rgb, a);
    if let Some(g) = glyph {
        blit(cv, g, (c.0 - g.w as f32 / 2.0).round() as i32, (c.1 - g.h as f32 / 2.0).round() as i32, (255.0, 255.0, 255.0), a);
    }
    p < 1.0
}

const CURSOR: [Pt; 7] = [(0.0, 0.0), (0.0, 17.0), (4.5, 13.0), (8.0, 21.0), (11.0, 19.5), (7.5, 12.0), (13.0, 12.0)];

fn inside(poly: &[Pt], p: Pt) -> bool {
    let mut odd = false;
    let mut j = poly.len() - 1;
    for i in 0..poly.len() {
        let (a, b) = (poly[i], poly[j]);
        if (a.1 > p.1) != (b.1 > p.1) && p.0 < (b.0 - a.0) * (p.1 - a.1) / (b.1 - a.1) + a.0 {
            odd = !odd;
        }
        j = i;
    }
    odd
}

fn fill_polygon(cv: &mut Canvas, poly: &[Pt], rgb: Rgb, a: f32) {
    let x0 = (poly.iter().map(|p| p.0).fold(f32::MAX, f32::min).floor() as i32).max(0);
    let x1 = (poly.iter().map(|p| p.0).fold(f32::MIN, f32::max).ceil() as i32).min(cv.w - 1);
    let y0 = (poly.iter().map(|p| p.1).fold(f32::MAX, f32::min).floor() as i32).max(0);
    let y1 = (poly.iter().map(|p| p.1).fold(f32::MIN, f32::max).ceil() as i32).min(cv.h - 1);
    const SUB: [f32; 2] = [0.25, 0.75];
    for y in y0..=y1 {
        for x in x0..=x1 {
            let hits = SUB
                .iter()
                .flat_map(|&dy| SUB.iter().map(move |&dx| (x as f32 + dx, y as f32 + dy)))
                .filter(|&p| inside(poly, p))
                .count();
            plot(cv, x, y, rgb, hits as f32 / 4.0 * a);
        }
    }
}

// A pretend cursor glides in, taps the target with a ripple, and repeats until the mark goes away.
fn draw_pointer(cv: &mut Canvas, to: Pt, rgb: Rgb, t: f32, alpha: f32, s: f32) {
    let cyc = t.rem_euclid(POINTER_CYCLE);
    let vis = ((cyc / 0.15).min((POINTER_CYCLE - cyc) / 0.3)).clamp(0.0, 1.0) * alpha;
    let from = (to.0 - 80.0 * s, to.1 + 60.0 * s);
    let pos = lerp(from, to, ease_in_out(cyc / 0.8));
    let press = if (0.85..1.05).contains(&cyc) { 0.85 } else { 1.0 };
    let k = 1.3 * s * press;
    if (0.9..1.6).contains(&cyc) {
        let u = (cyc - 0.9) / 0.7;
        let r = 8.0 * s + 26.0 * s * u;
        let ring: Vec<Pt> = (0..=48).map(|i| {
            let th = i as f32 / 48.0 * 2.0 * PI;
            (to.0 + r * th.cos(), to.1 + r * th.sin())
        }).collect();
        render_polyline(cv, &ring, 2.5 * s, rgb, (1.0 - u) * vis, false, s);
    }
    let poly: Vec<Pt> = CURSOR.iter().map(|p| (pos.0 + p.0 * k, pos.1 + p.1 * k)).collect();
    fill_polygon(cv, &poly, (255.0, 255.0, 255.0), vis);
    let mut outline = poly.clone();
    outline.push(poly[0]);
    render_polyline(cv, &outline, 1.8 * s, rgb, vis, false, s);
}

#[derive(Clone, Copy, Debug)]
struct Spark {
    x: f32,
    y: f32,
    vx: f32,
    vy: f32,
    t: f32,
}

fn draw_spark(cv: &mut Canvas, sp: &Spark, t: f32, alpha: f32, s: f32) {
    let dt = t - sp.t;
    let u = dt / SPARK_LIFE;
    if !(0.0..1.0).contains(&u) {
        return;
    }
    let c = (sp.x + sp.vx * dt, sp.y + sp.vy * dt + 40.0 * s * dt * dt);
    let core = (1.0 - u) * 2.6 * s;
    let glow = core * 3.0;
    let x0 = ((c.0 - glow).floor() as i32).max(0);
    let x1 = ((c.0 + glow).ceil() as i32).min(cv.w - 1);
    let y0 = ((c.1 - glow).floor() as i32).max(0);
    let y1 = ((c.1 + glow).ceil() as i32).min(cv.h - 1);
    let fade = (1.0 - u) * alpha;
    for y in y0..=y1 {
        for x in x0..=x1 {
            let d = dist((x as f32 + 0.5, y as f32 + 0.5), c);
            if d < glow {
                plot(cv, x, y, (255.0, 200.0, 87.0), (1.0 - d / glow).powi(2) * 0.6 * fade);
            }
            plot(cv, x, y, (255.0, 255.0, 255.0), (core + 0.5 - d).clamp(0.0, 1.0) * fade);
        }
    }
}

// Greedy word wrap into [start, end) ranges of `text`; '\n' always breaks. A word wider than max_w gets its own line.
pub(crate) fn wrap(text: &[u16], max_w: i32, measure: impl Fn(&[u16]) -> i32) -> Vec<(usize, usize)> {
    const NL: u16 = b'\n' as u16;
    const SP: u16 = b' ' as u16;
    let mut out = Vec::new();
    let breaks = text.iter().enumerate().filter(|(_, &c)| c == NL).map(|(i, _)| i);
    let mut para_start = 0;
    for para_end in breaks.chain(std::iter::once(text.len())) {
        let (mut line_start, mut line_end, mut i) = (para_start, para_start, para_start);
        while i < para_end {
            while i < para_end && text[i] == SP {
                i += 1;
            }
            if i >= para_end {
                break;
            }
            let word_start = i;
            while i < para_end && text[i] != SP {
                i += 1;
            }
            if line_end <= line_start {
                line_start = word_start;
            } else if measure(&text[line_start..i]) > max_w {
                out.push((line_start, line_end));
                line_start = word_start;
            }
            line_end = i;
        }
        if line_end > line_start {
            out.push((line_start, line_end));
        }
        para_start = para_end + 1;
    }
    out
}

#[derive(Clone, Debug)]
struct Line {
    x: i32,
    y: i32,
    glyph: Glyph,
    halo: Vec<u8>,
    ext: Vec<i32>, // ext[i]: width of the line's first i + 1 characters
    start: usize,  // index of the line's first character in the full text
    pad: i32,
    ink: Rgb,
}

#[derive(Clone, Debug)]
struct Layout {
    lines: Vec<Line>,
    chars: usize,
}

#[derive(Clone, Debug)]
pub(crate) struct InkText {
    pub(crate) text: Vec<u16>,
    rgb: Option<Rgb>,
    max_lines: usize,
    layout: Option<Layout>,
    revealed: f32,
    last_t: Option<f32>,
    sparks: Vec<Spark>,
}

impl InkText {
    pub(crate) fn new(text: Vec<u16>, rgb: Option<Rgb>, max_lines: usize) -> Self {
        Self { text, rgb, max_lines, layout: None, revealed: 0.0, last_t: None, sparks: Vec::new() }
    }

    // Streaming text keeps what is already written; the layout is rebuilt on the next frame.
    pub(crate) fn extend(&mut self, text: Vec<u16>, rgb: Option<Rgb>) {
        self.text = text;
        self.rgb = rgb;
        self.layout = None;
    }

    fn char_pos(&self, layout: &Layout, c: usize) -> Option<Pt> {
        let line = layout.lines.iter().find(|l| c >= l.start && c < l.start + l.ext.len())?;
        let x = line.x + line.pad + line.ext[c - line.start];
        Some((x as f32, (line.y + line.glyph.h / 2) as f32))
    }

    fn draw(&mut self, cv: &mut Canvas, t: f32, alpha: f32, s: f32) -> bool {
        let Some(layout) = self.layout.take() else {
            return true;
        };
        let dt = self.last_t.map_or(0.0, |lt| (t - lt).max(0.0));
        self.last_t = Some(t);
        let target = layout.chars as f32;
        let first = layout.lines.first().map_or(0, |l| l.start) as f32;
        let before = self.revealed.max(first);
        let speed = if target - before > CATCH_UP_CHARS { WRITE_CPS * 3.0 } else { WRITE_CPS };
        let after = (before + dt * speed).min(target);
        for c in before.floor() as usize..after.floor() as usize {
            if let Some((x, y)) = self.char_pos(&layout, c) {
                for k in 0..2u32 {
                    if self.sparks.len() < MAX_SPARKS {
                        let ang = hash01(c as u32, k) * 2.0 * PI;
                        let v = (20.0 + 40.0 * hash01(c as u32, k + 7)) * s;
                        self.sparks.push(Spark { x, y: y + (hash01(c as u32, k + 3) - 0.5) * 14.0 * s, vx: ang.cos() * v, vy: ang.sin() * v - 25.0 * s, t });
                    }
                }
            }
        }
        self.revealed = after;
        let soft = 6.0 * s;
        for line in &layout.lines {
            let k = self.revealed - line.start as f32;
            if k <= 0.0 {
                continue;
            }
            let n = line.ext.len();
            let reveal_x = if k >= n as f32 {
                f32::MAX
            } else {
                let ki = k.floor() as usize;
                let x0 = if ki == 0 { 0 } else { line.ext[ki - 1] } as f32;
                let x1 = line.ext[ki] as f32;
                line.pad as f32 + x0 + (x1 - x0) * k.fract()
            };
            let halo_rgb = halo_for(line.ink);
            let g = &line.glyph;
            for gy in 0..g.h {
                let y = line.y + gy;
                if y < 0 || y >= cv.h {
                    continue;
                }
                for gx in 0..g.w {
                    let x = line.x + gx;
                    if x < 0 || x >= cv.w {
                        continue;
                    }
                    let f = ((reveal_x - gx as f32) / soft).clamp(0.0, 1.0) * alpha;
                    if f <= 0.0 {
                        continue;
                    }
                    let i = (gy * g.w + gx) as usize;
                    plot(cv, x, y, halo_rgb, line.halo[i] as f32 / 255.0 * 0.6 * f);
                    plot(cv, x, y, line.ink, g.cov[i] as f32 / 255.0 * f);
                }
            }
        }
        self.sparks.retain(|sp| t - sp.t < SPARK_LIFE);
        for sp in &self.sparks {
            draw_spark(cv, sp, t, alpha, s);
        }
        let busy = self.revealed < target || !self.sparks.is_empty();
        self.layout = Some(layout);
        busy
    }
}

// Separable box blur, run twice (close to a Gaussian), widened into a glow mask around the glyphs.
fn halo_mask(g: &Glyph, r: i32) -> Vec<u8> {
    let (w, h) = (g.w as usize, g.h as usize);
    let mut a: Vec<f32> = g.cov.iter().map(|&c| c as f32 / 255.0).collect();
    let mut b = vec![0.0f32; a.len()];
    let r = r.max(1) as isize;
    let norm = 1.0 / (2 * r + 1) as f32;
    for _ in 0..2 {
        for y in 0..h {
            for x in 0..w {
                let mut sum = 0.0;
                for k in -r..=r {
                    let xx = x as isize + k;
                    if xx >= 0 && (xx as usize) < w {
                        sum += a[y * w + xx as usize];
                    }
                }
                b[y * w + x] = sum * norm;
            }
        }
        for y in 0..h {
            for x in 0..w {
                let mut sum = 0.0;
                for k in -r..=r {
                    let yy = y as isize + k;
                    if yy >= 0 && (yy as usize) < h {
                        sum += b[yy as usize * w + x];
                    }
                }
                a[y * w + x] = sum * norm;
            }
        }
    }
    a.iter().map(|&v| ((v * 2.4).min(1.0) * 255.0) as u8).collect()
}

pub(crate) struct Fonts {
    pub(crate) ink: HFONT,
    pub(crate) badge: HFONT,
}

// Renders text white-on-transparent into the top-left of the (cleared) canvas, reads its coverage, and clears it again.
// SAFETY: dc is the overlay's memory DC whose DIB backs cv, with the wanted font selected.
unsafe fn render_glyph(dc: HDC, cv: &mut Canvas, text: &[u16], w: i32, h: i32, pad_x: i32, pad_y: i32) -> Glyph {
    let (w, h) = (w.clamp(1, cv.w), h.clamp(1, cv.h));
    for y in 0..h {
        cv.px[(y * cv.w) as usize..(y * cv.w + w) as usize].fill(0);
    }
    let _ = unsafe { TextOutW(dc, pad_x, pad_y, text) };
    let mut cov = vec![0u8; (w * h) as usize];
    for y in 0..h {
        for x in 0..w {
            let idx = (y * cv.w + x) as usize;
            cov[(y * w + x) as usize] = ((cv.px[idx] >> 16) & 0xFF) as u8;
            cv.px[idx] = 0;
        }
    }
    Glyph { cov, w, h }
}

// SAFETY: as render_glyph.
unsafe fn measure(dc: HDC, text: &[u16]) -> SIZE {
    let mut size = SIZE::default();
    let _ = unsafe { GetTextExtentPoint32W(dc, text, &mut size) };
    size
}

fn place_label(at: Pt, place: Place, w: i32, h: i32, sw: i32, sh: i32, m: &DpiMetrics) -> (i32, i32) {
    let gap = (10.0 * m.scale) as i32;
    let (ax, ay) = (at.0 as i32, at.1 as i32);
    let (left, top) = match place {
        Place::Above if ay - gap - h >= m.edge_margin => (ax - w / 2, ay - gap - h),
        Place::Above | Place::Below => {
            if ay + gap + h <= sh - m.edge_margin {
                (ax - w / 2, ay + gap)
            } else {
                (ax - w / 2, ay - gap - h)
            }
        }
        Place::Right if ax + gap + w <= sw - m.edge_margin => (ax + gap, ay - h / 2),
        Place::Right => (ax - gap - w, ay - h / 2),
    };
    let clamp = |v: i32, size: i32, total: i32| v.clamp(m.edge_margin.min(total - size).max(0), (total - m.edge_margin - size).max(0));
    (clamp(left, w, sw), clamp(top, h, sh))
}

pub(crate) struct Mark {
    shape: Shape,
    pts: Vec<(i32, i32)>, // screen pixels
    rgb: Option<Rgb>,
    anchor: Anchor,
    pub(crate) label: Option<InkText>,
    pub(crate) born: Instant,
    pub(crate) until: Instant,
    built: Option<Built>,
    glyphs: Vec<Glyph>,
}

pub(crate) struct Frame<'a> {
    pub(crate) origin: (i32, i32),
    pub(crate) cursor: Option<(i32, i32)>,
    pub(crate) avoid: Option<(i32, i32)>,
    pub(crate) m: &'a DpiMetrics,
}

impl Mark {
    pub(crate) fn new(
        shape: Shape,
        pts: Vec<(i32, i32)>,
        rgb: Option<Rgb>,
        anchor: Anchor,
        label: Option<InkText>,
        born: Instant,
        until: Instant,
    ) -> Self {
        Self { shape, pts, rgb, anchor, label, born, until, built: None, glyphs: Vec::new() }
    }

    pub(crate) fn fade_out(&mut self, now: Instant) {
        let soon = now + std::time::Duration::from_secs_f32(FADE_S);
        if self.until > soon {
            self.until = soon;
        }
    }

    pub(crate) fn fade_start(&self) -> Instant {
        self.until.checked_sub(std::time::Duration::from_secs_f32(FADE_S)).unwrap_or(self.until)
    }

    // Builds geometry, badge numbers and the label's handwriting on first use, on the overlay thread.
    // SAFETY: dc is the overlay's memory DC whose DIB backs cv; called before anything is drawn this frame.
    pub(crate) unsafe fn prepare(&mut self, dc: HDC, fonts: &Fonts, cv: &mut Canvas, f: &Frame) {
        let s = f.m.scale;
        if self.built.is_none() {
            let local: Vec<Pt> = self.pts.iter().map(|&(x, y)| ((x - f.origin.0) as f32, (y - f.origin.1) as f32)).collect();
            let built = build(self.shape, &local, self.rgb, (cv.w as f32, cv.h as f32), s);
            unsafe {
                let old = SelectObject(dc, fonts.badge.into());
                for p in &built.prims {
                    if let Prim::Badge { n, .. } = p {
                        let digits: Vec<u16> = n.to_string().encode_utf16().collect();
                        let size = measure(dc, &digits);
                        self.glyphs.push(render_glyph(dc, cv, &digits, size.cx, size.cy, 0, 0));
                    }
                }
                SelectObject(dc, old);
            }
            self.built = Some(built);
        }
        let label_at = self.built.as_ref().and_then(|b| b.label_at);
        let Some(label) = self.label.as_mut() else { return };
        if label.layout.is_some() || label.text.is_empty() {
            return;
        }
        let share = if label.max_lines == REPLY_LINES { 0.5 } else { 0.32 };
        let max_w = ((cv.w as f32 * share) as i32).max((240.0 * s) as i32);
        let anchor = match self.anchor {
            Anchor::Point(x, y) => Anchor::Point(x - f.origin.0, y - f.origin.1),
            other => other,
        };
        let layout = unsafe {
            let old = SelectObject(dc, fonts.ink.into());
            let ranges = wrap(&label.text, max_w, |t| measure(dc, t).cx);
            let skip = ranges.len().saturating_sub(label.max_lines);
            let pad_x = (f.m.ink_font_px as f32 * 0.35) as i32;
            let pad_y = (f.m.ink_font_px as f32 * 0.2) as i32;
            let mut lines = Vec::new();
            for &(a, b) in &ranges[skip..] {
                let slice = &label.text[a..b];
                let mut ext = vec![0i32; slice.len()];
                let mut size = SIZE::default();
                let _ = GetTextExtentExPointW(dc, PCWSTR(slice.as_ptr()), slice.len() as i32, i32::MAX, None, Some(ext.as_mut_ptr()), &mut size);
                let glyph = render_glyph(dc, cv, slice, size.cx + 2 * pad_x, size.cy + 2 * pad_y, pad_x, pad_y);
                let halo = halo_mask(&glyph, (3.0 * s).round() as i32);
                lines.push(Line { x: 0, y: 0, glyph, halo, ext, start: a, pad: pad_x, ink: DARK_INK });
            }
            SelectObject(dc, old);
            lines
        };
        let mut lines = layout;
        let step = (f.m.ink_font_px as f32 * 1.25) as i32;
        let block_w = lines.iter().map(|l| l.glyph.w).max().unwrap_or(1);
        let block_h = lines.last().map_or(1, |l| step * (lines.len() as i32 - 1) + l.glyph.h);
        let (left, top) = match label_at {
            Some((at, place)) => place_label(at, place, block_w, block_h, cv.w, cv.h, f.m),
            None => {
                let r = compute_target_rect(cv.w, cv.h, block_w, block_h, anchor, CaptionKind::Reply, f.cursor, f.avoid, f.m);
                (r.left, r.top)
            }
        };
        for (i, line) in lines.iter_mut().enumerate() {
            line.x = left + (block_w - line.glyph.w) / 2;
            line.y = top + i as i32 * step;
            line.ink = label.rgb.unwrap_or_else(|| {
                let (sx, sy) = (line.x + f.origin.0, line.y + f.origin.1);
                ink_for_backdrop(crate::desktop::capture::region_luma(sx, sy, sx + line.glyph.w, sy + line.glyph.h))
            });
        }
        label.layout = Some(Layout { lines, chars: label.text.len() });
    }

    fn age(&self, now: Instant) -> (f32, f32) {
        let t = now.saturating_duration_since(self.born).as_secs_f32();
        let rem = self.until.saturating_duration_since(now).as_secs_f32();
        (t, ease_out_cubic(rem / FADE_S))
    }

    // Spotlights dim the whole screen, so they go under everything else.
    pub(crate) fn draw_under(&self, cv: &mut Canvas, now: Instant, s: f32) {
        let (t, alpha) = self.age(now);
        for p in self.built.iter().flat_map(|b| &b.prims) {
            if let Prim::Dim { rect, t0 } = p {
                draw_dim(cv, *rect, *t0, t, alpha, s);
            }
        }
    }

    // Returns true while the mark still moves (drawing, writing, sparkling, looping or fading).
    pub(crate) fn draw(&mut self, cv: &mut Canvas, now: Instant, s: f32) -> bool {
        let (t, alpha) = self.age(now);
        if alpha <= 0.002 {
            return false;
        }
        let mut busy = alpha < 1.0;
        let mut badge = 0;
        if let Some(b) = self.built.as_ref() {
            for p in &b.prims {
                busy |= match p {
                    Prim::Stroke(st) => draw_stroke(cv, st, t, alpha, s),
                    Prim::Dim { t0, .. } => t - t0 < 0.4,
                    Prim::Badge { c, r, rgb, t0, .. } => {
                        badge += 1;
                        draw_badge(cv, (*c, *r, *rgb), self.glyphs.get(badge - 1), t - t0, alpha, s)
                    }
                    Prim::Pointer { to, rgb } => {
                        draw_pointer(cv, *to, *rgb, t, alpha, s);
                        true
                    }
                };
            }
        }
        let start = self.built.as_ref().map_or(0.0, |b| b.end_t);
        if let Some(label) = self.label.as_mut() {
            busy |= if t >= start { label.draw(cv, t - start, alpha, s) } else { true };
        }
        busy
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn units(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    fn strokes(b: &Built) -> usize {
        b.prims.iter().filter(|p| matches!(p, Prim::Stroke(_))).count()
    }

    #[test]
    fn wrap_breaks_on_width_and_newlines_and_skips_spaces() {
        let text = units("one two three\nfour");
        let lines = wrap(&text, 70, |t| t.len() as i32 * 10);
        let got: Vec<String> = lines.iter().map(|&(a, b)| String::from_utf16_lossy(&text[a..b])).collect();
        assert_eq!(got, ["one two", "three", "four"]);
        assert_eq!(wrap(&units("   "), 70, |t| t.len() as i32), Vec::<(usize, usize)>::new());
        // A word wider than the line still gets a line of its own.
        assert_eq!(wrap(&units("enormous"), 20, |t| t.len() as i32 * 10), vec![(0, 8)]);
    }

    #[test]
    fn every_shape_parses_and_builds_something() {
        for name in ["circle", "arrow", "underline", "box", "highlight", "spotlight", "steps", "pointer", "tick", "cross", "bracket", "freehand"] {
            let shape = Shape::parse(name).unwrap();
            let b = build(shape, &[(400.0, 300.0), (500.0, 360.0)], None, (1920.0, 1080.0), 1.0);
            assert!(!b.prims.is_empty(), "{name} drew nothing");
            assert!(b.label_at.is_some(), "{name} has no label spot");
        }
        assert_eq!(Shape::parse(" Circle "), Some(Shape::Circle));
        assert_eq!(Shape::parse("star"), None);
        assert!(build(Shape::Circle, &[], None, (100.0, 100.0), 1.0).prims.is_empty());
    }

    #[test]
    fn strokes_are_drawn_one_after_another() {
        let b = build(Shape::Arrow, &[(800.0, 500.0)], None, (1920.0, 1080.0), 1.0);
        assert_eq!(strokes(&b), 2, "shaft then head");
        let (Prim::Stroke(shaft), Prim::Stroke(head)) = (&b.prims[0], &b.prims[1]) else { panic!() };
        assert!(head.t0 >= shaft.t0 + shaft.dur);
        assert!(b.end_t >= head.t0 + head.dur);
        // With no tail given, the arrow comes from the screen centre's side so the label stays on screen.
        let Some((tail, _)) = b.label_at else { panic!() };
        assert!(tail.0 > 800.0 && tail.1 > 500.0);
    }

    #[test]
    fn steps_number_points_in_order_with_staggered_pops() {
        let b = build(Shape::Steps, &[(10.0, 10.0), (50.0, 10.0), (90.0, 10.0)], None, (200.0, 200.0), 1.0);
        let ns: Vec<(u32, f32)> = b.prims.iter().filter_map(|p| match p { Prim::Badge { n, t0, .. } => Some((*n, *t0)), _ => None }).collect();
        assert_eq!(ns.iter().map(|x| x.0).collect::<Vec<_>>(), [1, 2, 3]);
        assert!(ns[0].1 < ns[1].1 && ns[1].1 < ns[2].1);
    }

    #[test]
    fn ink_contrasts_with_the_backdrop() {
        assert_eq!(ink_for_backdrop(Some(0.9)), DARK_INK);
        assert_eq!(ink_for_backdrop(Some(0.1)), LIGHT_INK);
        assert_eq!(ink_for_backdrop(None), LIGHT_INK);
        assert_eq!(halo_for(DARK_INK), (255.0, 255.0, 255.0));
        assert_eq!(halo_for(LIGHT_INK), (18.0, 18.0, 22.0));
    }

    #[test]
    fn pen_line_paints_its_path_and_nothing_far_away() {
        let (w, h) = (60, 40);
        let mut px = vec![0u32; (w * h) as usize];
        let mut cv = Canvas { px: &mut px, w, h };
        render_polyline(&mut cv, &[(5.0, 20.0), (55.0, 20.0)], 4.0, (230.0, 57.0, 70.0), 1.0, true, 1.0);
        assert!((cv.px[(20 * w + 30) as usize] >> 24) > 200, "on the line");
        assert_eq!(cv.px[(2 * w + 30) as usize], 0, "far from the line");
    }

    #[test]
    fn partial_stroke_stops_where_the_pen_is() {
        let pts = [(0.0, 0.0), (10.0, 0.0), (20.0, 0.0)];
        let half = truncate(&pts, 15.0);
        assert_eq!(half.last().copied(), Some((15.0, 0.0)));
        assert_eq!(truncate(&pts, 99.0).last().copied(), Some((20.0, 0.0)));
    }

    #[test]
    fn labels_stay_on_screen_and_flip_when_there_is_no_room() {
        let m = DpiMetrics::for_dpi(96);
        let (l, t) = place_label((960.0, 10.0), Place::Above, 200, 40, 1920, 1080, &m);
        assert!(t > 10, "no room above, so below: {t}");
        assert!(l >= m.edge_margin);
        let (l, _) = place_label((1900.0, 500.0), Place::Right, 200, 40, 1920, 1080, &m);
        assert!(l + 200 <= 1920 - m.edge_margin + 1, "flipped to the left: {l}");
    }
}
