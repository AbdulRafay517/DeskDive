use std::sync::{Arc, Mutex};

use super::*;

/// Records what was shown.
#[derive(Default)]
struct Drawn(Mutex<Vec<String>>);

impl Drawn {
    fn log(&self, call: String) -> Result<(), String> {
        self.0.lock().unwrap().push(call);
        Ok(())
    }
}

impl Presenter for Drawn {
    fn text(&self, text: &str, ms: u64, kind: &str) -> Result<(), String> {
        self.log(format!("text {text} {ms} {kind}"))
    }
    fn mark(&self, m: &Mark) -> Result<(), String> {
        self.log(format!("mark {} {:?} {} {:?} {:?} {:?}", m.shape, m.points, m.ms, m.color, m.label, m.anchor))
    }
    fn clear_marks(&self) -> Result<(), String> {
        self.log("clear_marks".into())
    }
    fn clear(&self) -> Result<(), String> {
        self.log("clear".into())
    }
}

/// Records every call. Fields hold what the desktop answers.
#[derive(Default)]
struct Fake {
    calls: Mutex<Vec<String>>,
    drawn: Arc<Drawn>,
    approves: bool,
    windows: Vec<Window>,
    obeys: Vec<isize>, // windows that come to the front, or close, when asked
    blocked: bool,
    on_click: Option<Box<dyn Fn() + Send + Sync>>,
    hits: Vec<Hit>,
    on_find: Option<Box<dyn Fn() + Send + Sync>>,
    window_opened: Option<String>,
    screens: Mutex<Vec<Frame>>, // what each capture returns in turn; the last one stays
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
    fn find_elements(&self, _name: &str, _limit: usize) -> Result<Vec<Hit>, String> {
        self.on_find.iter().for_each(|f| f());
        Ok(self.hits.clone())
    }
    fn capture_frame(&self) -> Result<Frame, String> {
        let mut screens = self.screens.lock().unwrap();
        if screens.len() > 1 { Ok(screens.remove(0)) } else { screens.first().cloned().ok_or("no frame".into()) }
    }
    fn await_screen(&self, sent_ms: f64, before: &Frame, still_ms: u32, timeout_ms: u32) -> Result<Frame, String> {
        self.log(format!("await {sent_ms} {} {still_ms} {timeout_ms}", before.seq));
        Ok(Frame::fake(b"opened", before.seq + 1, 0, (2560, 1440)))
    }
    fn now_ms(&self) -> f64 {
        5.0
    }
    fn launch_app(&self, app_id: &str) -> Result<isize, Fail> {
        if self.blocked {
            return Err(Fail::Blocked("user_active"));
        }
        self.log(format!("launch {app_id}"));
        Ok(1)
    }
    fn wait_for_new_window(&self, before: isize) -> Option<String> {
        assert_eq!(before, 1); // the window that was in front just before
        self.window_opened.clone()
    }
    fn presenter(&self) -> Arc<dyn Presenter> {
        self.drawn.clone()
    }
    fn await_decision(&self, _timeout_ms: u64) -> Result<bool, Fail> {
        Ok(self.approves)
    }
    fn run_powershell(&self, command: &str) -> Result<Value, ShellError> {
        self.log(format!("run_powershell {command}"));
        Ok(json!({"exit_code": 0, "output": "", "errors": ""}))
    }
}

fn frame() -> Frame {
    Frame::fake(b"frame", 1, 0, (2560, 1440))
}

impl Executor<Fake> {
    fn call(&self, name: &str, args: Value) -> Value {
        self.go(name, &args, Some(&frame()))
    }
    fn go(&self, name: &str, args: &Value, seen: Option<&Frame>) -> Value {
        self.run(name, args, seen, &self.begin(name))
    }
    fn drawn(&self) -> Vec<String> {
        self.native.drawn.0.lock().unwrap().clone()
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
    e.cancel(true); // an earlier interruption must not stop this one
    let interrupter = std::thread::spawn({
        let e = e.clone();
        move || {
            while !clicked.load(Ordering::Acquire) {
                std::thread::yield_now();
            }
            e.cancel(false);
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
    assert_eq!(e.go("click", &json!({"x": "12", "y": 5.0}), None), json!({"error": "no_frame"}));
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

fn hit(name: &str, role: &str, x: i32, y: i32) -> Hit {
    (name.into(), role.into(), x, y)
}

#[test]
fn click_named_uses_the_exact_accessibility_target() {
    let hits = vec![
        hit("Target settings", "Button", 150, 211), hit("Target", "Text", 182, 253), hit("Target", "Button", 173, 229),
    ];
    let e = with(Fake { hits, ..Fake::default() });
    let result = e.call("click_named", json!({"name": "target", "role": "Button"}));
    assert_eq!(result, json!({"ok": true, "clicked": "target"}));
    assert_eq!(e.calls(), ["click 173 229 left false"]);
}

#[test]
fn click_named_refuses_uncertain_targets() {
    let off_screen = vec![hit("Target settings", "Button", 100, 200), hit("Target", "Button", -1, 200)];
    let two = vec![hit("Target", "Button", 100, 200), hit("Target", "Button", 100, 250)];
    for (hits, error) in [(off_screen, "element_not_found"), (two, "element_ambiguous")] {
        let e = with(Fake { hits, ..Fake::default() });
        assert_eq!(e.call("click_named", json!({"name": "Target"})), json!({"error": error}));
        assert!(e.calls().is_empty());
    }
}

#[test]
fn named_click_needs_exactly_one_match() {
    let geom = FrameGeom { left: 0, top: 0, width: 100, height: 100 };
    let pick = |hits: &[Hit], role: &str| pick_target(hits, "Save", role, &geom);
    assert_eq!(pick(&[hit("Save", "Button", 5, 6)], ""), Ok((5, 6)));
    assert_eq!(pick(&[hit("SAVE ", "Button", 5, 6)], "button"), Ok((5, 6)));
    assert_eq!(pick(&[hit("Save", "Button", 5, 6), hit("Save", "Text", 5, 6)], ""), Ok((5, 6))); // one place, named twice
    assert_eq!(pick(&[hit("Save", "Button", 5, 6), hit("Save", "Button", 7, 6)], ""), Err("element_ambiguous"));
    assert_eq!(pick(&[hit("Save", "Button", 100, 6)], ""), Err("element_not_found"));
    assert_eq!(pick(&[hit("Save as", "Button", 5, 6)], ""), Err("element_not_found"));
    assert_eq!(with(Fake::default()).call("click_named", json!({"name": " "})), json!({"error": "element_not_found"}));
}

#[test]
fn only_a_cancel_meant_for_it_stops_a_named_click_during_lookup() {
    for (named_click, expected) in [
        (true, json!({"error": "blocked", "reason": "cancelled"})),
        (false, json!({"ok": true, "clicked": "Target"})), // the live model has only sent its next action
    ] {
        let shared: Arc<Mutex<Option<Arc<Executor<Fake>>>>> = Arc::default();
        let during = shared.clone();
        let on_find = Box::new(move || during.lock().unwrap().as_ref().unwrap().cancel(named_click));
        let e = Arc::new(with(Fake { hits: vec![hit("Target", "Button", 100, 200)], on_find: Some(on_find), ..Fake::default() }));
        *shared.lock().unwrap() = Some(e.clone());
        assert_eq!(e.call("click_named", json!({"name": "Target"})), expected);
    }
}

#[test]
fn find_element_maps_to_frame_and_drops_what_is_off_screen() {
    let hits = vec![hit("Send", "Button", 1280, 720), hit("Send", "Button", -5, 10), hit("Send", "Button", 2560, 10)];
    let e = with(Fake { hits, ..Fake::default() });
    assert_eq!(e.call("find_element", json!({"name": "Send"})),
        json!({"ok": true, "elements": [{"name": "Send", "role": "Button", "x": 500, "y": 500}]}));
    assert_eq!(e.go("find_element", &json!({"name": "Send"}), None), json!({"error": "no_frame"}));
}

fn screen(seq: u64, cells: usize) -> Frame {
    Frame::fake(b"screen", seq, cells, (2560, 1440))
}

fn showing(screens: Vec<Frame>) -> Executor<Fake> {
    with(Fake { screens: Mutex::new(screens), ..Fake::default() })
}

#[test]
fn wait_returns_once_the_screen_changes() {
    let e = showing(vec![screen(1, 0), screen(2, 7)]);
    assert_eq!(e.call("wait", json!({})), json!({"screen_changed": true}));
    assert!(lock(&e.wait_baseline).is_none());
}

#[test]
fn wait_times_out_on_a_screen_that_only_flickers() {
    let e = showing(vec![screen(2, 6)]); // a spinner or a caret
    let result = e.call("wait", json!({"seconds": 0.1})); // at least half a second
    assert_eq!(result["screen_changed"], false);
    assert!(result["next"].as_str().unwrap().contains("wait again"));
}

#[test]
fn wait_sees_change_that_happened_between_waits_unless_something_else_ran() {
    let e = showing(vec![screen(1, 0)]);
    let short = json!({"seconds": 0.5});
    assert_eq!(e.go("wait", &short, Some(&screen(1, 0)))["screen_changed"], false);
    *e.native.screens.lock().unwrap() = vec![screen(2, 40)];
    assert_eq!(e.go("wait", &short, Some(&screen(2, 40))), json!({"screen_changed": true}));

    let e = showing(vec![screen(1, 0)]);
    e.go("wait", &short, Some(&screen(1, 0)));
    e.call("look", json!({}));
    *e.native.screens.lock().unwrap() = vec![screen(2, 40)];
    assert_eq!(e.go("wait", &short, Some(&screen(2, 40)))["screen_changed"], false);
}

#[test]
fn wait_ends_when_a_newer_call_replaces_it() {
    let e = Arc::new(showing(vec![screen(1, 0)]));
    let started = Instant::now();
    let waiting = std::thread::spawn({
        let e = e.clone();
        move || e.call("wait", json!({"seconds": 5}))
    });
    while lock(&e.wait_baseline).is_none() {
        std::thread::yield_now();
    }
    e.cancel(false);
    assert_eq!(waiting.join().unwrap(), json!({"screen_changed": false, "interrupted": "replaced by a newer action"}));
    assert!(started.elapsed() < Duration::from_secs(1));
}

#[test]
fn a_cancel_that_comes_before_the_call_has_its_thread_is_not_missed() {
    let e = showing(vec![screen(1, 0)]);
    let (wait, clicks) = (e.begin("wait"), e.begin("click_all"));
    let named = e.begin("click_named");
    e.cancel(true);
    let started = Instant::now();
    assert!(e.run("wait", &json!({"seconds": 5}), Some(&frame()), &wait)["interrupted"].is_string());
    assert!(started.elapsed() < Duration::from_secs(1));
    let points = json!({"points": [1, 1, 2, 2]});
    assert_eq!(e.run("click_all", &points, Some(&frame()), &clicks), json!({"error": "interrupted", "clicked": 1}));
    assert_eq!(e.run("click_named", &json!({"name": "x"}), Some(&frame()), &named),
        json!({"error": "blocked", "reason": "cancelled"}));
}

#[test]
fn an_abandoned_call_takes_no_further_step() {
    let e = showing(vec![screen(1, 0)]);
    lock(&e.config).raycast_hotkey = Some("win+alt+space".into());
    let run = |name: &str, args: Value| {
        let ticket = e.begin(name);
        ticket.abandon();
        e.run(name, &args, Some(&frame()), &ticket)
    };
    assert_eq!(run("raycast", json!({"query": "calculator", "run": true}))["error"], "blocked");
    assert_eq!(run("click_all", json!({"points": [1, 1, 2, 2]}))["clicked"], 1);
    assert_eq!(run("click_named", json!({"name": "x"}))["error"], "blocked");
    assert!(run("wait", json!({"seconds": 5}))["interrupted"].is_string());
    let pasted = e.calls().iter().any(|call| call.starts_with("paste_text"));
    assert!(!pasted && e.calls().iter().filter(|call| call.starts_with("click")).count() == 1);
}

#[test]
fn wait_limits() {
    assert_eq!(wait_limit(None), Duration::from_secs(4));
    assert_eq!(wait_limit(Some(0.1)), Duration::from_millis(500));
    assert_eq!(wait_limit(Some(99.0)), Duration::from_secs(10));
}

#[test]
fn raycast_opens_types_and_runs_as_the_screen_allows() {
    let e = showing(vec![screen(1, 0)]);
    assert_eq!(e.call("raycast", json!({"query": "x"})),
        json!({"error": "unavailable", "detail": "Raycast is not installed"}));
    lock(&e.config).raycast_hotkey = Some("win+alt+space".into());
    assert_eq!(e.call("raycast", json!({"query": "calculator", "run": true})), json!({"ok": true}));
    // The results get longer to hold still than the window: Enter on a half-filled list would run the wrong one.
    assert_eq!(e.calls(), [
        "press_keys win+alt+space", "await 5 1 200 350", "paste_text calculator true", "await 5 2 500 750", "press_keys enter",
    ]);

    let e = showing(vec![screen(1, 0)]);
    lock(&e.config).raycast_hotkey = Some("win+alt+space".into());
    e.call("raycast", json!({"query": "calculator"}));
    assert_eq!(e.calls().last().unwrap(), "paste_text calculator true"); // the results are left open to look at
}

#[test]
fn powershell_is_unavailable_when_disabled() {
    let e = with(Fake::default());
    assert_eq!(e.call("run_powershell", json!({"command": "Get-Date"}))["exit_code"], 0);
    lock(&e.config).powershell = false;
    assert_eq!(e.call("run_powershell", json!({"command": "Get-Date"})),
        json!({"error": "unavailable", "detail": "PowerShell is off because DeskSurf is running as administrator"}));
    assert_eq!(e.calls(), ["run_powershell Get-Date"]);
}

fn with_apps(fake: Fake) -> Executor<Fake> {
    let e = with(fake);
    let app = |name: &str, app_id: &str| StartApp { name: name.into(), app_id: app_id.into() };
    *lock(&e.apps) = vec![app("Visual Studio Code", "vsc"), app("Code Writer", "cw"), app("Notepad", "np")];
    e
}

#[test]
fn launch_reports_the_window_that_came_to_the_front() {
    let e = with_apps(Fake { window_opened: Some("Untitled - Notepad".into()), ..Fake::default() });
    assert_eq!(e.call("launch_app", json!({"name": "Notepad", "next_step": "type"})),
        json!({"ok": true, "launched": "Notepad", "window_in_front": "Untitled - Notepad"}));
    assert_eq!(e.calls(), ["launch np"]);
    let e = with_apps(Fake::default());
    assert_eq!(e.call("launch_app", json!({"name": "Notepad"})),
        json!({"ok": true, "launched": "Notepad", "window_in_front": null, "next": "No new window is in front yet."}));
}

#[test]
fn launch_reports_when_the_user_is_in_control() {
    let e = with_apps(Fake { blocked: true, ..Fake::default() });
    assert_eq!(e.call("launch_app", json!({"name": "Notepad"})), json!({"error": "blocked", "reason": "user_active"}));
}

#[test]
fn an_app_that_is_unclear_or_unknown_is_not_launched() {
    let e = with_apps(Fake::default());
    assert_eq!(e.call("launch_app", json!({"name": "code"})),
        json!({"error": "ambiguous", "candidates": ["Visual Studio Code", "Code Writer"]}));
    assert_eq!(e.call("launch_app", json!({"name": "zzzz-nope"})), json!({"error": "not_found"}));
    assert_eq!(e.call("launch_app", json!({"name": "  "})), json!({"error": "not_found"}));
    assert!(e.calls().is_empty());
}

#[test]
fn confirmation_shows_waits_and_clears() {
    for approves in [false, true] {
        let e = with(Fake { approves, ..Fake::default() });
        assert_eq!(e.call("request_confirmation", json!({"action": "send"})), json!({"approved": approves}));
        assert_eq!(e.drawn(), ["clear_marks", "text Allow: send?  Enter = yes, Esc = no 15000 confirm", "clear"]);
    }
}

#[test]
fn show_text_takes_a_position_and_a_color() {
    let e = with(Fake::default());
    let args = json!({"text": "Click here", "seconds": 3, "x": 500, "y": 250, "color": "red"});
    assert_eq!(e.call("show_text", args), json!({"ok": true}));
    e.call("show_text", json!({"text": "Top notice", "position": "top-right"}));
    assert_eq!(e.drawn(), [
        r#"mark text [(1280, 360)] 3000 Some("red") Some("Click here") None"#,
        r#"mark text [] 4000 None Some("Top notice") Some("top-right")"#,
    ]);
}

#[test]
fn annotate_maps_every_point_to_screen() {
    let e = with(Fake::default());
    let args = json!({"shape": "Steps", "x": 0, "y": 0, "x2": 500, "y2": 500, "points": [1000, 1000, 7], "label": "do these"});
    assert_eq!(e.call("annotate", args), json!({"ok": true}));
    e.call("point_at", json!({"x": 500, "y": 500}));
    assert_eq!(e.drawn(), [
        r#"mark steps [(0, 0), (1280, 720), (2559, 1439)] 8000 None Some("do these") None"#,
        "mark circle [(1280, 720)] 2000 None None None",
    ]);
}

#[test]
fn an_unknown_shape_lists_the_shapes() {
    let e = with(Fake::default());
    let result = e.call("annotate", json!({"shape": "star", "x": 1, "y": 1}));
    assert_eq!(result["error"], "unknown_shape");
    assert!(result["shapes"].as_array().unwrap().contains(&json!("freehand")) && e.drawn().is_empty());
    assert!(SHAPES.is_sorted());
}

#[test]
fn actions_wipe_marks_but_drawing_and_looking_do_not() {
    let e = showing(vec![screen(2, 40)]);
    e.call("annotate", json!({"shape": "circle", "x": 500, "y": 500}));
    e.call("look", json!({}));
    e.call("wait", json!({}));
    assert_eq!(e.drawn().len(), 1);
    e.call("click", json!({"x": 500, "y": 500}));
    assert_eq!(e.drawn()[1..], ["clear_marks"]);
}
