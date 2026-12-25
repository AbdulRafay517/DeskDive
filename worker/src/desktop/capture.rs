use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use fast_image_resize::images::Image;
use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};
use jpeg_encoder::{ColorType, Encoder};
use windows062::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11Resource, ID3D11ShaderResourceView, ID3D11Texture2D, D3D11_BIND_RENDER_TARGET,
    D3D11_BIND_SHADER_RESOURCE, D3D11_CPU_ACCESS_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ,
    D3D11_RESOURCE_MISC_GENERATE_MIPS, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING,
};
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
// Two frames are compared cell by cell on this grid: 20x20 px cells on a 1280x720 frame.
const GRID: (u32, u32) = (64, 36);
const CELL_DELTA: u8 = 24;
// Dark or dimmed screens change by less. Up to CHANGED_CELLS such cells are noise.
const FAINT_DELTA: u8 = 12;
// A spinner, caret or the cursor stays at or below this many cells; a new button or dialog does not.
pub const CHANGED_CELLS: usize = 6;
const MAX_EDGE: u32 = STORED_EDGE;
const QUALITY: u8 = 70;
// How often await_screen looks at a screen that sends no new frames.
const SCREEN_POLL: Duration = Duration::from_millis(25);
// How much longer than asked await_screen may take to finish the frames Windows has already delivered.
const DRAIN_MS: f64 = 500.0;
const NO_FRAME: &str = "no frame received from capture session";

// Never reset, so frames from before and after a capture restart still compare as different.
static FRAME_SEQ: AtomicU64 = AtomicU64::new(0);
static GEOMETRY: AtomicU64 = AtomicU64::new(0);

fn next(counter: &AtomicU64) -> u64 {
    counter.fetch_add(1, Ordering::Relaxed) + 1
}

// Milliseconds on the performance counter, the clock Windows stamps captured frames with.
pub(crate) fn now_ms() -> f64 {
    use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
    let (mut ticks, mut per_second) = (0i64, 0i64);
    // SAFETY: both calls only write the i64 they are given, and cannot fail on Windows XP or later.
    unsafe {
        let _ = QueryPerformanceCounter(&mut ticks);
        let _ = QueryPerformanceFrequency(&mut per_second);
    }
    ticks as f64 * 1000.0 / per_second.max(1) as f64
}

/// One screenshot, with what is needed to compare it with another and to map points on it to the screen.
#[derive(Clone)]
pub struct Frame {
    encoded: Arc<Encoded>,
    grid: Vec<u8>,
    pub seq: u64,
    pub composed_ms: f64,
    pub geometry: u64,
    pub width: u32,
    pub height: u32,
    pub screen_left: i32,
    pub screen_top: i32,
    pub screen_width: u32,
    pub screen_height: u32,
}

impl Frame {
    pub fn jpeg(&self) -> &[u8] {
        &self.encoded.jpeg
    }

    pub fn changed_cells(&self, other: &Frame) -> usize {
        count_changed(&self.grid, &other.grid)
    }

    /// A frame for tests. Its first `cells` grid cells are lit, so it differs by that many from an unlit one.
    #[cfg(test)]
    pub fn fake(jpeg: &[u8], seq: u64, cells: usize, screen: (u32, u32)) -> Self {
        Self::fake_lit(jpeg, seq, cells, 200, screen)
    }

    #[cfg(test)]
    pub fn fake_lit(jpeg: &[u8], seq: u64, cells: usize, brightness: u8, screen: (u32, u32)) -> Self {
        let (width, height) = (1280, 720);
        let mut grid = vec![0; (GRID.0 * GRID.1) as usize];
        grid[..cells].fill(brightness);
        Self {
            encoded: Arc::new(Encoded { max_edge: MAX_EDGE, quality: QUALITY, jpeg: jpeg.to_vec(), width, height }),
            grid,
            seq,
            composed_ms: seq as f64,
            geometry: 1,
            width,
            height,
            screen_left: 0,
            screen_top: 0,
            screen_width: screen.0,
            screen_height: screen.1,
        }
    }
}

struct Encoded {
    max_edge: u32,
    quality: u8,
    jpeg: Vec<u8>,
    width: u32,
    height: u32,
}

#[derive(Clone, Copy, Default)]
struct Stamp {
    seq: u64,
    composed_ms: f64,
    geometry: u64,
}

struct Shot {
    rgb: Vec<u8>,
    width: u32,
    height: u32,
    screen_width: u32,
    screen_height: u32,
    stamp: Stamp,
    grid: Vec<u8>,
    encoded: Mutex<Option<Arc<Encoded>>>,
}

impl Shot {
    fn new(rgb: Vec<u8>, (width, height): (u32, u32), screen: (u32, u32), stamp: Stamp) -> Self {
        let grid = grid_luma(&rgb, width, height, GRID.0, GRID.1);
        Self {
            rgb,
            width,
            height,
            screen_width: screen.0,
            screen_height: screen.1,
            stamp,
            grid,
            encoded: Mutex::new(None),
        }
    }

    // The JPEG of this shot, encoded on first use and kept for the next caller that wants the same one.
    fn encoded(&self, max_edge: u32, quality: u8) -> Result<Arc<Encoded>, String> {
        let mut cached = lock(&self.encoded);
        if let Some(hit) = cached.as_ref().filter(|e| (e.max_edge, e.quality) == (max_edge, quality)) {
            return Ok(hit.clone());
        }
        let encoded = Arc::new(encode(self, max_edge, quality)?);
        *cached = Some(encoded.clone());
        Ok(encoded)
    }

    fn frame(&self, max_edge: u32, quality: u8) -> Result<Frame, String> {
        let encoded = self.encoded(max_edge, quality)?;
        Ok(Frame {
            width: encoded.width,
            height: encoded.height,
            encoded,
            grid: self.grid.clone(),
            seq: self.stamp.seq,
            composed_ms: self.stamp.composed_ms,
            geometry: self.stamp.geometry,
            // The primary monitor's origin is (0, 0) by definition of the Windows virtual desktop.
            screen_left: 0,
            screen_top: 0,
            screen_width: self.screen_width,
            screen_height: self.screen_height,
        })
    }
}

#[derive(Default)]
struct Raw {
    stamp: Stamp,
    bgra: Vec<u8>,
    width: u32,
    height: u32,
    // The size of the screen itself: bgra may already have been shrunk by the GPU.
    screen: (u32, u32),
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

// The deepest mip whose long edge still covers the stored edge; 0 is the frame itself.
fn mip_level(width: u32, height: u32, stored_edge: u32) -> u32 {
    (width.max(height) / stored_edge.max(1)).checked_ilog2().unwrap_or(0)
}

type Win062<T> = windows062::core::Result<T>;

// Textures that halve a frame on the GPU, so that only a fraction of its pixels is copied to the CPU.
struct Shrinker {
    size: (u32, u32),
    level: u32,
    chain: ID3D11Texture2D,
    view: ID3D11ShaderResourceView,
    staging: ID3D11Texture2D,
}

impl Shrinker {
    fn new(device: &ID3D11Device, frame: &D3D11_TEXTURE2D_DESC, level: u32) -> Win062<Self> {
        let create = |desc: D3D11_TEXTURE2D_DESC| -> Win062<ID3D11Texture2D> {
            let mut texture = None;
            // SAFETY: desc is fully initialised and texture outlives the call.
            unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture))? };
            texture.ok_or_else(windows062::core::Error::empty)
        };
        let chain = create(D3D11_TEXTURE2D_DESC {
            MipLevels: level + 1,
            ArraySize: 1,
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: D3D11_RESOURCE_MISC_GENERATE_MIPS.0 as u32,
            ..*frame
        })?;
        let staging = create(D3D11_TEXTURE2D_DESC {
            Width: frame.Width >> level,
            Height: frame.Height >> level,
            MipLevels: 1,
            ArraySize: 1,
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
            ..*frame
        })?;
        let mut view = None;
        // SAFETY: chain was created on this device with the shader-resource flag; view outlives the call.
        unsafe { device.CreateShaderResourceView(&chain, None, Some(&mut view))? };
        let view = view.ok_or_else(windows062::core::Error::empty)?;
        Ok(Self { size: (frame.Width, frame.Height), level, chain, view, staging })
    }

    // Copies the shrunk frame into out, without row padding, and returns its size.
    fn shrink(&self, frame: &WgcFrame, out: &mut Vec<u8>) -> Win062<(u32, u32)> {
        let context = frame.device_context();
        let (width, height) = (self.size.0 >> self.level, self.size.1 >> self.level);
        let (row, rows) = (width as usize * 4, height as usize);
        let staging: &ID3D11Resource = (&self.staging).into();
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: every texture belongs to the frame's device, and the sizes and levels match their descriptions.
        // While mapped, pData holds `rows` rows of RowPitch bytes, each at least `row` bytes long.
        unsafe {
            context.CopySubresourceRegion(&self.chain, 0, 0, 0, 0, frame.as_raw_texture(), 0, None);
            context.GenerateMips(&self.view);
            context.CopySubresourceRegion(staging, 0, 0, 0, 0, &self.chain, self.level, None);
            context.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            let pitch = mapped.RowPitch as usize;
            let pixels = std::slice::from_raw_parts(mapped.pData.cast::<u8>(), pitch * (rows - 1) + row);
            out.clear();
            pixels.chunks(pitch).for_each(|line| out.extend_from_slice(&line[..row]));
            context.Unmap(staging, 0);
        }
        Ok((width, height))
    }
}

fn copy_whole(frame: &mut WgcFrame, out: &mut Vec<u8>) -> Result<(u32, u32), String> {
    let size = (frame.width(), frame.height());
    let mut buf = frame.buffer().map_err(|e| format!("frame buffer: {e}"))?;
    let mut owned = Vec::new();
    let src: &[u8] = if buf.has_padding() {
        buf.as_nopadding_buffer(&mut owned)
    } else {
        buf.as_raw_buffer()
    };
    out.clear();
    out.extend_from_slice(src);
    Ok(size)
}

struct Grabber {
    slot: Arc<Slot>,
    geometry: u64,
    size: Option<(u32, u32)>,
    shrinker: Option<Shrinker>,
    gpu_failed: bool, // once it has, frames are shrunk on the CPU until capture restarts
}

impl Grabber {
    fn shrink(&mut self, frame: &WgcFrame, level: u32, out: &mut Vec<u8>) -> Win062<(u32, u32)> {
        let size = (frame.width(), frame.height());
        if self.shrinker.as_ref().is_none_or(|s| s.size != size) {
            self.shrinker = Some(Shrinker::new(frame.device(), frame.desc(), level)?);
        }
        self.shrinker.as_ref().map_or(Ok(size), |s| s.shrink(frame, out))
    }

    // Fills out with the frame's pixels, shrunk on the GPU if it is large enough, and returns their size.
    fn read(&mut self, frame: &mut WgcFrame, out: &mut Vec<u8>) -> Result<(u32, u32), String> {
        let level = mip_level(frame.width(), frame.height(), STORED_EDGE);
        if level > 0 && !self.gpu_failed {
            match self.shrink(frame, level, out) {
                Ok(size) => return Ok(size),
                Err(e) => {
                    self.gpu_failed = true;
                    let message = format!("shrinking frames on the GPU failed, using the CPU: {e}");
                    eprintln!("{{\"level\": \"WARNING\", \"message\": {message:?}}}");
                }
            }
        }
        copy_whole(frame, out)
    }
}

impl GraphicsCaptureApiHandler for Grabber {
    type Flags = Arc<Slot>;
    type Error = String;

    fn new(ctx: Context<Self::Flags>) -> Result<Self, Self::Error> {
        Ok(Self { slot: ctx.flags, geometry: next(&GEOMETRY), size: None, shrinker: None, gpu_failed: false })
    }

    fn on_frame_arrived(
        &mut self,
        frame: &mut WgcFrame,
        _control: InternalCaptureControl,
    ) -> Result<(), Self::Error> {
        let (width, height) = (frame.width(), frame.height());
        if self.size.replace((width, height)).is_some_and(|size| size != (width, height)) {
            self.geometry = next(&GEOMETRY);
        }
        let composed_ms = frame.timestamp().map_or_else(|_| now_ms(), |t| t.Duration as f64 / 10_000.0);
        let slot = self.slot.clone();
        let mut raw = lock(&slot.raw);
        (raw.width, raw.height) = self.read(frame, &mut raw.bgra)?;
        raw.screen = (width, height);
        raw.stamp = Stamp { seq: next(&FRAME_SEQ), composed_ms, geometry: self.geometry };
        drop(raw);
        self.slot.raw_arrived.notify_all();
        Ok(())
    }
}

fn downscale(raw: &mut Raw, resizer: &mut Resizer) -> Result<Shot, String> {
    // Sized from the screen, so a frame the GPU has already shrunk does not round to a different size.
    let (dw, dh) = fit(raw.screen.0, raw.screen.1, STORED_EDGE);
    let dst = resize_pixels(resizer, &mut raw.bgra, (raw.width, raw.height), (dw, dh), PixelType::U8x4)?;
    let mut rgb = vec![0; dst.buffer().len() / 4 * 3];
    for (to, from) in rgb.chunks_exact_mut(3).zip(dst.buffer().chunks_exact(4)) {
        to.copy_from_slice(&[from[2], from[1], from[0]]);
    }
    Ok(Shot::new(rgb, (dw, dh), raw.screen, raw.stamp))
}

fn run_worker(slot: &Slot) {
    let mut local = Raw::default();
    let mut resizer = Resizer::new();
    let mut done = 0;
    loop {
        {
            let mut raw = lock(&slot.raw);
            while raw.stamp.seq == done && !slot.stop.load(Ordering::Acquire) {
                raw = slot.raw_arrived.wait(raw).unwrap_or_else(|p| p.into_inner());
            }
            if slot.stop.load(Ordering::Acquire) {
                return;
            }
            std::mem::swap(&mut *raw, &mut local);
            raw.stamp = local.stamp;
            done = local.stamp.seq;
        }
        *lock(&slot.shot) = Some(downscale(&mut local, &mut resizer).map(Arc::new));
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
        .unwrap_or_else(|| Err(NO_FRAME.to_string()))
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

fn cells_over(delta: u8, a: &[u8], b: &[u8]) -> usize {
    a.iter().zip(b).filter(|(a, b)| a.abs_diff(**b) > delta).count()
}

// How many cells differ. Faint differences count only when they cover more than a caret or spinner would.
fn count_changed(a: &[u8], b: &[u8]) -> usize {
    let faint = cells_over(FAINT_DELTA, a, b);
    if faint > CHANGED_CELLS { faint } else { cells_over(CELL_DELTA, a, b) }
}

pub(crate) fn grid_luma(rgb: &[u8], width: u32, height: u32, cols: u32, rows: u32) -> Vec<u8> {
    let cols = cols.clamp(1, 64);
    let rows = rows.clamp(1, 64);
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

pub(crate) fn backdrop_luma(cols: u32, rows: u32) -> Option<Vec<u8>> {
    let slot = SESSION.try_lock().ok()?.as_ref()?.1.clone();
    let shot = slot.shot.try_lock().ok()?.as_ref()?.as_ref().ok()?.clone();
    if shot.width == 0 || shot.height == 0 {
        return None;
    }
    Some(grid_luma(&shot.rgb, shot.width, shot.height, cols, rows))
}

fn encode(shot: &Shot, max_edge: u32, quality: u8) -> Result<Encoded, String> {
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
    Ok(Encoded { max_edge, quality, jpeg, width: w, height: h })
}

// Decides when the screen has reacted to an action and then stopped changing.
struct Settle {
    after_ms: f64,
    still_ms: f64,
    still_since: f64,
    ignored_cells: usize,
    reacted: bool,
}

impl Settle {
    fn new(after_ms: f64, still_ms: f64, now_ms: f64) -> Self {
        Self { after_ms, still_ms, still_since: now_ms, ignored_cells: CHANGED_CELLS, reacted: false }
    }

    // From here on, the smallest change counts as the reaction.
    fn accept_any_change(&mut self) {
        self.ignored_cells = 0;
    }

    fn has_reacted(&self, composed_ms: f64, vs_baseline: usize) -> bool {
        composed_ms > self.after_ms && vs_baseline > self.ignored_cells
    }

    // Takes the newest frame, with how many cells differ from the baseline and from the screen as it last moved.
    fn observe(&mut self, composed_ms: f64, vs_baseline: usize, vs_previous: usize, now_ms: f64) -> bool {
        let reacted = self.has_reacted(composed_ms, vs_baseline);
        // A reaction can start too small to count as movement: the first frame of a fade.
        if vs_previous > CHANGED_CELLS || (reacted && !self.reacted) {
            self.still_since = now_ms;
        }
        self.reacted = reacted;
        reacted && now_ms - self.still_since >= self.still_ms
    }
}

// Measures movement against the screen as it was when it last moved, not against the frame before: from one frame to
// the next a slow fade changes too little to count.
struct Motion {
    grid: Vec<u8>,
}

impl Motion {
    fn new(grid: &[u8]) -> Self {
        Self { grid: grid.to_vec() }
    }

    fn cells_moved(&mut self, grid: &[u8]) -> usize {
        let moved = count_changed(&self.grid, grid);
        if moved > CHANGED_CELLS {
            self.grid = grid.to_vec();
        }
        moved
    }
}

fn wait_for_reaction(
    after_ms: f64,
    baseline: &[u8],
    still_ms: f64,
    timeout_ms: f64,
    mut patience_ms: f64,
) -> Result<(Arc<Shot>, bool), String> {
    let started = now_ms();
    let mut deadline = started + timeout_ms;
    let mut settle = Settle::new(after_ms, still_ms, started);
    let mut motion = Motion::new(baseline);
    let mut extended = false;
    let mut seen = 0;
    let mut vs_baseline = 0;
    let mut plain_vs_baseline = 0;
    loop {
        let slot = ensure_session(&mut lock(&SESSION))?;
        let delivered = lock(&slot.raw).stamp.seq;
        let poll = Duration::from_secs_f64((deadline - now_ms()).max(1.0) / 1000.0).min(SCREEN_POLL);
        let (guard, _) = slot
            .shot_ready
            .wait_timeout_while(lock(&slot.shot), poll, |shot| match shot {
                None => true,
                Some(Ok(shot)) => shot.stamp.seq == seen,
                Some(Err(_)) => false,
            })
            .unwrap_or_else(|p| p.into_inner());
        let current = guard.clone().transpose()?;
        drop(guard);
        let now = now_ms();
        let expired = now >= deadline + DRAIN_MS;
        let Some(shot) = current else {
            if expired {
                return Err(NO_FRAME.to_string());
            }
            continue;
        };
        let mut vs_previous = 0;
        if shot.stamp.seq != seen {
            vs_previous = motion.cells_moved(&shot.grid);
            vs_baseline = count_changed(baseline, &shot.grid);
            plain_vs_baseline = cells_over(CELL_DELTA, baseline, &shot.grid);
        }
        // Moving the mouse to a target alone causes faint changes, so before the time limit only a plain one is a reaction.
        let reaction = if extended { vs_baseline } else { plain_vs_baseline };
        if settle.observe(shot.stamp.composed_ms, reaction, vs_previous, now) {
            return Ok((shot, vs_baseline > CHANGED_CELLS));
        }
        // Out of time: hand over the newest frame, but only once every frame already delivered has been processed.
        if now >= deadline && (shot.stamp.seq >= delivered || expired) {
            let is_new = shot.stamp.composed_ms > after_ms;
            if patience_ms > 0.0 && !(is_new && vs_baseline > 0) {
                deadline = now + std::mem::take(&mut patience_ms);
                extended = true;
                settle.accept_any_change();
                continue;
            }
            return Ok((shot, is_new && vs_baseline > CHANGED_CELLS));
        }
        seen = shot.stamp.seq;
    }
}

/// Waits for the screen to react to an action sent at after_ms and then hold still. Returns the newest frame and
/// whether it differs from the baseline. While nothing at all has changed, waits up to patience_ms beyond timeout_ms.
pub(crate) fn await_screen(
    after_ms: f64,
    baseline: &Frame,
    still_ms: u32,
    timeout_ms: u32,
    patience_ms: u32,
) -> Result<(Frame, bool), String> {
    let (shot, changed) =
        wait_for_reaction(after_ms, &baseline.grid, still_ms.into(), timeout_ms.into(), patience_ms.into())?;
    Ok((shot.frame(MAX_EDGE, QUALITY)?, changed))
}

pub(crate) fn capture_frame() -> Result<Frame, String> {
    latest_shot()?.frame(MAX_EDGE, QUALITY)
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

    #[test]
    fn count_changed_ignores_small_differences() {
        let a = vec![100u8; 64 * 36];
        let mut b = a.clone();
        b[0] = 124; // delta 24: not changed
        b[1] = 125; // delta 25: changed
        b[2] = 60; // delta 40: changed
        assert_eq!(count_changed(&a, &b), 2);
    }

    #[test]
    fn faint_changes_count_once_they_cover_more_than_a_caret() {
        let a = vec![20u8; 64 * 36];
        let mut b = a.clone();
        b[..6].fill(33);
        assert_eq!(count_changed(&a, &b), 0);
        b[..18].fill(33);
        assert_eq!(count_changed(&a, &b), 18);
        b.fill(32); // delta 12: still noise, however much of the screen it covers
        assert_eq!(count_changed(&a, &b), 0);
    }

    #[test]
    fn grid_luma_supports_the_64x36_grid() {
        let rgb = vec![200u8; 128 * 72 * 3];
        assert_eq!(grid_luma(&rgb, 128, 72, 64, 36).len(), 64 * 36);
    }

    #[test]
    fn an_unchanged_shot_is_encoded_once_per_size_and_quality() {
        let shot = Shot::new(vec![120u8; 64 * 36 * 3], (64, 36), (64, 36), Stamp::default());
        let first = shot.encoded(1280, 70).unwrap();
        assert!(Arc::ptr_eq(&first, &shot.encoded(1280, 70).unwrap()));
        assert_eq!(shot.encoded(32, 70).unwrap().width, 32);
    }

    #[test]
    fn settle_needs_a_change_after_the_action_then_stillness() {
        let mut s = Settle::new(1000.0, 200.0, 1000.0);
        assert!(!s.observe(990.0, 50, 50, 1010.0)); // composed before the action: ignored
        assert!(!s.observe(1050.0, 50, 50, 1060.0)); // reacted, not yet still
        assert!(!s.observe(1100.0, 60, 20, 1110.0)); // still moving
        assert!(!s.observe(1100.0, 60, 0, 1300.0)); // 190 ms still
        assert!(s.observe(1100.0, 60, 0, 1311.0)); // 201 ms still
    }

    #[test]
    fn settle_never_fires_on_sub_threshold_change() {
        let mut s = Settle::new(1000.0, 200.0, 1000.0);
        assert!(!s.observe(1050.0, 6, 6, 1060.0));
        assert!(!s.observe(1050.0, 6, 0, 2000.0));
    }

    #[test]
    fn a_late_reaction_may_be_small_but_must_hold_still_from_when_it_starts() {
        let mut s = Settle::new(1000.0, 200.0, 1000.0);
        assert!(!s.observe(1050.0, 1, 1, 1700.0));
        s.accept_any_change();
        assert!(!s.observe(1050.0, 0, 0, 1710.0));
        assert!(!s.observe(1750.0, 1, 1, 1760.0)); // the first frame of a fade
        assert!(!s.observe(1800.0, 30, 30, 1810.0));
        assert!(!s.observe(1800.0, 30, 0, 2000.0));
        assert!(s.observe(1800.0, 30, 0, 2011.0));
    }

    #[test]
    fn mip_level_keeps_the_long_edge_at_or_above_the_stored_edge() {
        assert_eq!(mip_level(3840, 2400, 1280), 1); // 1920x1200
        assert_eq!(mip_level(5120, 2880, 1280), 2); // 1280x720
        assert_eq!(mip_level(2560, 1440, 1280), 1); // 1280x720
        assert_eq!(mip_level(2559, 1440, 1280), 0);
        assert_eq!(mip_level(1920, 1080, 1280), 0);
        assert_eq!(mip_level(1024, 768, 1280), 0);
    }

    #[test]
    fn a_frame_shrunk_on_the_gpu_ends_up_the_same_size_as_one_that_was_not() {
        for screen in [(3840, 2400), (2736, 1824), (2561, 1441), (1441, 2561)] {
            let sizes = [0, mip_level(screen.0, screen.1, STORED_EDGE)].map(|level| {
                let (width, height) = (screen.0 >> level, screen.1 >> level);
                let bgra = vec![90; (width * height * 4) as usize];
                let mut raw = Raw { bgra, width, height, screen, ..Raw::default() };
                let shot = downscale(&mut raw, &mut Resizer::new()).unwrap();
                (shot.width, shot.height, shot.screen_width, shot.screen_height)
            });
            assert_eq!(sizes[0], sizes[1], "{screen:?}");
        }
    }

    #[test]
    fn a_slow_fade_counts_as_movement() {
        let mut motion = Motion::new(&[0; 100]);
        // 8 a frame: too little to see from one frame to the next, plain to see over two.
        let moved: Vec<bool> = (1u8..=6).map(|i| motion.cells_moved(&[i * 8; 100]) > CHANGED_CELLS).collect();
        assert_eq!(moved, [false, true, false, true, false, true]);
        assert_eq!(motion.cells_moved(&[48; 100]), 0);
    }
}
