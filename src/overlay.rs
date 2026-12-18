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
    DIB_RGB_COLORS, DT_CALCRECT, DT_CENTER, DT_NOPREFIX, DT_WORDBREAK, FW_SEMIBOLD, HDC, HGDIOBJ,
    OUT_DEFAULT_PRECIS, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
    GetSystemMetrics, KillTimer, PeekMessageW, PostThreadMessageW, RegisterClassW, SetTimer,
    SetWindowDisplayAffinity, ShowWindow, UnregisterClassW, UpdateLayeredWindow, MSG, PM_NOREMOVE,
    SM_CXSCREEN, SM_CYSCREEN, SW_SHOWNOACTIVATE, ULW_ALPHA, WDA_EXCLUDEFROMCAPTURE, WM_APP,
    WM_QUIT, WM_TIMER, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_EX_TRANSPARENT, WS_POPUP,
};

const CLASS: PCWSTR = w!("DeskDiveOverlay");
const WM_REDRAW: u32 = WM_APP + 1;
const TIMER_ID: usize = 1;
const RING: f32 = 4.0;
const ORANGE: (f32, f32, f32) = (255.0, 140.0, 0.0);
const BOX_ALPHA: u32 = 204; // 80% black
const PAD: i32 = 16;
const FONT_PX: i32 = 28;
const BOTTOM_MARGIN: i32 = 80;

enum Shape {
    Text(Vec<u16>),
    Circle { x: i32, y: i32, r: i32 },
}

struct Item {
    shape: Shape,
    until: Instant,
}

static ITEMS: Mutex<Vec<Item>> = Mutex::new(Vec::new());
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

fn bgra(r: f32, g: f32, b: f32, a: f32) -> u32 {
    let c = |v: f32| (v * a).round() as u32;
    (c(255.0) << 24) | (c(r) << 16) | (c(g) << 8) | c(b)
}

fn draw_ring(cv: &mut Canvas, cx: i32, cy: i32, r: i32) {
    let rf = r as f32;
    let (lo, hi) = (
        |c: i32| c.saturating_sub(r + 1).max(0),
        |c: i32| c.saturating_add(r + 1),
    );
    let (x0, x1) = (lo(cx), hi(cx).min(cv.w - 1));
    let (y0, y1) = (lo(cy), hi(cy).min(cv.h - 1));
    for y in y0..=y1 {
        for x in x0..=x1 {
            let d = (((x - cx).pow(2) + (y - cy).pow(2)) as f32).sqrt();
            let a = (0.5 + (d - (rf - RING)).min(rf - d)).clamp(0.0, 1.0);
            if a > 0.0 {
                cv.px[(y * cv.w + x) as usize] = bgra(ORANGE.0, ORANGE.1, ORANGE.2, a);
            }
        }
    }
}

// GDI writes no alpha, so the caption is drawn white-on-black and its red channel used as coverage.
fn draw_caption(cv: &mut Canvas, dc: HDC, text: &[u16]) {
    let mut buf = text.to_vec();
    let max_w = cv.w * 4 / 5;
    let mut m = RECT {
        left: 0,
        top: 0,
        right: max_w,
        bottom: 0,
    };
    let fmt = DT_CENTER | DT_WORDBREAK | DT_NOPREFIX;
    // SAFETY: dc is our memory DC with the DIB and font selected.
    unsafe { DrawTextW(dc, &mut buf, &mut m, fmt | DT_CALCRECT) };
    let (tw, th) = (m.right.min(max_w), m.bottom.min(cv.h / 2));
    let left = ((cv.w - tw) / 2 - PAD).max(0);
    let bottom = (cv.h - BOTTOM_MARGIN).max(th + 2 * PAD);
    let top = bottom - th - 2 * PAD;
    let right = (left + tw + 2 * PAD).min(cv.w);
    for y in top..bottom {
        cv.px[(y * cv.w + left) as usize..(y * cv.w + right) as usize].fill(0);
    }
    let mut rc = RECT {
        left: left + PAD,
        top: top + PAD,
        right: right - PAD,
        bottom: bottom - PAD,
    };
    // SAFETY: as above; rc lies inside the DIB.
    unsafe { DrawTextW(dc, &mut buf, &mut rc, fmt) };
    let corner = PAD as f32;
    for y in top..bottom {
        for x in left..right {
            // Rounded corners: distance outside the inner rect.
            let dx = (left as f32 + corner - x as f32 - 0.5)
                .max(x as f32 + 0.5 - (right as f32 - corner))
                .max(0.0);
            let dy = (top as f32 + corner - y as f32 - 0.5)
                .max(y as f32 + 0.5 - (bottom as f32 - corner))
                .max(0.0);
            let shape = (corner + 0.5 - (dx * dx + dy * dy).sqrt()).clamp(0.0, 1.0);
            let i = (y * cv.w + x) as usize;
            let cov = (cv.px[i] >> 16) & 0xFF;
            let a = cov + BOX_ALPHA * (255 - cov) / 255;
            let s = |v: u32| (v as f32 * shape).round() as u32;
            cv.px[i] = (s(a) << 24) | (s(cov) << 16) | (s(cov) << 8) | s(cov);
        }
    }
}

struct Surface {
    dc: HDC,
    px: *mut u32,
    w: i32,
    h: i32,
    old_bmp: HGDIOBJ,
    old_font: HGDIOBJ,
}

fn redraw(hwnd: HWND, s: &Surface) {
    let now = Instant::now();
    let mut items = lock(&ITEMS);
    items.retain(|i| i.until > now);
    // SAFETY: px points at the DIB's w*h pixels, alive as long as the Surface; only this thread touches it.
    let px = unsafe { std::slice::from_raw_parts_mut(s.px, (s.w * s.h) as usize) };
    px.fill(0);
    let mut cv = Canvas { px, w: s.w, h: s.h };
    for i in items.iter() {
        if let Shape::Circle { x, y, r } = i.shape {
            draw_ring(&mut cv, x, y, r);
        }
    }
    // ponytail: one caption at a time, newest wins.
    if let Some(t) = items.iter().rev().find_map(|i| match &i.shape {
        Shape::Text(t) => Some(t),
        Shape::Circle { .. } => None,
    }) {
        draw_caption(&mut cv, s.dc, t);
    }
    let next = items.iter().map(|i| i.until).min();
    drop(items);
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
        match next {
            Some(t) => {
                let ms = t
                    .saturating_duration_since(now)
                    .as_millis()
                    .clamp(1, u32::MAX as u128);
                SetTimer(Some(hwnd), TIMER_ID, ms as u32, None);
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

fn add(shape: Shape, ms: u64) {
    lock(&ITEMS).push(Item {
        shape,
        until: Instant::now() + Duration::from_millis(ms),
    });
    post_redraw();
}

#[pyfunction]
pub fn overlay_text(py: Python<'_>, text: &str, ms: u64) {
    // DrawTextW crashes on an empty buffer; an empty caption draws nothing anyway.
    if text.is_empty() {
        return;
    }
    let text: Vec<u16> = text.encode_utf16().collect();
    py.detach(|| add(Shape::Text(text), ms));
}

#[pyfunction]
pub fn overlay_circle(py: Python<'_>, x: i32, y: i32, radius: u32, ms: u64) {
    let r = radius.min(10_000) as i32;
    py.detach(|| add(Shape::Circle { x, y, r }, ms));
}

#[pyfunction]
pub fn overlay_clear(py: Python<'_>) {
    py.detach(|| {
        lock(&ITEMS).clear();
        post_redraw();
    });
}
