//! Where the words and marks of a session are shown: by the Windows app when it draws them, else by the native overlay.

use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

use crate::support::lock;
use crate::tools::desk::Desk;
use crate::tools::{Mark, Presenter};

const MAX_TEXT: usize = 2000;
const MAX_POINTS: usize = 512;

type Sink = Arc<dyn Fn(Value) + Send + Sync>;

pub struct OverlayHost {
    desk: Arc<dyn Desk>,
    host_draws: bool,
    sink: Mutex<Option<Sink>>,
}

/// Whether the Windows app that started this worker draws the overlays.
pub fn host_overlay_enabled() -> bool {
    std::env::var("DESKSURF_HOST_OVERLAY").as_deref() == Ok("1")
}

fn clip_text(text: &str) -> String {
    match text.char_indices().nth(MAX_TEXT) {
        None => text.to_owned(),
        Some(_) => text.chars().take(MAX_TEXT - 1).chain(['\u{2026}']).collect(),
    }
}

fn clip_points(points: &[(i32, i32)]) -> Vec<(i32, i32)> {
    if points.len() <= MAX_POINTS {
        return points.to_vec();
    }
    let step = (points.len() - 1) as f64 / (MAX_POINTS - 1) as f64;
    (0..MAX_POINTS).map(|i| points[(i as f64 * step).round_ties_even() as usize]).collect()
}

impl OverlayHost {
    pub fn new(desk: Arc<dyn Desk>, host_draws: bool) -> Self {
        Self { desk, host_draws, sink: Mutex::default() }
    }

    pub fn host_draws(&self) -> bool {
        self.host_draws
    }

    /// Takes the overlay messages for the Windows app.
    pub fn set_sink(&self, sink: Option<Sink>) {
        *lock(&self.sink) = sink;
    }

    fn sink(&self) -> Option<Sink> {
        lock(&self.sink).clone().filter(|_| self.host_draws)
    }

    pub fn text(&self, text: &str, ms: u64, kind: &str) {
        if text.is_empty() {
            return;
        }
        let Some(sink) = self.sink() else { return self.desk.overlay_text(text, ms, kind) };
        let mut payload = json!({"action": "text", "text": clip_text(text), "ms": ms, "kind": kind});
        // The confirmation prompt has colours of its own.
        if ["reply", "notice", "system"].contains(&kind) {
            if let Some(luma) = self.desk.backdrop_luma() {
                payload["luma"] = luma.into();
            }
        }
        sink(payload);
    }

    pub fn mark(&self, mark: &Mark) -> Result<(), String> {
        let Some(sink) = self.sink() else { return self.desk.overlay_mark(mark) };
        let mut payload =
            json!({"action": "mark", "shape": mark.shape, "points": clip_points(&mark.points), "ms": mark.ms});
        if let Some(color) = &mark.color {
            payload["color"] = color.as_str().into();
        }
        if let Some(label) = mark.label.as_ref().filter(|label| !label.trim().is_empty()) {
            payload["label"] = clip_text(label).into();
            if let (None, Some(luma)) = (&mark.color, self.desk.backdrop_luma()) {
                payload["luma"] = luma.into();
            }
        }
        if let Some(anchor) = &mark.anchor {
            payload["anchor"] = anchor.as_str().into();
        }
        sink(payload);
        Ok(())
    }

    pub fn clear_marks(&self) {
        match self.sink() {
            Some(sink) => sink(json!({"action": "clear_marks"})),
            None => self.desk.overlay_clear_marks(),
        }
    }

    pub fn clear(&self) {
        match self.sink() {
            Some(sink) => sink(json!({"action": "clear"})),
            None => self.desk.overlay_clear(),
        }
    }
}

// The overlay tools draw through the same route.
impl Presenter for OverlayHost {
    fn text(&self, text: &str, ms: u64, kind: &str) -> Result<(), String> {
        Self::text(self, text, ms, kind);
        Ok(())
    }
    fn mark(&self, mark: &Mark) -> Result<(), String> {
        Self::mark(self, mark)
    }
    fn clear_marks(&self) -> Result<(), String> {
        Self::clear_marks(self);
        Ok(())
    }
    fn clear(&self) -> Result<(), String> {
        Self::clear(self);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::desk::fake::FakeDesk;

    fn host(desk: &Arc<FakeDesk>, host_draws: bool) -> (OverlayHost, Arc<Mutex<Vec<Value>>>) {
        let overlay = OverlayHost::new(desk.clone(), host_draws);
        let emitted: Arc<Mutex<Vec<Value>>> = Arc::default();
        let sink = emitted.clone();
        overlay.set_sink(Some(Arc::new(move |payload| lock(&sink).push(payload))));
        (overlay, emitted)
    }

    fn mark(shape: &str, points: Vec<(i32, i32)>, ms: u64) -> Mark {
        Mark { shape: shape.into(), points, ms, ..Mark::default() }
    }

    const QUESTION: &str = "Allow: delete?  Enter = yes, Esc = no";

    #[test]
    fn without_a_host_everything_goes_to_the_native_overlay() {
        let desk = Arc::new(FakeDesk::default());
        let (overlay, emitted) = host(&desk, false);
        overlay.text(QUESTION, 15000, "confirm");
        overlay.mark(&mark("circle", vec![(100, 200)], 2000)).unwrap();
        overlay.clear_marks();
        overlay.clear();
        assert_eq!(*lock(&desk.captions), [(QUESTION.into(), 15000, "confirm".into())]);
        assert_eq!(desk.calls(), ["overlay_mark circle [(100, 200)] 2000", "overlay_clear_marks", "overlay_clear"]);
        assert!(lock(&emitted).is_empty());
    }

    #[test]
    fn the_host_gets_text_marks_and_clears() {
        let desk = Arc::new(FakeDesk::default());
        *lock(&desk.luma) = Some(vec![200; 144]);
        let (overlay, emitted) = host(&desk, true);
        overlay.text("Hello desktop", 4000, "reply");
        overlay.text(QUESTION, 15000, "confirm");
        overlay.mark(&Mark { label: Some("Here".into()), ..mark("arrow", vec![(10, 20), (30, 40)], 8000) }).unwrap();
        overlay.mark(&Mark {
            color: Some("red".into()),
            label: Some("Red note".into()),
            anchor: Some("top-right".into()),
            ..mark("text", vec![(50, 60)], 3000)
        }).unwrap();
        overlay.clear_marks();
        overlay.clear();
        let luma = vec![200; 144];
        assert_eq!(*lock(&emitted), [
            json!({"action": "text", "text": "Hello desktop", "ms": 4000, "kind": "reply", "luma": luma}),
            json!({"action": "text", "text": QUESTION, "ms": 15000, "kind": "confirm"}),
            json!({"action": "mark", "shape": "arrow", "points": [[10, 20], [30, 40]], "ms": 8000, "label": "Here", "luma": luma}),
            json!({
                "action": "mark", "shape": "text", "points": [[50, 60]], "ms": 3000,
                "color": "red", "label": "Red note", "anchor": "top-right",
            }),
            json!({"action": "clear_marks"}),
            json!({"action": "clear"}),
        ]);
        assert!(desk.calls().is_empty() && lock(&desk.captions).is_empty());
    }

    #[test]
    fn oversized_text_and_points_are_clipped() {
        let desk = Arc::new(FakeDesk::default());
        let (overlay, emitted) = host(&desk, true);
        overlay.text(&"x".repeat(5000), 3000, "confirm");
        overlay.mark(&mark("freehand", (0..1000).map(|i| (i, i * 2)).collect(), 5000)).unwrap();
        let emitted = lock(&emitted);
        assert_eq!(emitted[0]["text"].as_str().unwrap().chars().count(), 2000);
        let points = emitted[1]["points"].as_array().unwrap();
        assert_eq!((points.len(), &points[0], &points[511]), (512, &json!([0, 0]), &json!([999, 1998])));
    }

    #[test]
    fn once_the_sink_is_gone_the_native_overlay_takes_over() {
        let desk = Arc::new(FakeDesk::default());
        let (overlay, emitted) = host(&desk, true);
        overlay.set_sink(None);
        overlay.clear();
        assert_eq!(desk.calls(), ["overlay_clear"]);
        assert!(lock(&emitted).is_empty());
    }
}
