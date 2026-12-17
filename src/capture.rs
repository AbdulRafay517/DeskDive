use image::codecs::jpeg::JpegEncoder;
use image::imageops::{resize, FilterType};
use image::{DynamicImage, ExtendedColorType};
use pyo3::exceptions::PyRuntimeError;
use pyo3::prelude::*;
use xcap::Monitor;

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

fn grab(max_edge: u32, quality: u8) -> Result<Frame, String> {
    let monitors = Monitor::all().map_err(|e| format!("enumerate monitors: {e}"))?;
    let primary = monitors
        .into_iter()
        .find(|m| m.is_primary().unwrap_or(false))
        .ok_or("no primary monitor")?;
    let q = |e: xcap::XCapError| format!("read monitor geometry: {e}");
    let (screen_left, screen_top) = (primary.x().map_err(q)?, primary.y().map_err(q)?);
    let rgba = primary
        .capture_image()
        .map_err(|e| format!("capture: {e}"))?;
    let (screen_width, screen_height) = rgba.dimensions();

    let mut rgb = DynamicImage::ImageRgba8(rgba).into_rgb8();
    let long = screen_width.max(screen_height);
    if long > max_edge {
        let scale = f64::from(max_edge) / f64::from(long);
        let w = ((f64::from(screen_width) * scale).round() as u32).max(1);
        let h = ((f64::from(screen_height) * scale).round() as u32).max(1);
        rgb = resize(&rgb, w, h, FilterType::Triangle);
    }
    let (width, height) = rgb.dimensions();

    let mut jpeg = Vec::new();
    JpegEncoder::new_with_quality(&mut jpeg, quality)
        .encode(rgb.as_raw(), width, height, ExtendedColorType::Rgb8)
        .map_err(|e| format!("jpeg encode: {e}"))?;
    Ok(Frame {
        jpeg,
        width,
        height,
        screen_left,
        screen_top,
        screen_width,
        screen_height,
    })
}

#[pyfunction]
#[pyo3(signature = (max_edge = 1280, quality = 70))]
pub fn capture_frame(py: Python<'_>, max_edge: u32, quality: u8) -> PyResult<Frame> {
    py.detach(|| grab(max_edge.max(1), quality.clamp(1, 100)))
        .map_err(PyRuntimeError::new_err)
}
