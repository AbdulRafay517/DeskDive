use std::f32::consts::PI;
use std::sync::{mpsc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use pyo3::prelude::*;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, CreateFontW, DeleteDC, DeleteObject, DrawTextW,
    SelectObject, SetBkMode, SetTextColor, AC_SRC_ALPHA, AC_SRC_OVER, ANTIALIASED_QUALITY,
    BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION, CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET,
    DIB_RGB_COLORS, DT_CALCRECT, DT_CENTER, DT_LEFT, DT_NOPREFIX, DT_WORDBREAK, FW_SEMIBOLD, HDC,
    HGDIOBJ, OUT_DEFAULT_PRECIS, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW,
    GetSystemMetrics, KillTimer, PeekMessageW, PostThreadMessageW, RegisterClassW, SetTimer,
    SetWindowDisplayAffinity, ShowWindow, UnregisterClassW, UpdateLayeredWindow, MSG, PM_NOREMOVE,
    SM_CXSCREEN, SM_CYSCREEN, SW_SHOWNOACTIVATE, ULW_ALPHA, WDA_EXCLUDEFROMCAPTURE, WM_APP,
    WM_QUIT, WM_TIMER, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_EX_TRANSPARENT, WS_POPUP,
};

const CLASS: PCWSTR = w!("DeskDiveOverlay");
const WM_REDRAW: u32 = WM_APP + 1;
const TIMER_ID: usize = 1;
const FRAME_MS: u32 = 16; // ~60 fps while animating

// Typography and pill layout.
const FONT_PX: i32 = 26;
const PAD_X: i32 = 22;
const PAD_Y: i32 = 13;
const DOT_SLOT: i32 = 22;
const MAX_CORNER_R: f32 = 28.0;
const SHADOW_PAD: i32 = 16;
const SHADOW_OFFSET_Y: f32 = 5.0;

// Dynamic positioning margins and avoidance.
const EDGE_MARGIN: i32 = 36;
const TOP_MARGIN: i32 = 42;
const BOTTOM_MARGIN: i32 = 80;
const POINT_GAP: i32 = 36;
const AVOID_PAD: i32 = 44;
const FOCUS_TTL: Duration = Duration::from_secs(6);

// Animation timings.
const ENTER_S: f32 = 0.24;
const EXIT_S: f32 = 0.28;
const TEXT_POP_S: f32 = 0.14;
const POS_SMOOTH_RATE: f32 = 14.0;
const SIZE_SMOOTH_RATE: f32 = 18.0;
const SETTLE_EPS: f32 = 0.75;

// Circle ring styling.
const RING: f32 = 4.0;
const ORANGE: (f32, f32, f32) = (255.0, 140.0, 0.0);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Anchor {
    Auto,
    Point(i32, i32),
    Top,
    Bottom,
    Center,
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
    NearCursor,
}

impl Anchor {
    fn parse(x: Option<i32>, y: Option<i32>, anchor: Option<&str>) -> Self {
        if let (Some(px), Some(py)) = (x, y) {
            return Self::Point(px, py);
        }
        match anchor
            .map(str::trim)
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Some("top" | "top-center") => Self::Top,
            Some("bottom" | "bottom-center") => Self::Bottom,
            Some("center") => Self::Center,
            Some("top-left") => Self::TopLeft,
            Some("top-right") => Self::TopRight,
            Some("bottom-left") => Self::BottomLeft,
            Some("bottom-right") => Self::BottomRight,
            Some("near-cursor" | "cursor") => Self::NearCursor,
            _ => Self::Auto,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CaptionKind {
    Reply,
    Status,
    User,
    Confirm,
    Notice,
}

impl CaptionKind {
    fn parse(kind: Option<&str>) -> Self {
        match kind.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
            Some("status" | "thinking" | "working") => Self::Status,
            Some("user" | "heard" | "speech") => Self::User,
            Some("confirm" | "confirmation") => Self::Confirm,
            Some("notice" | "system") => Self::Notice,
            _ => Self::Reply,
        }
    }

    fn has_dot(self) -> bool {
        matches!(self, Self::Status | Self::Confirm)
    }

    fn dot_color(self) -> (f32, f32, f32) {
        match self {
            Self::Confirm => (251.0, 146.0, 60.0), // warm amber
            _ => (56.0, 189.0, 248.0),             // sky-blue Skydive pulse
        }
    }

    fn border_color(self) -> (f32, f32, f32, f32) {
        match self {
            Self::Status => (56.0, 189.0, 248.0, 0.34),
            Self::Confirm => (251.0, 146.0, 60.0, 0.58),
            Self::User => (226.0, 232.0, 240.0, 0.16),
            Self::Notice => (203.0, 213.0, 225.0, 0.18),
            Self::Reply => (255.0, 255.0, 255.0, 0.18),
        }
    }

    fn bg_colors(self) -> ((f32, f32, f32), (f32, f32, f32), f32) {
        match self {
            Self::Confirm => ((34.0, 21.0, 15.0), (18.0, 13.0, 11.0), 0.94),
            Self::User => ((20.0, 23.0, 30.0), (12.0, 14.0, 19.0), 0.88),
            Self::Status => ((16.0, 19.0, 25.0), (10.0, 12.0, 17.0), 0.92),
            _ => ((17.0, 18.0, 22.0), (10.0, 11.0, 14.0), 0.95),
        }
    }

    fn text_color(self) -> (f32, f32, f32) {
        match self {
            Self::User => (226.0, 232.0, 240.0),
            Self::Confirm => (255.0, 247.0, 237.0),
            _ => (248.0, 250.0, 252.0),
        }
    }
}

fn parse_color(color: Option<&str>) -> Option<(f32, f32, f32)> {
    let s = color?.trim();
    if let Some(hex) = s.strip_prefix('#') {
        if hex.len() == 6 {
            let r = u8::from_str_radix(&hex[0..2], 16).ok()? as f32;
            let g = u8::from_str_radix(&hex[2..4], 16).ok()? as f32;
            let b = u8::from_str_radix(&hex[4..6], 16).ok()? as f32;
            return Some((r, g, b));
        }
    }
    match s.to_ascii_lowercase().as_str() {
        "red" => Some((248.0, 81.0, 73.0)),
        "orange" | "amber" => Some((251.0, 146.0, 60.0)),
        "yellow" => Some((250.0, 204.0, 21.0)),
        "green" => Some((74.0, 222.0, 128.0)),
        "blue" | "cyan" | "sky" => Some((56.0, 189.0, 248.0)),
        "purple" | "violet" => Some((192.0, 132.0, 252.0)),
        "pink" => Some((244.0, 114.0, 182.0)),
        "white" => Some((255.0, 255.0, 255.0)),
        _ => None,
    }
}

#[derive(Clone, Debug)]
struct CircleItem {
    x: i32,
    y: i32,
    r: i32,
    born: Instant,
    until: Instant,
}

#[derive(Clone, Debug)]
struct CaptionItem {
    text: Vec<u16>,
    born: Instant,
    updated: Instant,
    until: Instant,
    anchor: Anchor,
    kind: CaptionKind,
    text_rgb: Option<(f32, f32, f32)>,
    // Smoothly interpolated pill center & size in screen pixels.
    cur_cx: Option<f32>,
    cur_cy: Option<f32>,
    cur_w: Option<f32>,
    cur_h: Option<f32>,
    last_frame: Instant,
}

struct OverlayState {
    circles: Vec<CircleItem>,
    caption: Option<CaptionItem>,
    last_focus: Option<(i32, i32, Instant)>,
}

impl OverlayState {
    const fn new() -> Self {
        Self {
            circles: Vec::new(),
            caption: None,
            last_focus: None,
        }
    }
}

static STATE: Mutex<OverlayState> = Mutex::new(OverlayState::new());
static THREAD: Mutex<Option<(u32, JoinHandle<()>)>> = Mutex::new(None);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

// Premultiplied BGRA, top-down, w*h pixels.
struct Canvas<'a> {
    px: &'a mut [u32],
    w: i32,
    h: i32,
}

fn premul_bgra(r: f32, g: f32, b: f32, a: f32) -> u32 {
    let a = a.clamp(0.0, 1.0);
    let c = |v: f32| (v.clamp(0.0, 255.0) * a).round() as u32;
    ((a * 255.0).round() as u32) << 24 | (c(r) << 16) | (c(g) << 8) | c(b)
}

// Alpha-over premultiplied source (r, g, b in 0..255, a in 0..1) onto premultiplied BGRA dest.
fn blend_over(dst: u32, r: f32, g: f32, b: f32, a: f32) -> u32 {
    let a = a.clamp(0.0, 1.0);
    if a <= 0.001 {
        return dst;
    }
    if dst == 0 {
        return premul_bgra(r, g, b, a);
    }
    let inv = 1.0 - a;
    let da = ((dst >> 24) & 0xFF) as f32 / 255.0;
    let dr = ((dst >> 16) & 0xFF) as f32;
    let dg = ((dst >> 8) & 0xFF) as f32;
    let db = (dst & 0xFF) as f32;
    let oa = (a + da * inv).clamp(0.0, 1.0);
    let or = (r * a + dr * inv).clamp(0.0, 255.0).round() as u32;
    let og = (g * a + dg * inv).clamp(0.0, 255.0).round() as u32;
    let ob = (b * a + db * inv).clamp(0.0, 255.0).round() as u32;
    ((oa * 255.0).round() as u32) << 24 | (or << 16) | (og << 8) | ob
}

fn ease_out_cubic(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    1.0 - (1.0 - t).powi(3)
}

fn ease_in_cubic(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    t.powi(3)
}

fn smooth_factor(dt: f32, rate: f32) -> f32 {
    if dt <= 0.0 {
        return 0.0;
    }
    1.0 - (-dt * rate).exp()
}

fn is_streaming_continuation(prev: &[u16], next: &[u16]) -> bool {
    if prev.is_empty() || next.is_empty() {
        return false;
    }
    next.starts_with(prev) || prev.starts_with(next)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct BoxRect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

impl BoxRect {
    fn from_center(cx: i32, cy: i32, w: i32, h: i32, sw: i32, sh: i32) -> Self {
        let max_l = (sw - EDGE_MARGIN - w).max(EDGE_MARGIN);
        let max_t = (sh - EDGE_MARGIN - h).max(EDGE_MARGIN);
        let left = (cx - w / 2).clamp(EDGE_MARGIN.min(max_l), max_l);
        let top = (cy - h / 2).clamp(EDGE_MARGIN.min(max_t), max_t);
        Self {
            left,
            top,
            right: (left + w).min(sw),
            bottom: (top + h).min(sh),
        }
    }

    fn center(self) -> (f32, f32) {
        (
            (self.left + self.right) as f32 * 0.5,
            (self.top + self.bottom) as f32 * 0.5,
        )
    }

    fn contains_padded(self, pt: (i32, i32), pad: i32) -> bool {
        pt.0 >= self.left - pad
            && pt.0 <= self.right + pad
            && pt.1 >= self.top - pad
            && pt.1 <= self.bottom + pad
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Zone {
    Top,
    UpperCenter,
    Bottom,
    Center,
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

fn zone_rect(zone: Zone, w: i32, h: i32, sw: i32, sh: i32) -> BoxRect {
    let cx = match zone {
        Zone::TopLeft | Zone::BottomLeft => EDGE_MARGIN + w / 2,
        Zone::TopRight | Zone::BottomRight => sw - EDGE_MARGIN - w / 2,
        _ => sw / 2,
    };
    let cy = match zone {
        Zone::Top | Zone::TopLeft | Zone::TopRight => TOP_MARGIN + h / 2,
        Zone::UpperCenter => (sh * 22 / 100).max(TOP_MARGIN + h / 2),
        Zone::Center => sh / 2,
        Zone::Bottom | Zone::BottomLeft | Zone::BottomRight => sh - BOTTOM_MARGIN - h / 2,
    };
    BoxRect::from_center(cx, cy, w, h, sw, sh)
}

fn point_rect(px: i32, py: i32, w: i32, h: i32, sw: i32, sh: i32, cursor: Option<(i32, i32)>) -> BoxRect {
    let above_cy = py - POINT_GAP - h / 2;
    let below_cy = py + POINT_GAP + h / 2;
    let fits_above = py - POINT_GAP - h >= TOP_MARGIN;
    let fits_below = py + POINT_GAP + h <= sh - EDGE_MARGIN;
    let primary = if fits_above {
        BoxRect::from_center(px, above_cy, w, h, sw, sh)
    } else if fits_below {
        BoxRect::from_center(px, below_cy, w, h, sw, sh)
    } else {
        BoxRect::from_center(px, above_cy, w, h, sw, sh)
    };
    if let Some(c) = cursor {
        if primary.contains_padded(c, 16) {
            let alt = if fits_above && fits_below {
                BoxRect::from_center(px, below_cy, w, h, sw, sh)
            } else {
                BoxRect::from_center(px, above_cy, w, h, sw, sh)
            };
            if !alt.contains_padded(c, 16) {
                return alt;
            }
        }
    }
    primary
}

fn compute_target_rect(
    sw: i32,
    sh: i32,
    w: i32,
    h: i32,
    anchor: Anchor,
    kind: CaptionKind,
    cursor: Option<(i32, i32)>,
    avoid_point: Option<(i32, i32)>,
) -> BoxRect {
    match anchor {
        Anchor::Point(px, py) => point_rect(px, py, w, h, sw, sh, cursor),
        Anchor::NearCursor => match cursor {
            Some((cx, cy)) => point_rect(cx, cy, w, h, sw, sh, None),
            None => zone_rect(Zone::Top, w, h, sw, sh),
        },
        Anchor::Top => zone_rect(Zone::Top, w, h, sw, sh),
        Anchor::Bottom => zone_rect(Zone::Bottom, w, h, sw, sh),
        Anchor::Center => zone_rect(Zone::Center, w, h, sw, sh),
        Anchor::TopLeft => zone_rect(Zone::TopLeft, w, h, sw, sh),
        Anchor::TopRight => zone_rect(Zone::TopRight, w, h, sw, sh),
        Anchor::BottomLeft => zone_rect(Zone::BottomLeft, w, h, sw, sh),
        Anchor::BottomRight => zone_rect(Zone::BottomRight, w, h, sw, sh),
        Anchor::Auto => {
            let candidates: &[Zone] = match kind {
                CaptionKind::Status => &[Zone::Top, Zone::TopRight, Zone::TopLeft, Zone::Bottom],
                CaptionKind::Confirm => &[Zone::UpperCenter, Zone::Bottom, Zone::Top],
                CaptionKind::User => &[Zone::Bottom, Zone::Top, Zone::BottomLeft, Zone::BottomRight],
                CaptionKind::Reply | CaptionKind::Notice => &[
                    Zone::Bottom,
                    Zone::Top,
                    Zone::TopRight,
                    Zone::BottomRight,
                    Zone::TopLeft,
                    Zone::BottomLeft,
                ],
            };
            for &z in candidates {
                let r = zone_rect(z, w, h, sw, sh);
                let hits_cursor = cursor.is_some_and(|pt| r.contains_padded(pt, AVOID_PAD));
                let hits_focus = avoid_point.is_some_and(|pt| r.contains_padded(pt, AVOID_PAD));
                if !hits_cursor && !hits_focus {
                    return r;
                }
            }
            // Fallback: avoid cursor at minimum, else first preferred zone.
            if let Some(pt) = cursor {
                for &z in candidates {
                    let r = zone_rect(z, w, h, sw, sh);
                    if !r.contains_padded(pt, AVOID_PAD / 2) {
                        return r;
                    }
                }
            }
            zone_rect(candidates[0], w, h, sw, sh)
        }
    }
}

fn draw_ring(cv: &mut Canvas, c: &CircleItem, now: Instant) {
    let age = now.saturating_duration_since(c.born).as_secs_f32();
    let rem = c.until.saturating_duration_since(now).as_secs_f32();
    let fade_in = ease_out_cubic(age / 0.16);
    let fade_out = ease_out_cubic(rem / 0.25);
    let alpha = (fade_in * fade_out).clamp(0.0, 1.0);
    if alpha <= 0.005 {
        return;
    }

    // Subtle Skydive pulse on the main ring plus an expanding faint halo.
    let pulse = 1.0 + 0.04 * (age * 6.0).sin();
    let rf = c.r as f32 * pulse;
    let halo_phase = (age * 1.4).fract();
    let halo_r = c.r as f32 * (1.0 + 0.35 * halo_phase);
    let halo_a = (1.0 - halo_phase) * 0.35 * alpha;

    let bound = (halo_r.ceil() as i32) + 2;
    let x0 = c.x.saturating_sub(bound).max(0);
    let x1 = c.x.saturating_add(bound).min(cv.w - 1);
    let y0 = c.y.saturating_sub(bound).max(0);
    let y1 = c.y.saturating_add(bound).min(cv.h - 1);

    for y in y0..=y1 {
        let dy = (y - c.y) as f32;
        for x in x0..=x1 {
            let dx = (x - c.x) as f32;
            let d = (dx * dx + dy * dy).sqrt();
            let ring_cov = (0.5 + (d - (rf - RING)).min(rf - d)).clamp(0.0, 1.0) * alpha;
            let halo_cov = (0.5 + (d - (halo_r - 2.0)).min(halo_r - d)).clamp(0.0, 1.0) * halo_a;
            let a = ring_cov.max(halo_cov);
            if a > 0.002 {
                let idx = (y * cv.w + x) as usize;
                cv.px[idx] = blend_over(cv.px[idx], ORANGE.0, ORANGE.1, ORANGE.2, a);
            }
        }
    }
}

// Signed distance to a rounded rectangle centered at (cx, cy) with half-extents (hx, hy) and radius r.
fn rounded_box_sdf(px: f32, py: f32, cx: f32, cy: f32, hx: f32, hy: f32, r: f32) -> f32 {
    let qx = (px - cx).abs() - (hx - r).max(0.0);
    let qy = (py - cy).abs() - (hy - r).max(0.0);
    let out = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
    let inside = qx.max(qy).min(0.0);
    out + inside - r
}

// Draws a Skydive-style floating glass pill caption with smooth entrance/exit, spring-glided
// dynamic positioning, soft drop shadow, subtle glass border, optional pulsing indicator dot,
// and antialiased GDI text. Returns true if another animation frame is needed.
fn draw_caption(
    cv: &mut Canvas,
    dc: HDC,
    cap: &mut CaptionItem,
    now: Instant,
    cursor: Option<(i32, i32)>,
    avoid_point: Option<(i32, i32)>,
) -> bool {
    let mut buf = cap.text.clone();
    let dot_w = if cap.kind.has_dot() { DOT_SLOT } else { 0 };
    let max_text_w = (cv.w * 3 / 5 - 2 * PAD_X - dot_w).max(200);
    let mut m = RECT {
        left: 0,
        top: 0,
        right: max_text_w,
        bottom: 0,
    };
    let fmt = (if cap.kind.has_dot() { DT_LEFT } else { DT_CENTER }) | DT_WORDBREAK | DT_NOPREFIX;
    // SAFETY: dc is our memory DC with the DIB and font selected.
    unsafe { DrawTextW(dc, &mut buf, &mut m, fmt | DT_CALCRECT) };
    let tw = m.right.min(max_text_w).max(1);
    let th = m.bottom.min(cv.h / 2).max(1);

    let target_w = (tw + 2 * PAD_X + dot_w).min(cv.w - 2 * EDGE_MARGIN);
    let target_h = (th + 2 * PAD_Y).min(cv.h / 2);

    let target_rect = compute_target_rect(
        cv.w,
        cv.h,
        target_w,
        target_h,
        cap.anchor,
        cap.kind,
        cursor,
        avoid_point,
    );
    let (target_cx, target_cy) = target_rect.center();

    let dt = now
        .saturating_duration_since(cap.last_frame)
        .as_secs_f32()
        .min(0.1);
    cap.last_frame = now;

    // Spring-glide position & size when transitioning; snap on first frame so entrance animates cleanly.
    let (cur_cx, cur_cy, cur_w, cur_h, moving) = match (cap.cur_cx, cap.cur_cy, cap.cur_w, cap.cur_h) {
        (Some(cx), Some(cy), Some(cw), Some(ch)) => {
            let pf = smooth_factor(dt, POS_SMOOTH_RATE);
            let sf = smooth_factor(dt, SIZE_SMOOTH_RATE);
            let ncx = cx + (target_cx - cx) * pf;
            let ncy = cy + (target_cy - cy) * pf;
            let ncw = cw + (target_w as f32 - cw) * sf;
            let nch = ch + (target_h as f32 - ch) * sf;
            let moving = (target_cx - ncx).abs() > SETTLE_EPS
                || (target_cy - ncy).abs() > SETTLE_EPS
                || (target_w as f32 - ncw).abs() > SETTLE_EPS
                || (target_h as f32 - nch).abs() > SETTLE_EPS;
            if moving {
                (ncx, ncy, ncw, nch, true)
            } else {
                (target_cx, target_cy, target_w as f32, target_h as f32, false)
            }
        }
        _ => (target_cx, target_cy, target_w as f32, target_h as f32, false),
    };
    cap.cur_cx = Some(cur_cx);
    cap.cur_cy = Some(cur_cy);
    cap.cur_w = Some(cur_w);
    cap.cur_h = Some(cur_h);

    // Entrance & exit animation curves.
    let age = now.saturating_duration_since(cap.born).as_secs_f32();
    let rem = cap.until.saturating_duration_since(now).as_secs_f32();
    let update_age = now.saturating_duration_since(cap.updated).as_secs_f32();

    let enter_p = ease_out_cubic(age / ENTER_S);
    let exit_p = if rem < EXIT_S {
        1.0 - ease_in_cubic((EXIT_S - rem) / EXIT_S)
    } else {
        1.0
    };
    let alpha = (enter_p * exit_p).clamp(0.0, 1.0);
    if alpha <= 0.005 {
        return rem > 0.0;
    }

    // Subtle directional slide + signature Skydive bloom: expands horizontally from a circular dot
    // into a full capsule pill on entrance, and contracts cleanly on exit.
    let top_half = cur_cy < (cv.h as f32 * 0.45);
    let dir = if top_half { -1.0 } else { 1.0 };
    let slide_in = (1.0 - enter_p) * 10.0 * dir;
    let slide_out = (1.0 - exit_p) * -6.0 * dir;
    let anim_cy = cur_cy + slide_in + slide_out;

    let bloom = (enter_p * exit_p).clamp(0.0, 1.0);
    let box_h = cur_h.round().max(1.0);
    let full_w = cur_w.round().max(box_h);
    let box_w = (box_h + (full_w - box_h) * bloom).round().max(box_h);
    let hx = box_w * 0.5;
    let hy = box_h * 0.5;
    let corner_r = hy.min(MAX_CORNER_R);

    // Reveal text smoothly once the capsule blooms past ~30% width, and fade it before collapse.
    let text_reveal = ((enter_p - 0.25) / 0.75).clamp(0.0, 1.0)
        * ((exit_p - 0.20) / 0.80).clamp(0.0, 1.0);
    let text_alpha = text_reveal * (0.76 + 0.24 * ease_out_cubic(update_age / TEXT_POP_S));

    let left = ((cur_cx - hx).floor() as i32).clamp(0, cv.w - 1);
    let right = ((cur_cx + hx).ceil() as i32).clamp(left + 1, cv.w);
    let top = ((anim_cy - hy).floor() as i32).clamp(0, cv.h - 1);
    let bottom = ((anim_cy + hy).ceil() as i32).clamp(top + 1, cv.h);

    // 1. Capture GDI text coverage inside the text rect without destroying existing overlay pixels.
    let text_left = (left + PAD_X + dot_w).clamp(0, cv.w - 1);
    let text_top = (top + ((bottom - top - th) / 2).max(0)).clamp(0, cv.h - 1);
    let text_right = (text_left + tw).clamp(text_left, cv.w);
    let text_bottom = (text_top + th).clamp(text_top, cv.h);
    let text_w = (text_right - text_left).max(0) as usize;
    let text_h = (text_bottom - text_top).max(0) as usize;

    let mut saved_bg = Vec::with_capacity(text_w * text_h);
    for y in text_top..text_bottom {
        let row_start = (y * cv.w + text_left) as usize;
        saved_bg.extend_from_slice(&cv.px[row_start..row_start + text_w]);
        cv.px[row_start..row_start + text_w].fill(0);
    }

    if text_w > 0 && text_h > 0 {
        let mut rc = RECT {
            left: text_left,
            top: text_top,
            right: text_right,
            bottom: text_bottom,
        };
        // SAFETY: dc has our DIB and font selected; rc lies inside the DIB.
        unsafe { DrawTextW(dc, &mut buf, &mut rc, fmt) };
    }

    let mut glyph_cov = vec![0u8; text_w * text_h];
    for (row_idx, y) in (text_top..text_bottom).enumerate() {
        let row_start = (y * cv.w + text_left) as usize;
        let dst_row = row_idx * text_w;
        for col in 0..text_w {
            glyph_cov[dst_row + col] = ((cv.px[row_start + col] >> 16) & 0xFF) as u8;
            cv.px[row_start + col] = saved_bg[dst_row + col];
        }
    }

    // 2. Composite soft drop shadow + dark frosted glass pill + 1px hairline border.
    let s_left = (left - SHADOW_PAD).max(0);
    let s_right = (right + SHADOW_PAD).min(cv.w);
    let s_top = (top - SHADOW_PAD).max(0);
    let s_bottom = (bottom + SHADOW_PAD + SHADOW_OFFSET_Y as i32).min(cv.h);

    let ((bg_top_r, bg_top_g, bg_top_b), (bg_bot_r, bg_bot_g, bg_bot_b), bg_max_a) =
        cap.kind.bg_colors();
    let (brd_r, brd_g, brd_b, brd_a) = cap.kind.border_color();

    for y in s_top..s_bottom {
        let py = y as f32 + 0.5;
        let grad_t = ((py - (anim_cy - hy)) / box_h).clamp(0.0, 1.0);
        let bg_r = bg_top_r + (bg_bot_r - bg_top_r) * grad_t;
        let bg_g = bg_top_g + (bg_bot_g - bg_top_g) * grad_t;
        let bg_b = bg_top_b + (bg_bot_b - bg_top_b) * grad_t;

        for x in s_left..s_right {
            let px = x as f32 + 0.5;
            let idx = (y * cv.w + x) as usize;

            // Soft elevation shadow underneath the pill.
            let sd_shadow = rounded_box_sdf(
                px,
                py - SHADOW_OFFSET_Y,
                cur_cx,
                anim_cy,
                hx,
                hy,
                corner_r,
            );
            if sd_shadow < SHADOW_PAD as f32 {
                let norm = (sd_shadow.max(0.0) / SHADOW_PAD as f32).clamp(0.0, 1.0);
                let falloff = (1.0 - norm).powi(2);
                let sa = falloff * 0.30 * alpha;
                if sa > 0.002 {
                    cv.px[idx] = blend_over(cv.px[idx], 0.0, 0.0, 0.0, sa);
                }
            }

            // Glass pill body + crisp inner hairline border.
            let sd = rounded_box_sdf(px, py, cur_cx, anim_cy, hx, hy, corner_r);
            let fill_cov = (0.5 - sd).clamp(0.0, 1.0);
            if fill_cov > 0.001 {
                cv.px[idx] = blend_over(cv.px[idx], bg_r, bg_g, bg_b, fill_cov * bg_max_a * alpha);
                // 1.2px inner border, slightly brighter along the top edge for glass sheen.
                let inner_dist = -sd;
                if inner_dist > 0.0 && inner_dist < 1.6 {
                    let edge_cov = (1.0 - (inner_dist - 0.6).abs()).clamp(0.0, 1.0);
                    let top_boost = 1.0 + 0.35 * (1.0 - grad_t);
                    cv.px[idx] = blend_over(
                        cv.px[idx],
                        brd_r,
                        brd_g,
                        brd_b,
                        (edge_cov * brd_a * top_boost * alpha).min(1.0),
                    );
                }
            }
        }
    }

    // 3. Optional animated pulsing Skydive status/confirm indicator dot.
    if cap.kind.has_dot() {
        let dot_cx = left as f32 + PAD_X as f32 + 5.0;
        let dot_cy = anim_cy;
        let pulse = 0.5 + 0.5 * (age * 4.5 + PI * 0.5).sin();
        let (dr, dg, db) = cap.kind.dot_color();
        let halo_r = 10.0 + 2.5 * pulse;
        let core_r = 4.2;
        let d_left = ((dot_cx - halo_r).floor() as i32).max(0);
        let d_right = ((dot_cx + halo_r).ceil() as i32).min(cv.w - 1);
        let d_top = ((dot_cy - halo_r).floor() as i32).max(0);
        let d_bottom = ((dot_cy + halo_r).ceil() as i32).min(cv.h - 1);
        for y in d_top..=d_bottom {
            let dy = y as f32 + 0.5 - dot_cy;
            for x in d_left..=d_right {
                let dx = x as f32 + 0.5 - dot_cx;
                let dist = (dx * dx + dy * dy).sqrt();
                let idx = (y * cv.w + x) as usize;
                if dist < halo_r {
                    let halo = (1.0 - dist / halo_r).powi(2) * (0.25 + 0.25 * pulse) * alpha;
                    cv.px[idx] = blend_over(cv.px[idx], dr, dg, db, halo);
                }
                let core = (core_r + 0.5 - dist).clamp(0.0, 1.0) * (0.75 + 0.25 * pulse) * alpha;
                if core > 0.002 {
                    cv.px[idx] = blend_over(cv.px[idx], dr, dg, db, core);
                }
            }
        }
    }

    // 4. Composite crisp antialiased text onto the pill (clipped to the current blooming capsule).
    let (tr, tg, tb) = cap.text_rgb.unwrap_or_else(|| cap.kind.text_color());
    if text_alpha > 0.01 {
        for (row_idx, y) in (text_top..text_bottom).enumerate() {
            let py = y as f32 + 0.5;
            let row_start = (y * cv.w + text_left) as usize;
            let src_row = row_idx * text_w;
            for col in 0..text_w {
                let cov = glyph_cov[src_row + col];
                if cov > 0 {
                    let px = (text_left + col as i32) as f32 + 0.5;
                    let sd = rounded_box_sdf(px, py, cur_cx, anim_cy, (hx - 6.0).max(1.0), hy, corner_r);
                    let clip = (0.5 - sd).clamp(0.0, 1.0);
                    if clip > 0.01 {
                        let ta = (cov as f32 / 255.0) * text_alpha * clip;
                        cv.px[row_start + col] = blend_over(cv.px[row_start + col], tr, tg, tb, ta);
                    }
                }
            }
        }
    }

    // Keep 60fps timer running while entering, exiting, gliding, morphing, pulsing, or live-dodging cursor.
    let animating = age < ENTER_S
        || rem <= EXIT_S
        || update_age < TEXT_POP_S
        || moving
        || cap.kind.has_dot()
        || matches!(cap.anchor, Anchor::Auto | Anchor::NearCursor);
    animating
}

struct Surface {
    dc: HDC,
    px: *mut u32,
    w: i32,
    h: i32,
    old_bmp: HGDIOBJ,
    old_font: HGDIOBJ,
}

fn current_cursor() -> Option<(i32, i32)> {
    let mut pt = POINT::default();
    // SAFETY: plain Win32 call writing to a stack POINT.
    unsafe { GetCursorPos(&mut pt).ok().map(|()| (pt.x, pt.y)) }
}

fn redraw(hwnd: HWND, s: &Surface) {
    let now = Instant::now();
    let cursor = current_cursor();
    let mut state = lock(&STATE);
    state.circles.retain(|c| c.until > now);
    if state.caption.as_ref().is_some_and(|c| c.until <= now) {
        state.caption = None;
    }
    if state
        .last_focus
        .is_some_and(|(_, _, t)| now.saturating_duration_since(t) > FOCUS_TTL)
    {
        state.last_focus = None;
    }

    // SAFETY: px points at the DIB's w*h pixels, alive as long as the Surface; only this thread touches it.
    let px = unsafe { std::slice::from_raw_parts_mut(s.px, (s.w * s.h) as usize) };
    px.fill(0);
    let mut cv = Canvas {
        px,
        w: s.w,
        h: s.h,
    };

    let mut need_anim = !state.circles.is_empty();
    for c in state.circles.iter() {
        draw_ring(&mut cv, c, now);
    }

    let avoid_point = state.last_focus.map(|(x, y, _)| (x, y));
    if let Some(cap) = state.caption.as_mut() {
        if draw_caption(&mut cv, s.dc, cap, now, cursor, avoid_point) {
            need_anim = true;
        }
    }

    let next_wake_ms: Option<u32> = if need_anim {
        Some(FRAME_MS)
    } else {
        let next_circle = state.circles.iter().map(|c| c.until).min();
        let next_caption = state.caption.as_ref().map(|c| {
            let fade_start = c
                .until
                .checked_sub(Duration::from_secs_f32(EXIT_S))
                .unwrap_or(c.until);
            if fade_start > now {
                fade_start
            } else {
                c.until
            }
        });
        next_circle
            .into_iter()
            .chain(next_caption)
            .min()
            .map(|t| {
                t.saturating_duration_since(now)
                    .as_millis()
                    .clamp(1, u32::MAX as u128) as u32
            })
    };
    drop(state);

    let blend = BLENDFUNCTION {
        BlendOp: AC_SRC_OVER as u8,
        BlendFlags: 0,
        SourceConstantAlpha: 255,
        AlphaFormat: AC_SRC_ALPHA as u8,
    };
    // SAFETY: hwnd and dc are ours and alive on this thread.
    unsafe {
        let _ = UpdateLayeredWindow(
            hwnd,
            None,
            Some(&POINT { x: 0, y: 0 }),
            Some(&SIZE { cx: s.w, cy: s.h }),
            Some(s.dc),
            Some(&POINT { x: 0, y: 0 }),
            COLORREF(0),
            Some(&blend),
            ULW_ALPHA,
        );
        match next_wake_ms {
            Some(ms) => {
                SetTimer(Some(hwnd), TIMER_ID, ms, None);
            }
            None => {
                let _ = KillTimer(Some(hwnd), TIMER_ID);
            }
        }
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    // SAFETY: forwarding the unmodified window-procedure arguments.
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}

// SAFETY (all fns below): plain Win32 calls on the overlay thread with handles it created.
unsafe fn create_surface(w: i32, h: i32) -> Result<Surface, String> {
    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits = std::ptr::null_mut();
    unsafe {
        let dc = CreateCompatibleDC(None);
        let bmp = match CreateDIBSection(Some(dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
            Ok(b) => b,
            Err(e) => {
                let _ = DeleteDC(dc);
                return Err(format!("CreateDIBSection: {e}"));
            }
        };
        let font = CreateFontW(
            FONT_PX,
            0,
            0,
            0,
            FW_SEMIBOLD.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            ANTIALIASED_QUALITY,
            0,
            w!("Segoe UI"),
        );
        let old_bmp = SelectObject(dc, bmp.into());
        let old_font = SelectObject(dc, font.into());
        SetBkMode(dc, TRANSPARENT);
        SetTextColor(dc, COLORREF(0x00FF_FFFF));
        Ok(Surface {
            dc,
            px: bits.cast(),
            w,
            h,
            old_bmp,
            old_font,
        })
    }
}

unsafe fn destroy_surface(s: Surface) {
    unsafe {
        let bmp = SelectObject(s.dc, s.old_bmp);
        let font = SelectObject(s.dc, s.old_font);
        let _ = DeleteObject(bmp);
        let _ = DeleteObject(font);
        let _ = DeleteDC(s.dc);
    }
}

unsafe fn create_window(w: i32, h: i32) -> Result<HWND, String> {
    unsafe {
        let inst = GetModuleHandleW(None).map_err(|e| e.to_string())?;
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: inst.into(),
            lpszClassName: CLASS,
            ..Default::default()
        };
        // 0 also means "already registered" after a stop/start in the same process; CreateWindowExW reports real failures.
        RegisterClassW(&wc);
        let hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            CLASS,
            None,
            WS_POPUP,
            0,
            0,
            w,
            h,
            None,
            None,
            Some(inst.into()),
            None,
        )
        .map_err(|e| format!("CreateWindowExW: {e}"))?;
        if let Err(e) = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) {
            let _ = DestroyWindow(hwnd);
            return Err(format!("SetWindowDisplayAffinity: {e}"));
        }
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        Ok(hwnd)
    }
}

fn overlay_thread(ready: mpsc::Sender<Result<u32, String>>) {
    let mut msg = MSG::default();
    // SAFETY: plain Win32 calls; the window and surface are destroyed before the thread exits.
    unsafe {
        let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
        // ponytail: sized once at start to the primary monitor (origin 0,0); restart after a resolution change.
        let (w, h) = (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN));
        let hwnd = match create_window(w, h) {
            Ok(h) => h,
            Err(e) => {
                let _ = ready.send(Err(e));
                return;
            }
        };
        let surface = match create_surface(w, h) {
            Ok(s) => s,
            Err(e) => {
                let _ = DestroyWindow(hwnd);
                let _ = ready.send(Err(e));
                return;
            }
        };
        let _ = ready.send(Ok(GetCurrentThreadId()));
        redraw(hwnd, &surface);
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            if msg.message == WM_REDRAW || (msg.message == WM_TIMER && msg.hwnd == hwnd) {
                redraw(hwnd, &surface);
            } else {
                DispatchMessageW(&msg);
            }
        }
        let _ = KillTimer(Some(hwnd), TIMER_ID);
        let _ = DestroyWindow(hwnd);
        destroy_surface(surface);
        let _ = UnregisterClassW(CLASS, GetModuleHandleW(None).ok().map(Into::into));
    }
}

pub(crate) fn start_overlay() -> Result<(), String> {
    let mut t = lock(&THREAD);
    if t.is_some() {
        return Ok(());
    }
    let (tx, rx) = mpsc::channel();
    let handle = std::thread::Builder::new()
        .name("deskdive-overlay".into())
        .spawn(move || overlay_thread(tx))
        .map_err(|e| e.to_string())?;
    match rx.recv().map_err(|e| e.to_string()).and_then(|r| r) {
        Ok(tid) => {
            *t = Some((tid, handle));
            Ok(())
        }
        Err(e) => {
            let _ = handle.join();
            Err(e)
        }
    }
}

pub(crate) fn stop_overlay() -> Result<(), String> {
    let Some((tid, handle)) = lock(&THREAD).take() else {
        return Ok(());
    };
    // SAFETY: tid is our live overlay thread, which owns a message queue.
    unsafe { PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0)) }.map_err(|e| e.to_string())?;
    handle
        .join()
        .map_err(|_| "overlay thread panicked".to_string())
}

// Not started: the change is kept and shown (if still live) on the next start().
fn post_redraw() {
    if let Some((tid, _)) = lock(&THREAD).as_ref() {
        // SAFETY: tid is our live overlay thread. A full queue only drops this repaint.
        let _ = unsafe { PostThreadMessageW(*tid, WM_REDRAW, WPARAM(0), LPARAM(0)) };
    }
}

fn set_caption(
    text: Vec<u16>,
    ms: u64,
    anchor: Anchor,
    kind: CaptionKind,
    text_rgb: Option<(f32, f32, f32)>,
) {
    let now = Instant::now();
    let until = now + Duration::from_millis(ms);
    let mut state = lock(&STATE);
    if let Anchor::Point(px, py) = anchor {
        state.last_focus = Some((px, py, now));
    }
    let next_caption = match state.caption.take() {
        Some(prev) if prev.until > now => {
            // Smoothly morph and glide from the existing visible pill instead of snapping.
            let streaming = prev.kind == kind && is_streaming_continuation(&prev.text, &text);
            CaptionItem {
                text,
                born: prev.born,
                updated: if streaming { prev.updated } else { now },
                until,
                anchor,
                kind,
                text_rgb,
                cur_cx: prev.cur_cx,
                cur_cy: prev.cur_cy,
                cur_w: prev.cur_w,
                cur_h: prev.cur_h,
                last_frame: prev.last_frame,
            }
        }
        _ => CaptionItem {
            text,
            born: now,
            updated: now,
            until,
            anchor,
            kind,
            text_rgb,
            cur_cx: None,
            cur_cy: None,
            cur_w: None,
            cur_h: None,
            last_frame: now,
        },
    };
    state.caption = Some(next_caption);
    drop(state);
    post_redraw();
}

#[pyfunction]
#[pyo3(signature = (text, ms, x=None, y=None, anchor=None, kind=None, color=None))]
pub fn overlay_text(
    py: Python<'_>,
    text: &str,
    ms: u64,
    x: Option<i32>,
    y: Option<i32>,
    anchor: Option<&str>,
    kind: Option<&str>,
    color: Option<&str>,
) {
    // DrawTextW crashes on an empty buffer; an empty caption draws nothing anyway.
    if text.is_empty() {
        return;
    }
    let text: Vec<u16> = text.encode_utf16().collect();
    let anchor = Anchor::parse(x, y, anchor);
    let kind = CaptionKind::parse(kind);
    let text_rgb = parse_color(color);
    py.detach(|| set_caption(text, ms, anchor, kind, text_rgb));
}

#[pyfunction]
pub fn overlay_circle(py: Python<'_>, x: i32, y: i32, radius: u32, ms: u64) {
    let r = radius.min(10_000) as i32;
    let now = Instant::now();
    py.detach(|| {
        let mut state = lock(&STATE);
        state.circles.push(CircleItem {
            x,
            y,
            r,
            born: now,
            until: now + Duration::from_millis(ms),
        });
        state.last_focus = Some((x, y, now));
        drop(state);
        post_redraw();
    });
}

#[pyfunction]
pub fn overlay_clear(py: Python<'_>) {
    py.detach(|| {
        let mut state = lock(&STATE);
        state.circles.clear();
        state.caption = None;
        drop(state);
        post_redraw();
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_reply_avoids_cursor_at_bottom() {
        let r = compute_target_rect(
            1920,
            1080,
            400,
            60,
            Anchor::Auto,
            CaptionKind::Reply,
            Some((960, 980)),
            None,
        );
        // Should dodge upward to top-center when the cursor sits in the bottom zone.
        assert!(r.top < 120, "expected top zone, got {r:?}");
    }

    #[test]
    fn auto_status_prefers_top_and_dodges_cursor() {
        let top = compute_target_rect(
            1920,
            1080,
            260,
            52,
            Anchor::Auto,
            CaptionKind::Status,
            Some((960, 600)),
            None,
        );
        assert!(top.top < 120, "status should prefer top-center: {top:?}");

        let dodged = compute_target_rect(
            1920,
            1080,
            260,
            52,
            Anchor::Auto,
            CaptionKind::Status,
            Some((960, 60)),
            None,
        );
        assert!(
            !dodged.contains_padded((960, 60), 10),
            "status should dodge cursor at top-center: {dodged:?}"
        );
    }

    #[test]
    fn point_anchor_places_above_or_below_and_clamps_on_screen() {
        let above = compute_target_rect(
            1920,
            1080,
            300,
            54,
            Anchor::Point(500, 500),
            CaptionKind::Status,
            None,
            None,
        );
        assert!(above.bottom <= 500 - POINT_GAP + 1, "expected above point: {above:?}");

        let near_top = compute_target_rect(
            1920,
            1080,
            300,
            54,
            Anchor::Point(50, 20),
            CaptionKind::Status,
            None,
            None,
        );
        assert!(near_top.top >= 20 + POINT_GAP - 1, "expected below top edge: {near_top:?}");
        assert!(near_top.left >= EDGE_MARGIN, "expected clamped left margin: {near_top:?}");
    }

    #[test]
    fn streaming_continuation_detects_growing_text() {
        let a: Vec<u16> = "Opening".encode_utf16().collect();
        let b: Vec<u16> = "Opening Spotify...".encode_utf16().collect();
        let c: Vec<u16> = "Done.".encode_utf16().collect();
        assert!(is_streaming_continuation(&a, &b));
        assert!(!is_streaming_continuation(&b, &c));
    }

    #[test]
    fn easing_bounds_are_monotonic() {
        assert_eq!(ease_out_cubic(0.0), 0.0);
        assert_eq!(ease_out_cubic(1.0), 1.0);
        assert!(ease_out_cubic(0.5) > 0.5);
        assert_eq!(ease_in_cubic(0.0), 0.0);
        assert_eq!(ease_in_cubic(1.0), 1.0);
        assert!(ease_in_cubic(0.5) < 0.5);
    }
}
