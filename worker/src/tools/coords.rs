use crate::desktop::capture::Frame;

// Gemini points at images on a 0-1000 grid per axis, whatever the image size (measured: it never answers in pixels).
const SCALE: f64 = 1000.0;

/// Where on the screen a frame was taken.
#[derive(Debug, Clone, Copy)]
pub struct FrameGeom {
    pub left: i32,
    pub top: i32,
    pub width: u32,
    pub height: u32,
}

impl From<&Frame> for FrameGeom {
    fn from(f: &Frame) -> Self {
        Self { left: f.screen_left, top: f.screen_top, width: f.screen_width, height: f.screen_height }
    }
}

impl FrameGeom {
    pub fn contains(&self, x: i32, y: i32) -> bool {
        let within = |v: i32, origin: i32, size: u32| (0..i64::from(size)).contains(&(i64::from(v) - i64::from(origin)));
        within(x, self.left, self.width) && within(y, self.top, self.height)
    }
}

pub fn frame_to_screen(x: f64, y: f64, f: &FrameGeom) -> (i32, i32) {
    let axis = |v: f64, origin: i32, size: u32| {
        let origin = f64::from(origin);
        let point = (origin + v.clamp(0.0, SCALE) * f64::from(size) / SCALE).round_ties_even();
        point.min(origin + f64::from(size) - 1.0).max(origin) as i32
    };
    (axis(x, f.left, f.width), axis(y, f.top, f.height))
}

pub fn screen_to_frame(x: i32, y: i32, f: &FrameGeom) -> (i32, i32) {
    let axis = |v: i32, origin: i32, size: u32| {
        let point = (f64::from(v) - f64::from(origin)) * SCALE / f64::from(size);
        point.round_ties_even().clamp(0.0, SCALE) as i32
    };
    (axis(x, f.left, f.width), axis(y, f.top, f.height))
}

#[cfg(test)]
mod tests {
    use super::*;

    const FR: FrameGeom = FrameGeom { left: 0, top: 0, width: 2880, height: 1800 };

    #[test]
    fn frame_to_screen_scales() {
        assert_eq!(frame_to_screen(500.0, 500.0, &FR), (1440, 900));
    }

    #[test]
    fn frame_to_screen_clamps() {
        assert_eq!(frame_to_screen(-5.0, 9999.0, &FR), (0, 1799));
    }

    #[test]
    fn round_trip() {
        let (x, y) = frame_to_screen(100.0, 50.0, &FR);
        assert_eq!(screen_to_frame(x, y, &FR), (100, 50));
    }

    #[test]
    fn offset_monitor() {
        assert_eq!(frame_to_screen(0.0, 0.0, &FrameGeom { left: -2880, ..FR }), (-2880, 0));
    }

    #[test]
    fn gemini_answers_land_on_target() {
        // Measured: gemini-4-live clicked these 0-1000 points for red dots at these 1280x720 frame pixels.
        let f = FrameGeom { left: 0, top: 0, width: 2560, height: 1440 };
        for ((px, py), (gx, gy)) in [((900, 200), (703, 278)), ((150, 600), (118, 833)), ((1200, 80), (938, 111))] {
            let (sx, sy) = frame_to_screen(f64::from(gx), f64::from(gy), &f);
            assert!((sx - px * 2).abs() <= 4 && (sy - py * 2).abs() <= 4, "{px},{py} -> {sx},{sy}");
        }
    }

    #[test]
    fn coordinates_clamp_to_the_screen() {
        let f = FrameGeom { left: 0, top: 0, width: 3840, height: 2400 };
        assert_eq!(frame_to_screen(0.0, 0.0, &f), (0, 0));
        assert_eq!(frame_to_screen(1000.0, 1000.0, &f), (3839, 2399));
        assert_eq!(frame_to_screen(-5.0, 2000.0, &f), (0, 2399));
        assert_eq!(frame_to_screen(500.0, 500.0, &f), (1920, 1200));
    }
}
