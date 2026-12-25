use std::sync::{Arc, Mutex};

use super::*;

/// Records every call. Fields hold what the desktop answers.
#[derive(Default)]
struct Fake {
    calls: Mutex<Vec<String>>,
    windows: Vec<Window>,
    obeys: Vec<isize>, // windows that come to the front, or close, when asked
    blocked: bool,
    on_click: Option<Box<dyn Fn() + Send + Sync>>,
}

impl Fake {
    fn log(&self, call: String) {
        self.calls.lock().unwrap().push(call);
    }
}

impl Native for Fake {
    fn click(&self, x: i32, y: i32, button: &str, double: bool) -> Result<(), Fail> {
        if self.blocked {
            return Err(Fail::Blocked("user_active"));
        }
        self.log(format!("click {x} {y} {button} {double}"));
        self.on_click.iter().for_each(|f| f());
        Ok(())
    }
    fn hover(&self, x: i32, y: i32) -> Result<(), Fail> {
        self.log(format!("hover {x} {y}"));
        Ok(())
    }
    fn scroll(&self, x: i32, y: i32, notches: i32) -> Result<(), Fail> {
        self.log(format!("scroll {x} {y} {notches}"));
        Ok(())
    }
    fn press_keys(&self, combo: &str) -> Result<(), Fail> {
        self.log(format!("press_keys {combo}"));
        Ok(())
    }
    fn paste_text(&self, text: &str, replace: bool) -> Result<(), Fail> {
        self.log(format!("paste_text {text} {replace}"));
        Ok(())
    }
    fn list_windows(&self) -> Result<Vec<Window>, String> {
        Ok(self.windows.clone())
    }
    fn focus_window(&self, id: isize) -> Result<bool, Fail> {
        self.log(format!("focus {id}"));
        Ok(self.obeys.contains(&id))
    }
    fn close_window(&self, id: isize) -> Result<bool, Fail> {
        self.log(format!("close {id}"));
        Ok(self.obeys.contains(&id))
    }
}

fn frame() -> Frame {
    Frame::fake(b"frame", 1, 0, (2560, 1440))
}

impl Executor<Fake> {
    fn call(&self, name: &str, args: Value) -> Value {
        self.run(name, &args, Some(&frame()))
    }
    fn calls(&self) -> Vec<String> {
        self.native.calls.lock().unwrap().clone()
    }
}

fn with(fake: Fake) -> Executor<Fake> {
    Executor::new(fake)
}

fn window(id: isize, app: &str, title: &str, minimized: bool, in_front: bool) -> Window {
    (id, app.into(), title.into(), minimized, in_front)
}

#[test]
fn click_converts_to_screen() {
    let e = with(Fake::default());
    assert_eq!(e.call("click", json!({"x": 500, "y": 500})), json!({"ok": true}));
    assert_eq!(e.calls(), ["click 1280 720 left false"]);
}

#[test]
fn hover_moves_to_the_same_point_as_click_without_clicking() {
    let e = with(Fake::default());
    assert_eq!(e.call("hover", json!({"x": 500, "y": 500})), json!({"ok": true}));
    assert_eq!(e.calls(), ["hover 1280 720"]);
}

#[test]
fn list_windows_result_shape_is_unchanged() {
    let e = with(Fake { windows: vec![window(7, "Notepad", "a.txt", false, true)], ..Fake::default() });
    // Compared as text: the model reads the fields in this order.
    assert_eq!(e.call("list_windows", json!({})).to_string(),
        r#"{"ok":true,"windows":[{"id":7,"app":"Notepad","title":"a.txt","minimized":false,"in_front":true}]}"#);
}

#[test]
fn two_windows_of_one_app_are_listed_and_the_minimized_one_can_be_focused() {
    let windows = vec![window(11, "brave", "First", false, true), window(22, "brave", "Second", true, false)];
    let e = with(Fake { windows, obeys: vec![22], ..Fake::default() });
    let listed = e.call("list_windows", json!({}));
    assert_eq!(listed["windows"][1],
        json!({"id": 22, "app": "brave", "title": "Second", "minimized": true, "in_front": false}));
    assert_eq!(e.call("focus_window", json!({"id": 22})), json!({"ok": true, "window_in_front": "Second"}));
    assert_eq!(e.call("focus_window", json!({"id": 11})), json!({"error": "not_in_front", "title": "First"}));
    assert_eq!(e.call("focus_window", json!({"id": 99})), json!({"error": "window_not_found"}));
    assert_eq!(e.calls(), ["focus 22", "focus 11"]);
}

#[test]
fn closing_a_window_names_that_window_and_says_when_it_stays_open() {
    let windows = vec![window(11, "Code", "First", false, true), window(22, "Code", "Second", true, false)];
    let e = with(Fake { windows, obeys: vec![22], ..Fake::default() });
    assert_eq!(e.call("close_window", json!({"id": 22})), json!({"ok": true, "closed": "Second"}));
    assert_eq!(e.call("close_window", json!({"id": 11})), json!({"ok": true, "still_open": "First"}));
    assert_eq!(e.call("close_window", json!({"id": 99})), json!({"error": "window_not_found"}));
    assert_eq!(e.calls(), ["close 22", "close 11"]);
}

#[test]
fn click_all_clicks_every_point_in_order() {
    let e = with(Fake::default());
    let result = e.call("click_all", json!({"points": [500, 500, 250, 0, 500, 500]}));
    assert_eq!(result, json!({"ok": true, "clicked": 3}));
    assert_eq!(e.calls(), ["click 1280 720 left false", "click 640 0 left false", "click 1280 720 left false"]);
}

#[test]
fn click_all_stops_as_soon_as_the_user_interrupts() {
    let clicked = Arc::new(AtomicBool::new(false));
    let seen = clicked.clone();
    let e = Arc::new(with(Fake { on_click: Some(Box::new(move || seen.store(true, Ordering::Release))), ..Fake::default() }));
    e.superseded.store(true, Ordering::Release); // left over from an earlier interruption: must not stop this one
    let interrupter = std::thread::spawn({
        let e = e.clone();
        move || {
            while !clicked.load(Ordering::Acquire) {
                std::thread::yield_now();
            }
            e.superseded.store(true, Ordering::Release);
        }
    });
    let result = e.call("click_all", json!({"points": [0, 0, 500, 500]}));
    interrupter.join().unwrap();
    assert_eq!(result, json!({"error": "interrupted", "clicked": 1}));
    assert_eq!(e.calls().len(), 1);
}

#[test]
fn click_all_rejects_points_that_are_not_pairs() {
    for points in [json!([]), json!([500]), json!([1, 2, 3]), json!("1,2")] {
        let e = with(Fake::default());
        assert_eq!(e.call("click_all", json!({"points": points})), json!({"error": "points_not_in_pairs"}));
        assert!(e.calls().is_empty());
    }
}

#[test]
fn blocked_is_reported() {
    let e = with(Fake { blocked: true, ..Fake::default() });
    assert_eq!(e.call("click", json!({"x": 1, "y": 1})), json!({"error": "blocked", "reason": "user_active"}));
}

#[test]
fn bad_arguments_run_nothing() {
    let e = with(Fake::default());
    assert_eq!(e.call("click", json!({"x": "left", "y": 5})),
        json!({"error": "bad_arguments", "detail": "x: expected a number"}));
    assert_eq!(e.call("click", json!({"y": 5}))["error"], "bad_arguments");
    assert_eq!(e.run("click", &json!({"x": "12", "y": 5.0}), None), json!({"error": "no_frame"}));
    assert_eq!(e.call("nope", json!({})), json!({"error": "unknown_tool"}));
    assert!(e.calls().is_empty());
}

#[test]
fn type_text_replaces_only_when_asked() {
    let e = with(Fake::default());
    assert_eq!(e.call("type_text", json!({"text": "Jat Abrar-ul-Haq", "replace": true})), json!({"ok": true}));
    e.call("type_text", json!({"text": "hello"}));
    assert_eq!(e.calls(), ["paste_text Jat Abrar-ul-Haq true", "paste_text hello false"]);
}

#[test]
fn look_touches_nothing() {
    let e = with(Fake::default());
    assert_eq!(e.call("look", json!({})), json!({"ok": true}));
    assert!(e.calls().is_empty());
}
