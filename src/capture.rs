use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use fast_image_resize::images::Image;
use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};
use jpeg_encoder::{ColorType, Encoder};
use pyo3::exceptions::PyRuntimeError;
use pyo3::prelude::*;
use windows_capture::capture::{CaptureControl, Context, GraphicsCaptureApiHandler};
use windows_capture::graphics_capture_api::InternalCaptureControl;
use windows_capture::frame::Frame as WgcFrame;
use windows_capture::monitor::Monitor;
use windows_capture::settings::{
    ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings,
    MinimumUpdateIntervalSettings, SecondaryWindowSettings, Settings,
};

// Frames are pre-scaled to this long edge in the capture callback; larger max_edge values are capped.
const STORED_EDGE: u32 = 1280;
const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(3);

#[pyclass(frozen)]
pub struct Frame {
    #[pyo3(get)]
    jpeg: Vec<u8>,
    #[pyo3(get)]
    width: u32,
    #[pyo3(get)]
    height: u32,
    #[pyo3(get)]
    screen_left: i32,
    #[pyo3(get)]
    screen_top: i32,
    #[pyo3(get)]
    screen_width: u32,
    #[pyo3(get)]
    screen_height: u32,
}

struct Shot {
    rgb: Vec<u8>,
    width: u32,
    height: u32,
    screen_width: u32,
    screen_height: u32,
}

#[derive(Default)]
struct Raw {
    seq: u64,
    bgra: Vec<u8>,
    width: u32,
    height: u32,
}

// The callback only copies the newest BGRA frame (fast, so the frame pool never backs up); a worker
// thread downscales the newest copy, so the stored shot is never stale once the worker catches up.
#[derive(Default)]
struct Slot {
    raw: Mutex<Raw>,
    raw_arrived: Condvar,
    shot: Mutex<Option<Result<Arc<Shot>, String>>>,
    shot_ready: Condvar,
    stop: AtomicBool,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

fn fit(width: u32, height: u32, max_edge: u32) -> (u32, u32) {
    let long = width.max(height);
    if long <= max_edge {
        return (width, height);
    }
    let scale = f64::from(max_edge) / f64::from(long);
    let scaled = |v: u32| ((f64::from(v) * scale).round() as u32).max(1);
    (scaled(width), scaled(height))
}

fn resize_pixels(
    resizer: &mut Resizer,
    src: &mut [u8],
    (sw, sh): (u32, u32),
    (dw, dh): (u32, u32),
    pixel: PixelType,
) -> Result<Image<'static>, String> {
    let src = Image::from_slice_u8(sw, sh, src, pixel).map_err(|e| format!("resize src: {e}"))?;
    let mut dst = Image::new(dw, dh, pixel);
    let opts = ResizeOptions::new()
        .resize_alg(ResizeAlg::Convolution(FilterType::Bilinear))
        .use_alpha(false);
    resizer
        .resize(&src, &mut dst, &opts)
        .map_err(|e| format!("resize: {e}"))?;
    Ok(dst)
}

struct Grabber {
    slot: Arc<Slot>,
}

impl GraphicsCaptureApiHandler for Grabber {
    type Flags = Arc<Slot>;
    type Error = String;

    fn new(ctx: Context<Self::Flags>) -> Result<Self, Self::Error> {
        Ok(Self { slot: ctx.flags })
    }

    fn on_frame_arrived(
        &mut self,
        frame: &mut WgcFrame,
        _control: InternalCaptureControl,
    ) -> Result<(), Self::Error> {
        let (width, height) = (frame.width(), frame.height());
        let mut buf = frame.buffer().map_err(|e| format!("frame buffer: {e}"))?;
        let mut owned = Vec::new();
        let src: &[u8] = if buf.has_padding() {
            buf.as_nopadding_buffer(&mut owned)
        } else {
            buf.as_raw_buffer()
        };
        let mut raw = lock(&self.slot.raw);
        raw.bgra.clear();
        raw.bgra.extend_from_slice(src);
        raw.width = width;
        raw.height = height;
        raw.seq += 1;
        drop(raw);
        self.slot.raw_arrived.notify_all();
        Ok(())
    }
}

fn downscale(raw: &mut Raw) -> Result<Shot, String> {
    let (sw, sh) = (raw.width, raw.height);
    let (dw, dh) = fit(sw, sh, STORED_EDGE);
    let dst = resize_pixels(&mut Resizer::new(), &mut raw.bgra, (sw, sh), (dw, dh), PixelType::U8x4)?;
    let rgb: Vec<u8> = dst
        .buffer()
        .chunks_exact(4)
        .flat_map(|p| [p[2], p[1], p[0]])
        .collect();
    Ok(Shot {
        rgb,
        width: dw,
        height: dh,
        screen_width: sw,
        screen_height: sh,
    })
}

fn run_worker(slot: &Slot) {
    let mut local = Raw::default();
    let mut done = 0;
    loop {
        {
            let mut raw = lock(&slot.raw);
            while raw.seq == done && !slot.stop.load(Ordering::Acquire) {
                raw = slot.raw_arrived.wait(raw).unwrap_or_else(|p| p.into_inner());
            }
            if slot.stop.load(Ordering::Acquire) {
                return;
            }
            std::mem::swap(&mut *raw, &mut local);
            raw.seq = local.seq;
            done = local.seq;
        }
        *lock(&slot.shot) = Some(downscale(&mut local).map(Arc::new));
        slot.shot_ready.notify_all();
    }
}

type Session = (CaptureControl<Grabber, String>, Arc<Slot>, JoinHandle<()>, isize);

static SESSION: Mutex<Option<Session>> = Mutex::new(None);

fn primary_hmonitor() -> isize {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::Graphics::Gdi::{MonitorFromPoint, MONITOR_DEFAULTTOPRIMARY};
    // SAFETY: plain Win32 call returning the current primary monitor handle.
    unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY).0 as isize }
}

fn shutdown((control, slot, worker, _): Session) -> Result<(), String> {
    slot.stop.store(true, Ordering::Release);
    slot.raw_arrived.notify_all();
    let stopped = control.stop().map_err(|e| format!("stop capture: {e}"));
    worker.join().map_err(|_| "capture worker panicked".to_string())?;
    stopped
}

fn ensure_session(guard: &mut Option<Session>) -> Result<Arc<Slot>, String> {
    let current_monitor = primary_hmonitor();
    if let Some((control, slot, _, mon)) = guard {
        if !control.is_finished() && *mon == current_monitor {
            return Ok(slot.clone());
        }
    }
    if let Some(dead) = guard.take() {
        // The capture thread ended or the primary monitor changed; stop and reap before restarting.
        let _ = shutdown(dead);
    }
    let slot = Arc::new(Slot::default());
    let monitor = Monitor::primary().map_err(|e| format!("primary monitor: {e}"))?;
    let settings = Settings::new(
        monitor,
        CursorCaptureSettings::WithoutCursor,
        DrawBorderSettings::WithoutBorder,
        SecondaryWindowSettings::Default,
        // No minimum interval: with one, the last frame of a burst of changes was held back until the screen
        // changed again, so a screenshot taken after an action could still show the screen from before it.
        MinimumUpdateIntervalSettings::Default,
        DirtyRegionSettings::Default,
        ColorFormat::Bgra8,
        slot.clone(),
    );
    let control =
        Grabber::start_free_threaded(settings).map_err(|e| format!("start capture: {e}"))?;
    let worker = thread::spawn({
        let slot = slot.clone();
        move || run_worker(&slot)
    });
    *guard = Some((control, slot.clone(), worker, current_monitor));
    Ok(slot)
}

pub fn start_capture() -> Result<(), String> {
    ensure_session(&mut lock(&SESSION)).map(|_| ())
}

pub fn stop_capture() -> Result<(), String> {
    let session = lock(&SESSION).take();
    session.map_or(Ok(()), shutdown)
}

fn latest_shot() -> Result<Arc<Shot>, String> {
    let slot = ensure_session(&mut lock(&SESSION))?;
    let (guard, _) = slot
        .shot_ready
        .wait_timeout_while(lock(&slot.shot), FIRST_FRAME_TIMEOUT, |s| s.is_none())
        .unwrap_or_else(|p| p.into_inner());
    guard
        .clone()
        .unwrap_or_else(|| Err("no frame received from capture session".to_string()))
}

// Mean luma (0..1) of a screen-pixel rectangle in the newest captured frame, for picking ink that contrasts with it.
// Never waits or starts capture: None when no frame is at hand. The overlay is excluded from capture, so this is the
// desktop under it.
pub(crate) fn region_luma(left: i32, top: i32, right: i32, bottom: i32) -> Option<f32> {
    let slot = SESSION.try_lock().ok()?.as_ref()?.1.clone();
    let shot = slot.shot.try_lock().ok()?.as_ref()?.as_ref().ok()?.clone();
    let sx = shot.width as f32 / shot.screen_width.max(1) as f32;
    let sy = shot.height as f32 / shot.screen_height.max(1) as f32;
    let x0 = ((left as f32 * sx) as i64).clamp(0, shot.width as i64 - 1) as u32;
    let x1 = ((right as f32 * sx) as i64).clamp(x0 as i64 + 1, shot.width as i64) as u32;
    let y0 = ((top as f32 * sy) as i64).clamp(0, shot.height as i64 - 1) as u32;
    let y1 = ((bottom as f32 * sy) as i64).clamp(y0 as i64 + 1, shot.height as i64) as u32;
    let step = (((x1 - x0) * (y1 - y0)) as f32 / 400.0).sqrt().max(1.0) as usize;
    let (mut sum, mut n) = (0.0f32, 0u32);
    for y in (y0..y1).step_by(step) {
        for x in (x0..x1).step_by(step) {
            let i = ((y * shot.width + x) * 3) as usize;
            let p = &shot.rgb[i..i + 3];
            sum += 0.2126 * p[0] as f32 + 0.7152 * p[1] as f32 + 0.0722 * p[2] as f32;
            n += 1;
        }
    }
    (n > 0).then(|| sum / n as f32 / 255.0)
}

pub(crate) fn grid_luma(rgb: &[u8], width: u32, height: u32, cols: u32, rows: u32) -> Vec<u8> {
    let cols = cols.clamp(1, 32);
    let rows = rows.clamp(1, 32);
    let mut out = Vec::with_capacity((cols * rows) as usize);
    for r in 0..rows {
        let y0 = (r * height) / rows;
        let y1 = (((r + 1) * height) / rows).max(y0 + 1).min(height);
        for c in 0..cols {
            let x0 = (c * width) / cols;
            let x1 = (((c + 1) * width) / cols).max(x0 + 1).min(width);
            let sy = ((y1 - y0) / 3).max(1);
            let sx = ((x1 - x0) / 3).max(1);
            let (mut sum, mut n) = (0.0f32, 0u32);
            let mut y = y0;
            while y < y1 {
                let mut x = x0;
                while x < x1 {
                    let i = ((y * width + x) * 3) as usize;
                    if i + 2 < rgb.len() {
                        sum += 0.2126 * rgb[i] as f32
                            + 0.7152 * rgb[i + 1] as f32
                            + 0.0722 * rgb[i + 2] as f32;
                        n += 1;
                    }
                    x += sx;
                }
                y += sy;
            }
            let mean = if n > 0 { (sum / n as f32).clamp(0.0, 255.0).round() as u8 } else { 0 };
            out.push(mean);
        }
    }
    out
}

#[pyfunction]
#[pyo3(signature = (cols = 16, rows = 9))]
pub fn backdrop_luma(py: Python<'_>, cols: u32, rows: u32) -> Option<Vec<u8>> {
    py.detach(|| {
        let slot = SESSION.try_lock().ok()?.as_ref()?.1.clone();
        let shot = slot.shot.try_lock().ok()?.as_ref()?.as_ref().ok()?.clone();
        if shot.width == 0 || shot.height == 0 {
            return None;
        }
        Some(grid_luma(&shot.rgb, shot.width, shot.height, cols, rows))
    })
}

fn grab(max_edge: u32, quality: u8) -> Result<Frame, String> {
    let shot = latest_shot()?;
    let (sw, sh) = (shot.width, shot.height);
    let (w, h) = fit(sw, sh, max_edge);
    let mut jpeg = Vec::new();
    let encoder = Encoder::new(&mut jpeg, quality);
    let dims = |v: u32| u16::try_from(v).map_err(|e| format!("frame too large for jpeg: {e}"));
    let (ew, eh) = (dims(w)?, dims(h)?);
    let encode = |px: &[u8]| {
        encoder
            .encode(px, ew, eh, ColorType::Rgb)
            .map_err(|e| format!("jpeg encode: {e}"))
    };
    if (w, h) == (sw, sh) {
        encode(&shot.rgb)?;
    } else {
        let mut src = shot.rgb.clone();
        let small = resize_pixels(&mut Resizer::new(), &mut src, (sw, sh), (w, h), PixelType::U8x3)?;
        encode(small.buffer())?;
    }
    Ok(Frame {
        jpeg,
        width: w,
        height: h,
        // The primary monitor's origin is (0, 0) by definition of the Windows virtual desktop.
        screen_left: 0,
        screen_top: 0,
        screen_width: shot.screen_width,
        screen_height: shot.screen_height,
    })
}

#[pyfunction]
#[pyo3(signature = (max_edge = 1280, quality = 70))]
pub fn capture_frame(py: Python<'_>, max_edge: u32, quality: u8) -> PyResult<Frame> {
    py.detach(|| grab(max_edge.max(1), quality.clamp(1, 100)))
        .map_err(PyRuntimeError::new_err)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grid_luma_distinguishes_light_and_dark_regions() {
        let (w, h) = (8u32, 4u32);
        let mut rgb = vec![0u8; (w * h * 3) as usize];
        for y in 0..h {
            for x in 0..w {
                let v = if x < 4 { 240u8 } else { 20u8 };
                let i = ((y * w + x) * 3) as usize;
                rgb[i] = v;
                rgb[i + 1] = v;
                rgb[i + 2] = v;
            }
        }
        let grid = grid_luma(&rgb, w, h, 2, 2);
        assert_eq!(grid, vec![240, 20, 240, 20]);
    }
}
