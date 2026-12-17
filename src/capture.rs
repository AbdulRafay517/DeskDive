use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

use fast_image_resize::images::Image;
use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};
use image::codecs::jpeg::JpegEncoder;
use image::{ExtendedColorType, RgbImage};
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
    rgb: RgbImage,
    screen_width: u32,
    screen_height: u32,
}

#[derive(Default)]
struct Slot {
    latest: Mutex<Option<Arc<Shot>>>,
    arrived: Condvar,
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
    resizer: Resizer,
}

impl GraphicsCaptureApiHandler for Grabber {
    type Flags = Arc<Slot>;
    type Error = String;

    fn new(ctx: Context<Self::Flags>) -> Result<Self, Self::Error> {
        Ok(Self {
            slot: ctx.flags,
            resizer: Resizer::new(),
        })
    }

    fn on_frame_arrived(
        &mut self,
        frame: &mut WgcFrame,
        _control: InternalCaptureControl,
    ) -> Result<(), Self::Error> {
        let (sw, sh) = (frame.width(), frame.height());
        let mut buf = frame.buffer().map_err(|e| format!("frame buffer: {e}"))?;
        let mut owned = Vec::new();
        let src: &mut [u8] = if buf.has_padding() {
            let tight = buf.as_nopadding_buffer(&mut owned).len();
            &mut owned[..tight]
        } else {
            buf.as_raw_buffer()
        };
        let dst = resize_pixels(
            &mut self.resizer,
            src,
            (sw, sh),
            fit(sw, sh, STORED_EDGE),
            PixelType::U8x4,
        )?;
        let (w, h) = (dst.width(), dst.height());
        let rgb: Vec<u8> = dst
            .buffer()
            .chunks_exact(4)
            .flat_map(|p| [p[2], p[1], p[0]])
            .collect();
        let rgb = RgbImage::from_raw(w, h, rgb).ok_or("rgb buffer size mismatch")?;
        *lock(&self.slot.latest) = Some(Arc::new(Shot {
            rgb,
            screen_width: sw,
            screen_height: sh,
        }));
        self.slot.arrived.notify_all();
        Ok(())
    }
}

type Session = (CaptureControl<Grabber, String>, Arc<Slot>);

static SESSION: Mutex<Option<Session>> = Mutex::new(None);

fn ensure_session(guard: &mut Option<Session>) -> Result<Arc<Slot>, String> {
    if let Some((control, slot)) = guard {
        if !control.is_finished() {
            return Ok(slot.clone());
        }
    }
    let slot = Arc::new(Slot::default());
    let monitor = Monitor::primary().map_err(|e| format!("primary monitor: {e}"))?;
    let settings = Settings::new(
        monitor,
        CursorCaptureSettings::WithoutCursor,
        DrawBorderSettings::WithoutBorder,
        SecondaryWindowSettings::Default,
        MinimumUpdateIntervalSettings::Custom(Duration::from_millis(200)),
        DirtyRegionSettings::Default,
        ColorFormat::Bgra8,
        slot.clone(),
    );
    let control =
        Grabber::start_free_threaded(settings).map_err(|e| format!("start capture: {e}"))?;
    *guard = Some((control, slot.clone()));
    Ok(slot)
}

pub fn start_capture() -> Result<(), String> {
    ensure_session(&mut lock(&SESSION)).map(|_| ())
}

pub fn stop_capture() -> Result<(), String> {
    match lock(&SESSION).take() {
        Some((control, _)) => control.stop().map_err(|e| format!("stop capture: {e}")),
        None => Ok(()),
    }
}

fn latest_shot() -> Result<Arc<Shot>, String> {
    let slot = ensure_session(&mut lock(&SESSION))?;
    let (guard, timeout) = slot
        .arrived
        .wait_timeout_while(lock(&slot.latest), FIRST_FRAME_TIMEOUT, |s| s.is_none())
        .unwrap_or_else(|p| p.into_inner());
    match (&*guard, timeout.timed_out()) {
        (Some(shot), _) => Ok(shot.clone()),
        _ => Err("no frame received from capture session".into()),
    }
}

fn grab(max_edge: u32, quality: u8) -> Result<Frame, String> {
    let shot = latest_shot()?;
    let (sw, sh) = shot.rgb.dimensions();
    let (w, h) = fit(sw, sh, max_edge);
    let mut jpeg = Vec::new();
    let enc = JpegEncoder::new_with_quality(&mut jpeg, quality);
    let encode = |mut enc: JpegEncoder<&mut Vec<u8>>, px: &[u8]| {
        enc.encode(px, w, h, ExtendedColorType::Rgb8)
            .map_err(|e| format!("jpeg encode: {e}"))
    };
    if (w, h) == (sw, sh) {
        encode(enc, shot.rgb.as_raw())?;
    } else {
        let mut src = shot.rgb.as_raw().clone();
        let small = resize_pixels(&mut Resizer::new(), &mut src, (sw, sh), (w, h), PixelType::U8x3)?;
        encode(enc, small.buffer())?;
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
