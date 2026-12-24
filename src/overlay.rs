use std::f32::consts::PI;
use std::sync::{mpsc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use pyo3::prelude::*;

use crate::ink::{self, InkText, Mark, Shape};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, CreateFontW, DeleteDC, DeleteObject, DrawTextW,
    GetMonitorInfoW, MonitorFromPoint, SelectObject, SetBkMode, SetTextColor, AC_SRC_ALPHA,
    AC_SRC_OVER, ANTIALIASED_QUALITY, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION,
    CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET, DIB_RGB_COLORS, DT_CALCRECT, DT_CENTER, DT_LEFT,
    DRAW_TEXT_FORMAT, DT_END_ELLIPSIS, DT_SINGLELINE, DT_NOPREFIX, DT_WORDBREAK, FW_BOLD, FW_NORMAL, FW_SEMIBOLD, HDC, HGDIOBJ, MONITORINFO, MONITOR_DEFAULTTOPRIMARY,
    OUT_DEFAULT_PRECIS, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW,
    GetSystemMetrics, KillTimer, PeekMessageW, PostThreadMessageW, RegisterClassW, SetTimer,
    SetWindowDisplayAffinity, SetWindowPos, ShowWindow, UnregisterClassW, UpdateLayeredWindow,
    HWND_TOPMOST, MSG, PM_NOREMOVE, SM_CXSCREEN, SM_CYSCREEN, SWP_NOACTIVATE, SW_HIDE, SW_SHOWNOACTIVATE,
    ULW_ALPHA, WDA_EXCLUDEFROMCAPTURE, WM_APP, WM_DISPLAYCHANGE, WM_DPICHANGED, WM_QUIT, WM_TIMER,
    WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_EX_TRANSPARENT, WS_POPUP,
};

const CLASS: PCWSTR = w!("DeskSurfOverlay");
const WM_REDRAW: u32 = WM_APP + 1;
const WM_DISPLAY_REFRESH: u32 = WM_APP + 2;
const DEFAULT_DPI: u32 = 96;
const TIMER_ID: usize = 1;
const FRAME_MS: u32 = 16; // ~60 fps while animating
// A caption that only pulses its dot or watches for the cursor redraws this often. Every redraw repaints the whole
// screen-sized window, and at 60 fps that slowed input and screen capture enough to hand the model stale screenshots.
const IDLE_FRAME_MS: u32 = 100;

// Typography and pill layout (base 96 DPI pixels; scaled via DpiMetrics).
const FONT_PX: i32 = 14;
const INK_FONT_PX: i32 = 30;
const BADGE_FONT_PX: i32 = 15;
const PAD_X: i32 = 11;
const PAD_Y: i32 = 5;
const DOT_SLOT: i32 = 22;
const MAX_CORNER_R: f32 = 28.0;
const SHADOW_PAD: i32 = 16;
const SHADOW_OFFSET_Y: f32 = 5.0;

// Dynamic positioning margins and avoidance (base 96 DPI pixels).
const EDGE_MARGIN: i32 = 36;
const TOP_MARGIN: i32 = 52;
const BOTTOM_MARGIN: i32 = 80;
const POINT_GAP: i32 = 36;
const AVOID_PAD: i32 = 44;
const FOCUS_TTL: Duration = Duration::from_secs(6);

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct DpiMetrics {
    dpi: u32,
    pub(crate) scale: f32,
    font_px: i32,
    pub(crate) ink_font_px: i32,
    badge_font_px: i32,
    pad_x: i32,
    pad_y: i32,
    dot_slot: i32,
    max_corner_r: f32,
    shadow_pad: i32,
    shadow_offset_y: f32,
    pub(crate) edge_margin: i32,
    top_margin: i32,
    bottom_margin: i32,
    point_gap: i32,
    avoid_pad: i32,
}

impl DpiMetrics {
    pub(crate) fn for_dpi(dpi: u32) -> Self {
        let dpi = if dpi == 0 {
            DEFAULT_DPI
        } else {
            dpi.clamp(72, 480)
        };
        let scale = dpi as f32 / DEFAULT_DPI as f32;
        let px = |base: i32| ((base as f32) * scale).round().max(1.0) as i32;
        Self {
            dpi,
            scale,
            font_px: px(FONT_PX),
            ink_font_px: px(INK_FONT_PX),
            badge_font_px: px(BADGE_FONT_PX),
            pad_x: px(PAD_X),
            pad_y: px(PAD_Y),
            dot_slot: px(DOT_SLOT),
            max_corner_r: MAX_CORNER_R * scale,
            shadow_pad: px(SHADOW_PAD),
            shadow_offset_y: SHADOW_OFFSET_Y * scale,
            edge_margin: px(EDGE_MARGIN),
            top_margin: px(TOP_MARGIN),
            bottom_margin: px(BOTTOM_MARGIN),
            point_gap: px(POINT_GAP),
            avoid_pad: px(AVOID_PAD),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StatusKind {
    Starting,  // starting / reconnecting -> blue
    Listening, // listening -> teal
    Working,   // thinking / acting -> purple
    Attention, // confirmation / handoff -> amber
    Error,     // fault -> red
}

impl StatusKind {
    fn parse(status: Option<&str>) -> Option<Self> {
        match status
            .map(str::trim)
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            None | Some("" | "none" | "idle" | "user" | "stopped") => None,
            Some("starting" | "reconnecting" | "connecting") => Some(Self::Starting),
            Some("listening") => Some(Self::Listening),
            Some("thinking" | "acting" | "working") => Some(Self::Working),
            Some("confirmation" | "confirm" | "handoff" | "stopping" | "takeover") => {
                Some(Self::Attention)
            }
            Some("error" | "fault") => Some(Self::Error),
            _ => None,
        }
    }

    fn rgb(self) -> (f32, f32, f32) {
        match self {
            Self::Starting => (56.0, 189.0, 248.0),  // blue
            Self::Listening => (45.0, 212.0, 191.0), // teal
            Self::Working => (168.0, 85.0, 247.0),   // purple
            Self::Attention => (245.0, 158.0, 11.0), // amber
            Self::Error => (239.0, 68.0, 68.0),      // red
        }
    }
}

// Animation timings.
const ENTER_S: f32 = 0.24;
const EXIT_S: f32 = 0.28;
const TEXT_POP_S: f32 = 0.14;
const POS_SMOOTH_RATE: f32 = 14.0;
const SIZE_SMOOTH_RATE: f32 = 18.0;
const SETTLE_EPS: f32 = 0.75;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Anchor {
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
pub(crate) enum CaptionKind {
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
        matches!(self, Self::Confirm)
    }

    fn dot_color(self) -> (f32, f32, f32) {
        match self {
            Self::Confirm => (251.0, 146.0, 60.0), // warm amber
            _ => (56.0, 189.0, 248.0),             // sky-blue Skydive pulse
        }
    }

    fn border_color(self) -> (f32, f32, f32, f32) {
        match self {
            Self::Status => (255.0, 255.0, 255.0, 0.14),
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
            Self::Status => ((47.0, 49.0, 55.0), (29.0, 31.0, 36.0), 0.83),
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
        "black" => Some((28.0, 28.0, 34.0)),
        _ => None,
    }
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
    marks: Vec<Mark>,         // drawn by tools; an action wipes them
    reply: Option<Mark>,      // the agent's words, written on the desktop
    caption: Option<CaptionItem>, // status and confirmation pills
    last_focus: Option<(i32, i32, Instant)>,
    status: Option<(StatusKind, Vec<u16>)>,
}

impl OverlayState {
    const fn new() -> Self {
        Self {
            marks: Vec::new(),
            reply: None,
            caption: None,
            last_focus: None,
            status: None,
        }
    }
}

static STATE: Mutex<OverlayState> = Mutex::new(OverlayState::new());
static THREAD: Mutex<Option<(u32, JoinHandle<()>)>> = Mutex::new(None);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

// Premultiplied BGRA, top-down, w*h pixels.
pub(crate) struct Canvas<'a> {
    pub(crate) px: &'a mut [u32],
    pub(crate) w: i32,
    pub(crate) h: i32,
}

fn premul_bgra(r: f32, g: f32, b: f32, a: f32) -> u32 {
    let a = a.clamp(0.0, 1.0);
    let c = |v: f32| (v.clamp(0.0, 255.0) * a).round() as u32;
    ((a * 255.0).round() as u32) << 24 | (c(r) << 16) | (c(g) << 8) | c(b)
}

// Alpha-over premultiplied source (r, g, b in 0..255, a in 0..1) onto premultiplied BGRA dest.
pub(crate) fn blend_over(dst: u32, r: f32, g: f32, b: f32, a: f32) -> u32 {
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

pub(crate) fn ease_out_cubic(t: f32) -> f32 {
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
pub(crate) struct BoxRect {
    pub(crate) left: i32,
    pub(crate) top: i32,
    right: i32,
    bottom: i32,
}

impl BoxRect {
    fn from_center(cx: i32, cy: i32, w: i32, h: i32, sw: i32, sh: i32, m: &DpiMetrics) -> Self {
        let margin = m.edge_margin;
        let max_l = (sw - margin - w).max(margin);
        let max_t = (sh - margin - h).max(margin);
        let left = (cx - w / 2).clamp(margin.min(max_l), max_l);
        let top = (cy - h / 2).clamp(margin.min(max_t), max_t);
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

fn zone_rect(zone: Zone, w: i32, h: i32, sw: i32, sh: i32, m: &DpiMetrics) -> BoxRect {
    let cx = match zone {
        Zone::TopLeft | Zone::BottomLeft => m.edge_margin + w / 2,
        Zone::TopRight | Zone::BottomRight => sw - m.edge_margin - w / 2,
        _ => sw / 2,
    };
    let cy = match zone {
        Zone::Top | Zone::TopLeft | Zone::TopRight => m.top_margin + h / 2,
        Zone::UpperCenter => (sh * 22 / 100).max(m.top_margin + h / 2),
        Zone::Center => sh / 2,
        Zone::Bottom | Zone::BottomLeft | Zone::BottomRight => sh - m.bottom_margin - h / 2,
    };
    BoxRect::from_center(cx, cy, w, h, sw, sh, m)
}

fn point_rect(
    px: i32,
    py: i32,
    w: i32,
    h: i32,
    sw: i32,
    sh: i32,
    cursor: Option<(i32, i32)>,
    m: &DpiMetrics,
) -> BoxRect {
    let above_cy = py - m.point_gap - h / 2;
    let below_cy = py + m.point_gap + h / 2;
    let fits_above = py - m.point_gap - h >= m.top_margin;
    let fits_below = py + m.point_gap + h <= sh - m.edge_margin;
    let primary = if fits_above {
        BoxRect::from_center(px, above_cy, w, h, sw, sh, m)
    } else if fits_below {
        BoxRect::from_center(px, below_cy, w, h, sw, sh, m)
    } else {
        BoxRect::from_center(px, above_cy, w, h, sw, sh, m)
    };
    let cursor_pad = (16.0 * m.scale).round() as i32;
    if let Some(c) = cursor {
        if primary.contains_padded(c, cursor_pad) {
            let alt = if fits_above && fits_below {
                BoxRect::from_center(px, below_cy, w, h, sw, sh, m)
            } else {
                BoxRect::from_center(px, above_cy, w, h, sw, sh, m)
            };
            if !alt.contains_padded(c, cursor_pad) {
                return alt;
            }
        }
    }
    primary
}

pub(crate) fn compute_target_rect(
    sw: i32,
    sh: i32,
    w: i32,
    h: i32,
    anchor: Anchor,
    kind: CaptionKind,
    cursor: Option<(i32, i32)>,
    avoid_point: Option<(i32, i32)>,
    m: &DpiMetrics,
) -> BoxRect {
    match anchor {
        Anchor::Point(px, py) => point_rect(px, py, w, h, sw, sh, cursor, m),
        Anchor::NearCursor => match cursor {
            Some((cx, cy)) => point_rect(cx, cy, w, h, sw, sh, None, m),
            None => zone_rect(Zone::Top, w, h, sw, sh, m),
        },
        Anchor::Top => zone_rect(Zone::Top, w, h, sw, sh, m),
        Anchor::Bottom => zone_rect(Zone::Bottom, w, h, sw, sh, m),
        Anchor::Center => zone_rect(Zone::Center, w, h, sw, sh, m),
        Anchor::TopLeft => zone_rect(Zone::TopLeft, w, h, sw, sh, m),
        Anchor::TopRight => zone_rect(Zone::TopRight, w, h, sw, sh, m),
        Anchor::BottomLeft => zone_rect(Zone::BottomLeft, w, h, sw, sh, m),
        Anchor::BottomRight => zone_rect(Zone::BottomRight, w, h, sw, sh, m),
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
                let r = zone_rect(z, w, h, sw, sh, m);
                let hits_cursor = cursor.is_some_and(|pt| r.contains_padded(pt, m.avoid_pad));
                let hits_focus = avoid_point.is_some_and(|pt| r.contains_padded(pt, m.avoid_pad));
                if !hits_cursor && !hits_focus {
                    return r;
                }
            }
            // Fallback: avoid cursor at minimum, else first preferred zone.
            if let Some(pt) = cursor {
                for &z in candidates {
                    let r = zone_rect(z, w, h, sw, sh, m);
                    if !r.contains_padded(pt, m.avoid_pad / 2) {
                        return r;
                    }
                }
            }
            zone_rect(candidates[0], w, h, sw, sh, m)
        }
    }
}

fn indicator(status: Option<&str>, detail: Option<&str>) -> Option<(StatusKind, Vec<u16>)> {
    let kind = StatusKind::parse(status)?;
    let label = match status?.trim().to_ascii_lowercase().as_str() {
        "reconnecting" => "Reconnecting…",
        "thinking" => "Thinking",
        "handoff" | "takeover" | "stopping" => "Returning control…",
        _ => match kind {
            StatusKind::Starting => "Starting voice…",
            StatusKind::Listening => "Listening",
            StatusKind::Working => detail.filter(|s| !s.is_empty()).unwrap_or("Working"),
            StatusKind::Attention => "Waiting for confirmation",
            StatusKind::Error => "Session error",
        },
    };
    Some((kind, label.encode_utf16().collect()))
}

// A shaded disc with a dark wave cut across it. Only this small area carries state color.
fn draw_icon(cv: &mut Canvas, kind: StatusKind, scale: f32) {
    let (r, g, b) = kind.rgb();
    let cx = cv.w as f32 * 0.5;
    let cy = 31.0 * scale;
    let radius = 19.0 * scale;
    let pad = radius + 5.0 * scale;
    for y in ((cy - pad) as i32).max(0)..((cy + pad).ceil() as i32).min(cv.h) {
        for x in ((cx - pad) as i32).max(0)..((cx + pad).ceil() as i32).min(cv.w) {
            let u = (x as f32 + 0.5 - cx) / radius;
            let v = (y as f32 + 0.5 - cy) / radius;
            let d = (u.hypot(v) - 1.0) * radius;
            let pixel = &mut cv.px[(y * cv.w + x) as usize];
            let shadow = (1.0 - d.max(0.0) / (5.0 * scale)).max(0.0);
            *pixel = blend_over(*pixel, 0.0, 0.0, 0.0, 0.23 * shadow * shadow);
            let light = (0.22 - v * 0.32 - u * 0.12 + 0.35 * (1.0 + d / scale).max(0.0)).clamp(0.0, 1.0);
            let tint = |c: f32| c + (255.0 - c) * light;
            *pixel = blend_over(*pixel, tint(r), tint(g), tint(b), (0.5 - d).clamp(0.0, 1.0));
            let wave = (v + 0.16 * (u * 5.5).sin()).abs();
            let stroke = (wave - 0.09).max(u.abs() - 0.51);
            *pixel = blend_over(*pixel, 13.0, 25.0, 43.0, (0.5 - stroke * radius).clamp(0.0, 1.0));
        }
    }
}

// Signed distance to a rounded rectangle centered at (cx, cy) with half-extents (hx, hy) and radius r.
pub(crate) fn rounded_box_sdf(px: f32, py: f32, cx: f32, cy: f32, hx: f32, hy: f32, r: f32) -> f32 {
    let qx = (px - cx).abs() - (hx - r).max(0.0);
    let qy = (py - cy).abs() - (hy - r).max(0.0);
    let out = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
    let inside = qx.max(qy).min(0.0);
    out + inside - r
}

// Draws a Skydive-style floating glass pill caption with smooth entrance/exit, spring-glided
// dynamic positioning, soft drop shadow, subtle glass border, optional pulsing indicator dot,
// and antialiased GDI text. Returns how soon the next frame is needed, if one is.
fn draw_caption(
    cv: &mut Canvas,
    dc: HDC,
    cap: &mut CaptionItem,
    now: Instant,
    cursor: Option<(i32, i32)>,
    avoid_point: Option<(i32, i32)>,
    origin: (i32, i32),
    m: &DpiMetrics,
) -> Option<u32> {
    let mut buf = cap.text.clone();
    let dot_w = if cap.kind.has_dot() { m.dot_slot } else { 0 };
    let max_text_w = (cv.w * 3 / 5 - 2 * m.pad_x - dot_w).max((200.0 * m.scale).round() as i32);
    let mut rc_measure = RECT {
        left: 0,
        top: 0,
        right: max_text_w,
        bottom: 0,
    };
    let fmt = (if cap.kind.has_dot() { DT_LEFT } else { DT_CENTER }) | DT_WORDBREAK | DT_NOPREFIX;
    // SAFETY: dc is our memory DC with the DIB and font selected.
    unsafe { DrawTextW(dc, &mut buf, &mut rc_measure, fmt | DT_CALCRECT) };
    let tw = rc_measure.right.min(max_text_w).max(1);
    let th = rc_measure.bottom.min(cv.h / 2).max(1);

    let target_w = (tw + 2 * m.pad_x + dot_w).min(cv.w - 2 * m.edge_margin);
    let target_h = (th + 2 * m.pad_y).min(cv.h / 2);

    let local_anchor = match cap.anchor {
        Anchor::Point(px, py) => Anchor::Point(px - origin.0, py - origin.1),
        other => other,
    };
    let target_rect = compute_target_rect(
        cv.w,
        cv.h,
        target_w,
        target_h,
        local_anchor,
        cap.kind,
        cursor,
        avoid_point,
        m,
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
        return (rem > 0.0).then_some(FRAME_MS);
    }

    // Subtle directional slide + signature Skydive bloom: expands horizontally from a circular dot
    // into a full capsule pill on entrance, and contracts cleanly on exit.
    let top_half = cur_cy < (cv.h as f32 * 0.45);
    let dir = if top_half { -1.0 } else { 1.0 };
    let slide_in = (1.0 - enter_p) * 10.0 * m.scale * dir;
    let slide_out = (1.0 - exit_p) * -6.0 * m.scale * dir;
    let anim_cy = cur_cy + slide_in + slide_out;

    let bloom = (enter_p * exit_p).clamp(0.0, 1.0);
    let box_h = cur_h.round().max(1.0);
    let full_w = cur_w.round().max(box_h);
    let box_w = (box_h + (full_w - box_h) * bloom).round().max(box_h);
    let hx = box_w * 0.5;
    let hy = box_h * 0.5;
    let corner_r = hy.min(m.max_corner_r);

    // Reveal text smoothly once the capsule blooms past ~30% width, and fade it before collapse.
    let text_reveal = ((enter_p - 0.25) / 0.75).clamp(0.0, 1.0)
        * ((exit_p - 0.20) / 0.80).clamp(0.0, 1.0);
    let text_alpha = text_reveal * (0.76 + 0.24 * ease_out_cubic(update_age / TEXT_POP_S));

    paint_caption(cv, dc, &mut buf, fmt, m, CaptionLayout {
        kind: cap.kind, text_rgb: cap.text_rgb, cur_cx, anim_cy, hx, hy, corner_r,
        tw, th, dot_w, alpha, text_alpha, age,
    });

    // 60 fps while entering, exiting, gliding or morphing; slowly while only pulsing or watching for the cursor.
    if age < ENTER_S || rem <= EXIT_S || update_age < TEXT_POP_S || moving {
        Some(FRAME_MS)
    } else if cap.kind.has_dot() || matches!(cap.anchor, Anchor::Auto | Anchor::NearCursor) {
        // Wake in time for the exit animation to start on its first frame.
        Some(IDLE_FRAME_MS.min((((rem - EXIT_S) * 1000.0) as u32).max(1)))
    } else {
        None
    }
}

// Session labels switch immediately and never schedule animation frames.
fn draw_label(cv: &mut Canvas, dc: HDC, label: &[u16], m: &DpiMetrics) {
    let mut buf = label.to_vec();
    // Measuring with DT_END_ELLIPSIS and an empty rect returns the truncated width.
    let measure = DT_SINGLELINE | DT_NOPREFIX;
    let fmt = measure | DT_CENTER | DT_END_ELLIPSIS;
    let mut rect = RECT::default();
    // SAFETY: the overlay owns the selected font and DC for the entire redraw.
    unsafe { DrawTextW(dc, &mut buf, &mut rect, measure | DT_CALCRECT) };
    let tw = rect.right.min((300.0 * m.scale) as i32).min(cv.w / 2);
    let th = rect.bottom;
    let hy = (th + 2 * m.pad_y) as f32 / 2.0;
    paint_caption(cv, dc, &mut buf, fmt, m, CaptionLayout {
        kind: CaptionKind::Status, text_rgb: None,
        cur_cx: cv.w as f32 / 2.0, anim_cy: m.top_margin as f32 + hy,
        hx: (tw + 2 * m.pad_x) as f32 / 2.0, hy, corner_r: hy,
        tw, th, dot_w: 0, alpha: 1.0, text_alpha: 1.0, age: 0.0,
    });
}

struct CaptionLayout {
    kind: CaptionKind,
    text_rgb: Option<(f32, f32, f32)>,
    cur_cx: f32,
    anim_cy: f32,
    hx: f32,
    hy: f32,
    corner_r: f32,
    tw: i32,
    th: i32,
    dot_w: i32,
    alpha: f32,
    text_alpha: f32,
    age: f32,
}

fn paint_caption(
    cv: &mut Canvas, dc: HDC, buf: &mut [u16], fmt: DRAW_TEXT_FORMAT,
    m: &DpiMetrics, layout: CaptionLayout,
) {
    let CaptionLayout {
        kind, text_rgb, cur_cx, anim_cy, hx, hy, corner_r, tw, th, dot_w, alpha, text_alpha, age,
    } = layout;
    let left = ((cur_cx - hx).floor() as i32).clamp(0, cv.w - 1);
    let right = ((cur_cx + hx).ceil() as i32).clamp(left + 1, cv.w);
    let top = ((anim_cy - hy).floor() as i32).clamp(0, cv.h - 1);
    let bottom = ((anim_cy + hy).ceil() as i32).clamp(top + 1, cv.h);

    // 1. Capture GDI text coverage inside the text rect without destroying existing overlay pixels.
    let text_left = (left + m.pad_x + dot_w).clamp(0, cv.w - 1);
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
        unsafe { DrawTextW(dc, buf, &mut rc, fmt) };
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
    let s_left = (left - m.shadow_pad).max(0);
    let s_right = (right + m.shadow_pad).min(cv.w);
    let s_top = (top - m.shadow_pad).max(0);
    let s_bottom = (bottom + m.shadow_pad + m.shadow_offset_y.ceil() as i32).min(cv.h);

    let ((bg_top_r, bg_top_g, bg_top_b), (bg_bot_r, bg_bot_g, bg_bot_b), bg_max_a) =
        kind.bg_colors();
    let (brd_r, brd_g, brd_b, brd_a) = kind.border_color();

    for y in s_top..s_bottom {
        let py = y as f32 + 0.5;
        let grad_t = ((py - (anim_cy - hy)) / (2.0 * hy)).clamp(0.0, 1.0);
        let bg_r = bg_top_r + (bg_bot_r - bg_top_r) * grad_t;
        let bg_g = bg_top_g + (bg_bot_g - bg_top_g) * grad_t;
        let bg_b = bg_top_b + (bg_bot_b - bg_top_b) * grad_t;

        for x in s_left..s_right {
            let px = x as f32 + 0.5;
            let idx = (y * cv.w + x) as usize;

            // Soft elevation shadow underneath the pill.
            let sd_shadow = rounded_box_sdf(
                px,
                py - m.shadow_offset_y,
                cur_cx,
                anim_cy,
                hx,
                hy,
                corner_r,
            );
            if sd_shadow < m.shadow_pad as f32 {
                let norm = (sd_shadow.max(0.0) / m.shadow_pad as f32).clamp(0.0, 1.0);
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
                // DPI-scaled inner border, slightly brighter along the top edge for glass sheen.
                let inner_dist = -sd;
                let border_w = 1.6 * m.scale;
                if inner_dist > 0.0 && inner_dist < border_w {
                    let edge_cov =
                        (1.0 - (inner_dist - 0.6 * m.scale).abs() / m.scale).clamp(0.0, 1.0);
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
    if kind.has_dot() {
        let dot_cx = left as f32 + m.pad_x as f32 + 5.0 * m.scale;
        let dot_cy = anim_cy;
        let pulse = 0.5 + 0.5 * (age * 4.5 + PI * 0.5).sin();
        let (dr, dg, db) = kind.dot_color();
        let halo_r = (10.0 + 2.5 * pulse) * m.scale;
        let core_r = 4.2 * m.scale;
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
    let (tr, tg, tb) = text_rgb.unwrap_or_else(|| kind.text_color());
    if text_alpha > 0.01 {
        for (row_idx, y) in (text_top..text_bottom).enumerate() {
            let py = y as f32 + 0.5;
            let row_start = (y * cv.w + text_left) as usize;
            let src_row = row_idx * text_w;
            for col in 0..text_w {
                let cov = glyph_cov[src_row + col];
                if cov > 0 {
                    let px = (text_left + col as i32) as f32 + 0.5;
                    let sd = rounded_box_sdf(
                        px,
                        py,
                        cur_cx,
                        anim_cy,
                        (hx - 6.0 * m.scale).max(1.0),
                        hy,
                        corner_r,
                    );
                    let clip = (0.5 - sd).clamp(0.0, 1.0);
                    if clip > 0.01 {
                        let ta = (cov as f32 / 255.0) * text_alpha * clip;
                        cv.px[row_start + col] = blend_over(cv.px[row_start + col], tr, tg, tb, ta);
                    }
                }
            }
        }
    }

}

struct Surface {
    dc: HDC,
    px: *mut u32,
    left: i32,
    top: i32,
    w: i32,
    h: i32,
    dpi: u32,
    metrics: DpiMetrics,
    old_bmp: HGDIOBJ,
    old_font: HGDIOBJ,
    confirm_font: windows::Win32::Graphics::Gdi::HFONT,
    fonts: ink::Fonts,
}

fn current_cursor() -> Option<(i32, i32)> {
    let mut pt = POINT::default();
    // SAFETY: plain Win32 call writing to a stack POINT.
    unsafe { GetCursorPos(&mut pt).ok().map(|()| (pt.x, pt.y)) }
}

fn redraw(hwnd: HWND, s: &Surface) {
    let now = Instant::now();
    let origin = (s.left, s.top);
    let cursor = current_cursor().map(|(x, y)| (x - origin.0, y - origin.1));
    let mut state = lock(&STATE);
    state.marks.retain(|m| m.until > now);
    if state.reply.as_ref().is_some_and(|r| r.until <= now) {
        state.reply = None;
    }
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

    let avoid_point = state
        .last_focus
        .map(|(x, y, _)| (x - origin.0, y - origin.1));

    // Text layout uses the (still empty) canvas as GDI scratch space, so it runs before anything is drawn.
    let frame = ink::Frame { origin, cursor, avoid: avoid_point, m: &s.metrics };
    let st = &mut *state;
    for mark in st.marks.iter_mut().chain(st.reply.as_mut()) {
        // SAFETY: s.dc is our memory DC backing cv, used only on this thread.
        unsafe { mark.prepare(s.dc, &s.fonts, &mut cv, &frame) };
    }

    let scale = s.metrics.scale;
    for mark in &st.marks {
        mark.draw_under(&mut cv, now, scale);
    }
    let mut next_frame: Option<u32> = None;
    for mark in st.marks.iter_mut().chain(st.reply.as_mut()) {
        if mark.draw(&mut cv, now, scale) {
            next_frame = Some(FRAME_MS);
        }
    }
    if let Some((kind, label)) = &st.status {
        if st.caption.is_none() {
            draw_label(&mut cv, s.dc, label, &s.metrics);
        }
        draw_icon(&mut cv, *kind, scale);
    }
    if let Some(cap) = st.caption.as_mut() {
        // Confirmation is a safety decision and needs a comfortably readable size.
        let previous_font = if cap.kind == CaptionKind::Confirm {
            Some(unsafe { SelectObject(s.dc, s.confirm_font.into()) })
        } else {
            None
        };
        if let Some(ms) = draw_caption(&mut cv, s.dc, cap, now, cursor, avoid_point, origin, &s.metrics) {
            next_frame = Some(next_frame.map_or(ms, |soonest| soonest.min(ms)));
        }
        if let Some(font) = previous_font {
            unsafe { SelectObject(s.dc, font) };
        }
    }

    let next_wake_ms: Option<u32> = if next_frame.is_some() {
        next_frame
    } else {
        let next_mark = st.marks.iter().chain(st.reply.as_ref()).map(Mark::fade_start).min();
        let next_caption = st.caption.as_ref().map(|c| {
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
        next_mark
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
            Some(&POINT { x: s.left, y: s.top }),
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

// Queries the primary monitor's full physical bounds (rcMonitor, not taskbar work area).
unsafe fn primary_monitor_rect() -> RECT {
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: MonitorFromPoint and GetMonitorInfoW are plain Win32 calls with initialized cbSize.
    unsafe {
        let hmon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
        if GetMonitorInfoW(hmon, &mut info).as_bool()
            && info.rcMonitor.right > info.rcMonitor.left
            && info.rcMonitor.bottom > info.rcMonitor.top
        {
            return info.rcMonitor;
        }
        RECT {
            left: 0,
            top: 0,
            right: GetSystemMetrics(SM_CXSCREEN).max(1),
            bottom: GetSystemMetrics(SM_CYSCREEN).max(1),
        }
    }
}

unsafe fn window_dpi(hwnd: HWND) -> u32 {
    // SAFETY: hwnd is our overlay window on this thread.
    let dpi = unsafe { GetDpiForWindow(hwnd) };
    if dpi == 0 {
        DEFAULT_DPI
    } else {
        dpi
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_DPICHANGED {
        // Follow Microsoft's WM_DPICHANGED suggested-rectangle pattern, then rebuild the surface for the new DPI.
        if lp.0 != 0 {
            // SAFETY: Windows supplies a valid RECT pointer in lParam for WM_DPICHANGED.
            let suggested = unsafe { &*(lp.0 as *const RECT) };
            let _ = unsafe {
                SetWindowPos(
                    hwnd,
                    Some(HWND_TOPMOST),
                    suggested.left,
                    suggested.top,
                    (suggested.right - suggested.left).max(1),
                    (suggested.bottom - suggested.top).max(1),
                    SWP_NOACTIVATE,
                )
            };
        }
        let _ = unsafe {
            PostThreadMessageW(GetCurrentThreadId(), WM_DISPLAY_REFRESH, WPARAM(0), LPARAM(0))
        };
        return LRESULT(0);
    }
    if msg == WM_DISPLAYCHANGE {
        let _ = unsafe {
            PostThreadMessageW(GetCurrentThreadId(), WM_DISPLAY_REFRESH, WPARAM(0), LPARAM(0))
        };
    }
    // SAFETY: forwarding the unmodified window-procedure arguments.
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}

// SAFETY (all fns below): plain Win32 calls on the overlay thread with handles it created.
unsafe fn create_surface(left: i32, top: i32, w: i32, h: i32, dpi: u32) -> Result<Surface, String> {
    let metrics = DpiMetrics::for_dpi(dpi);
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
            metrics.font_px,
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
        let face = |px: i32, weight: i32, name: PCWSTR| {
            CreateFontW(px, 0, 0, 0, weight, 0, 0, 0, DEFAULT_CHARSET, OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, ANTIALIASED_QUALITY, 0, name)
        };
        let confirm_font = face((22.0 * metrics.scale).round() as i32, FW_SEMIBOLD.0 as i32, w!("Segoe UI"));
        let fonts = ink::Fonts {
            ink: face(metrics.ink_font_px, FW_NORMAL.0 as i32, w!("Segoe Script")),
            badge: face(metrics.badge_font_px, FW_BOLD.0 as i32, w!("Segoe UI")),
        };
        let old_bmp = SelectObject(dc, bmp.into());
        let old_font = SelectObject(dc, font.into());
        SetBkMode(dc, TRANSPARENT);
        SetTextColor(dc, COLORREF(0x00FF_FFFF));
        Ok(Surface {
            dc,
            px: bits.cast(),
            left,
            top,
            w,
            h,
            dpi: metrics.dpi,
            metrics,
            old_bmp,
            old_font,
            confirm_font,
            fonts,
        })
    }
}

unsafe fn destroy_surface(s: Surface) {
    unsafe {
        let bmp = SelectObject(s.dc, s.old_bmp);
        let font = SelectObject(s.dc, s.old_font);
        let _ = DeleteObject(bmp);
        let _ = DeleteObject(font);
        let _ = DeleteObject(s.confirm_font.into());
        let _ = DeleteObject(s.fonts.ink.into());
        let _ = DeleteObject(s.fonts.badge.into());
        let _ = DeleteDC(s.dc);
    }
}

unsafe fn create_window(left: i32, top: i32, w: i32, h: i32) -> Result<HWND, String> {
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
            left,
            top,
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

unsafe fn refresh_surface(hwnd: HWND, surface: &mut Surface) {
    // SAFETY: plain Win32 calls on our overlay thread.
    unsafe {
        let rc = primary_monitor_rect();
        let left = rc.left;
        let top = rc.top;
        let w = (rc.right - rc.left).max(1);
        let h = (rc.bottom - rc.top).max(1);
        let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), left, top, w, h, SWP_NOACTIVATE);
        let dpi = window_dpi(hwnd);
        if (left, top, w, h, dpi) != (surface.left, surface.top, surface.w, surface.h, surface.dpi) {
            match create_surface(left, top, w, h, dpi) {
                Ok(next) => {
                    let old = std::mem::replace(surface, next);
                    destroy_surface(old);
                    let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                }
                Err(_) => {
                    // Avoid displaying stale geometry after a failed resize. A later
                    // display notification retries allocation and restores the window.
                    let _ = ShowWindow(hwnd, SW_HIDE);
                }
            }
        }
    }
}

fn overlay_thread(ready: mpsc::Sender<Result<u32, String>>) {
    let mut msg = MSG::default();
    // SAFETY: plain Win32 calls; the window and surface are destroyed before the thread exits.
    unsafe {
        let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
        let rc = primary_monitor_rect();
        let left = rc.left;
        let top = rc.top;
        let w = (rc.right - rc.left).max(1);
        let h = (rc.bottom - rc.top).max(1);
        let hwnd = match create_window(left, top, w, h) {
            Ok(h) => h,
            Err(e) => {
                let _ = ready.send(Err(e));
                return;
            }
        };
        let dpi = window_dpi(hwnd);
        let mut surface = match create_surface(left, top, w, h, dpi) {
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
            if msg.message == WM_DISPLAY_REFRESH {
                refresh_surface(hwnd, &mut surface);
                redraw(hwnd, &surface);
            } else if msg.message == WM_REDRAW || (msg.message == WM_TIMER && msg.hwnd == hwnd) {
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
    let mut state = lock(&STATE);
    state.status = None;
}

pub(crate) fn start_overlay() -> Result<(), String> {
    if std::env::var("DESKSURF_HOST_OVERLAY").as_deref() == Ok("1") {
        return Ok(());
    }
    let mut t = lock(&THREAD);
    if t.is_some() {
        return Ok(());
    }
    let (tx, rx) = mpsc::channel();
    let handle = std::thread::Builder::new()
        .name("desksurf-overlay".into())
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
    // The agent's words are written on the desktop; status and confirmation keep their pill so they stand out.
    if matches!(kind, CaptionKind::Reply | CaptionKind::Notice) {
        py.detach(|| set_reply(text, ms, anchor, text_rgb));
    } else {
        py.detach(|| set_caption(text, ms, anchor, kind, text_rgb));
    }
}

fn set_reply(text: Vec<u16>, ms: u64, anchor: Anchor, rgb: Option<(f32, f32, f32)>) {
    let now = Instant::now();
    let until = now + Duration::from_millis(ms);
    let mut state = lock(&STATE);
    let streaming = state.reply.as_ref().is_some_and(|r| {
        r.until > now && r.label.as_ref().is_some_and(|l| is_streaming_continuation(&l.text, &text))
    });
    match state.reply.as_mut() {
        Some(reply) if streaming => {
            if let Some(label) = reply.label.as_mut() {
                label.extend(text, rgb);
            }
            reply.until = until;
        }
        _ => {
            let label = InkText::new(text, rgb, ink::REPLY_LINES);
            state.reply = Some(Mark::new(Shape::Text, Vec::new(), rgb, anchor, Some(label), now, until));
        }
    }
    drop(state);
    post_redraw();
}

#[pyfunction]
#[pyo3(signature = (shape, points, ms, color=None, label=None, anchor=None))]
pub fn overlay_mark(
    py: Python<'_>,
    shape: &str,
    points: Vec<(i32, i32)>,
    ms: u64,
    color: Option<&str>,
    label: Option<&str>,
    anchor: Option<&str>,
) -> PyResult<()> {
    let shape = Shape::parse(shape)
        .ok_or_else(|| pyo3::exceptions::PyValueError::new_err(format!("unknown shape: {shape}")))?;
    let rgb = parse_color(color);
    let label = label
        .filter(|t| !t.trim().is_empty())
        .map(|t| InkText::new(t.encode_utf16().collect(), rgb, ink::LABEL_LINES));
    let anchor = Anchor::parse(None, None, anchor);
    let now = Instant::now();
    py.detach(|| {
        let mut state = lock(&STATE);
        if let Some(&(x, y)) = points.first() {
            state.last_focus = Some((x, y, now));
        }
        let until = now + Duration::from_millis(ms);
        state.marks.push(Mark::new(shape, points, rgb, anchor, label, now, until));
        drop(state);
        post_redraw();
    });
    Ok(())
}

// Marks describe the screen as it was; the agent's next action wipes them with a short fade.
#[pyfunction]
pub fn overlay_clear_marks(py: Python<'_>) {
    py.detach(|| {
        let now = Instant::now();
        let mut state = lock(&STATE);
        state.marks.iter_mut().for_each(|m| m.fade_out(now));
        drop(state);
        post_redraw();
    });
}

#[pyfunction]
pub fn overlay_clear(py: Python<'_>) {
    py.detach(|| {
        let now = Instant::now();
        let mut state = lock(&STATE);
        let st = &mut *state;
        st.marks.iter_mut().chain(st.reply.as_mut()).for_each(|m| m.fade_out(now));
        st.caption = None;
        // Keep the session indicator independent of temporary caption/circle clearing.
        drop(state);
        post_redraw();
    });
}

#[pyfunction]
#[pyo3(signature = (status=None, detail=None))]
pub fn overlay_status(py: Python<'_>, status: Option<&str>, detail: Option<&str>) {
    let next = indicator(status, detail);
    py.detach(|| {
        let mut state = lock(&STATE);
        if state.status == next {
            return;
        }
        state.status = next;
        drop(state);
        post_redraw();
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_reply_avoids_cursor_at_bottom() {
        let m = DpiMetrics::for_dpi(DEFAULT_DPI);
        let r = compute_target_rect(
            1920,
            1080,
            400,
            60,
            Anchor::Auto,
            CaptionKind::Reply,
            Some((960, 980)),
            None,
            &m,
        );
        // Should dodge upward to top-center when the cursor sits in the bottom zone.
        assert!(r.top < 120, "expected top zone, got {r:?}");
    }

    #[test]
    fn auto_status_prefers_top_and_dodges_cursor() {
        let m = DpiMetrics::for_dpi(DEFAULT_DPI);
        let top = compute_target_rect(
            1920,
            1080,
            260,
            52,
            Anchor::Auto,
            CaptionKind::Status,
            Some((960, 600)),
            None,
            &m,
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
            &m,
        );
        assert!(
            !dodged.contains_padded((960, 60), 10),
            "status should dodge cursor at top-center: {dodged:?}"
        );
    }

    #[test]
    fn point_anchor_places_above_or_below_and_clamps_on_screen() {
        let m = DpiMetrics::for_dpi(DEFAULT_DPI);
        let above = compute_target_rect(
            1920,
            1080,
            300,
            54,
            Anchor::Point(500, 500),
            CaptionKind::Status,
            None,
            None,
            &m,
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
            &m,
        );
        assert!(near_top.top >= 20 + POINT_GAP - 1, "expected below top edge: {near_top:?}");
        assert!(near_top.left >= EDGE_MARGIN, "expected clamped left margin: {near_top:?}");
    }

    #[test]
    fn dpi_metrics_scale_across_standard_windows_scales() {
        let m100 = DpiMetrics::for_dpi(96);
        let m150 = DpiMetrics::for_dpi(144);
        let m200 = DpiMetrics::for_dpi(192);
        assert_eq!(m100.font_px, FONT_PX);
        assert!(m150.font_px > m100.font_px);
        assert_eq!(m200.font_px, FONT_PX * 2);
        assert_eq!(DpiMetrics::for_dpi(0).dpi, DEFAULT_DPI);
    }

    #[test]
    fn session_label_renders_text_in_one_bounded_row() {
        for dpi in [96, 144, 192] {
            let (w, h) = (1280, 240);
            // SAFETY: this test owns the DIB and uses it only on this thread.
            unsafe {
                let surface = create_surface(0, 0, w, h, dpi).unwrap();
                let px = std::slice::from_raw_parts_mut(surface.px, (w * h) as usize);
                let mut cv = Canvas { px, w, h };
                for text in ["Listening", &"Opening a long app name ".repeat(10)] {
                    cv.px.fill(0);
                    draw_label(&mut cv, surface.dc, &text.encode_utf16().collect::<Vec<_>>(), &surface.metrics);
                    let scale = surface.metrics.scale;
                    let mut bright = 0;
                    let mut left = w;
                    let mut right = 0;
                    for (i, pixel) in cv.px.iter().enumerate() {
                        if *pixel != 0 {
                            assert!(((i as i32 % w - w / 2).abs() as f32) < 180.0 * scale);
                            assert!((35.0..105.0).contains(&((i as i32 / w) as f32 / scale)));
                            if pixel & 255 > 160 {
                                bright += 1;
                                left = left.min(i as i32 % w);
                                right = right.max(i as i32 % w);
                            }
                        }
                    }
                    assert!(bright > 20);
                    // A single letter followed by an ellipsis also produces bright pixels.
                    assert!((right - left) as f32 > 35.0 * scale, "truncated label at {dpi} DPI");
                }
                destroy_surface(surface);
            }
        }
    }

    #[test]
    fn icon_is_local_and_uses_activity_color() {
        let mut px = vec![0; 320 * 180];
        let mut cv = Canvas { px: &mut px, w: 320, h: 180 };
        draw_icon(&mut cv, StatusKind::Listening, 1.0);
        let sample = 40 * 320 + 160;
        let teal = cv.px[sample];
        assert_ne!(teal, 0);
        assert!(cv.px.iter().enumerate().all(|(i, p)| *p == 0 ||
            ((136..184).contains(&(i % 320)) && (7..55).contains(&(i / 320)))));
        cv.px.fill(0);
        draw_icon(&mut cv, StatusKind::Working, 1.0);
        assert_ne!(teal, cv.px[sample]);
    }

    #[test]
    fn detail_only_replaces_working_text() {
        for (phase, expected) in [("acting", "Opening Notepad"), ("listening", "Listening"),
            ("thinking", "Thinking"), ("reconnecting", "Reconnecting…")] {
            let (_, text) = indicator(Some(phase), Some("Opening Notepad")).unwrap();
            assert_eq!(String::from_utf16_lossy(&text), expected);
        }
    }

    #[test]
    fn status_kind_maps_palette_and_clears_user_control() {
        assert_eq!(StatusKind::parse(None), None);
        assert_eq!(StatusKind::parse(Some("user")), None);
        assert_eq!(StatusKind::parse(Some("stopped")), None);
        assert_eq!(StatusKind::parse(Some("starting")), Some(StatusKind::Starting));
        assert_eq!(StatusKind::parse(Some("reconnecting")), Some(StatusKind::Starting));
        assert_eq!(StatusKind::parse(Some("listening")), Some(StatusKind::Listening));
        assert_eq!(StatusKind::parse(Some("thinking")), Some(StatusKind::Working));
        assert_eq!(StatusKind::parse(Some("acting")), Some(StatusKind::Working));
        assert_eq!(StatusKind::parse(Some("confirmation")), Some(StatusKind::Attention));
        assert_eq!(StatusKind::parse(Some("handoff")), Some(StatusKind::Attention));
        assert_eq!(StatusKind::parse(Some("error")), Some(StatusKind::Error));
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
