//! The native modules on a real desktop: they move the mouse, type and open small windows. Run them with
//! `cargo test --release --test desktop_smoke -- --ignored --test-threads=1` and leave the PC alone meanwhile.

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{channel, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use desksurf_native::tools::desk::{Desk, RealDesk};
use desksurf_native::tools::Mark;
use serde_json::{json, Value};

/// Windows of another process. It answers every line it reads, and reports clicks and typed text as they happen.
const WINDOWS: &str = r#"
Add-Type -AssemblyName System.Windows.Forms, System.Drawing
Add-Type -Name Dpi -Namespace W -MemberDefinition '[DllImport("user32.dll")] public static extern bool SetProcessDPIAware();'
[void][W.Dpi]::SetProcessDPIAware()
$forms = @{}
function say($text) { [Console]::Out.WriteLine($text); [Console]::Out.Flush() }
$reader = New-Object System.IO.StreamReader([Console]::OpenStandardInput()) # [Console]::In blocks even when asked not to
$pending = $reader.ReadLineAsync()
say 'ready'
while ($true) {
    [System.Windows.Forms.Application]::DoEvents()
    if (-not $pending.IsCompleted) { Start-Sleep -Milliseconds 5; continue }
    $line = $pending.Result
    if ($null -eq $line) { break }
    $pending = $reader.ReadLineAsync()
    $verb, $name, $rest = $line -split '\|', 3
    switch ($verb) {
        'open' {
            $x, $y, $w, $h = $rest -split ','
            $form = New-Object System.Windows.Forms.Form
            $form.Text = $name; $form.TopMost = $true; $form.StartPosition = 'Manual'
            $form.Location = New-Object System.Drawing.Point([int]$x, [int]$y)
            $form.ClientSize = New-Object System.Drawing.Size([int]$w, [int]$h)
            $form.Add_MouseDown({ $p = [System.Windows.Forms.Cursor]::Position; say "click $($p.X) $($p.Y)" })
            $forms[$name] = $form; $form.Show(); $form.Activate()
        }
        'paint' { $forms[$name].BackColor = [System.Drawing.Color]::FromName($rest) }
        'refuse' { $forms[$name].Add_FormClosing({ $_.Cancel = $true }) }
        'field' {
            $box = New-Object System.Windows.Forms.TextBox
            $box.Text = $rest; $box.Dock = 'Fill'; $box.Add_TextChanged({ say "text $($this.Text)" })
            $forms[$name].Controls.Add($box); $forms[$name].Activate(); [void]$box.Focus()
        }
        'button' {
            $button = New-Object System.Windows.Forms.Button
            $button.Text = $rest; $button.Dock = 'Fill'; $forms[$name].Controls.Add($button)
        }
        'freeze' { say 'ok'; Start-Sleep -Milliseconds ([int]$rest); continue }
    }
    [System.Windows.Forms.Application]::DoEvents()
    say 'ok'
}
"#;

struct Windows {
    process: Child,
    input: ChildStdin,
    lines: Receiver<String>,
}

impl Windows {
    fn start() -> Self {
        let mut process = Command::new("powershell")
            .args(["-NoProfile", "-STA", "-Command", WINDOWS])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let output = BufReader::new(process.stdout.take().unwrap());
        let (sender, lines) = channel();
        thread::spawn(move || output.lines().map_while(Result::ok).try_for_each(|line| sender.send(line)));
        let windows = Self { input: process.stdin.take().unwrap(), process, lines };
        windows.expect("ready");
        windows
    }

    /// The next line that starts like this. Others are passed over.
    fn expect(&self, start: &str) -> String {
        loop {
            let line = self.lines.recv_timeout(Duration::from_secs(20)).unwrap_or_else(|_| panic!("no {start:?}"));
            if line.starts_with(start) {
                return line;
            }
        }
    }

    fn order(&mut self, order: &str) {
        writeln!(self.input, "{order}").unwrap();
        self.expect("ok");
    }
}

impl Drop for Windows {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

fn desk() -> RealDesk {
    RealDesk.start().unwrap();
    RealDesk.set_agent_control(true); // also forgets earlier input of the user
    RealDesk
}

fn run(name: &str, args: Value) -> Value {
    let frame = RealDesk.capture_frame().unwrap();
    RealDesk.run_tool(name, &args, Some(&frame), &RealDesk.begin_tool(name))
}

fn window_id(title: &str) -> Option<i64> {
    let windows = run("list_windows", json!({}));
    windows["windows"].as_array().unwrap().iter().find(|w| w["title"] == title).map(|w| w["id"].as_i64().unwrap())
}

/// A colour that stands out from what the desktop shows: changes are measured in brightness.
fn contrast(desk: &RealDesk) -> [&'static str; 2] {
    let grid = desk.backdrop_luma().unwrap();
    let centre = u32::from(grid[4 * 16 + 4]);
    if centre < 128 { ["White", "Black"] } else { ["Black", "White"] }
}

#[test]
#[ignore = "needs a real desktop"]
fn the_native_stack_starts_stops_and_starts_again() {
    let desk = desk();
    desk.start().unwrap();
    desk.stop().unwrap();
    desk.stop().unwrap();
    desk.start().unwrap();
    assert_eq!(&desk.capture_frame().unwrap().jpeg()[..2], b"\xff\xd8");
    desk.stop().unwrap();
}

#[test]
#[ignore = "needs a real desktop"]
fn frames_are_small_timestamped_comparable_and_quick() {
    let desk = desk();
    let frame = desk.capture_frame().unwrap();
    // Frames shrink to a 1280 px long edge; smaller screens are captured at their own size.
    assert_eq!(frame.width.max(frame.height), frame.screen_width.max(frame.screen_height).min(1280));
    assert!(frame.jpeg().len() < 200_000 && frame.composed_ms > 0.0 && frame.composed_ms <= desk.now_ms());
    assert_eq!(frame.changed_cells(&frame), 0);
    let started = Instant::now();
    for _ in 0..10 {
        desk.capture_frame().unwrap();
    }
    assert!(started.elapsed() / 10 < Duration::from_millis(30));
}

#[test]
#[ignore = "needs a real desktop"]
fn the_overlay_is_left_out_of_captures() {
    let desk = desk();
    let before = desk.capture_frame().unwrap();
    let points = vec![(200, 200), (before.screen_width as i32 - 200, before.screen_height as i32 - 200)];
    let mark = Mark { shape: "spotlight".into(), points, ms: 3000, ..Mark::default() }; // dims nearly everything
    desk.overlay_mark(&mark).unwrap();
    thread::sleep(Duration::from_millis(600));
    let during = desk.capture_frame().unwrap();
    desk.overlay_clear();
    assert!(during.changed_cells(&before) < 64 * 36 / 4, "{}", during.changed_cells(&before));
}

#[test]
#[ignore = "needs a real desktop"]
fn waiting_for_a_still_screen_is_bounded_also_when_capture_has_to_restart() {
    let desk = desk();
    let base = desk.capture_frame().unwrap();
    let started = Instant::now();
    let (frame, changed) = desk.await_screen(desk.now_ms(), &base, 200, 300, 0).unwrap();
    assert!(started.elapsed() < Duration::from_millis(1000));
    assert!(frame.seq >= base.seq && changed == (frame.changed_cells(&base) > 6));
    desk.stop().unwrap();
    let started = Instant::now();
    match desk.await_screen(desk.now_ms(), &base, 200, 300, 0) {
        Ok((frame, _)) => assert!(frame.seq > base.seq && frame.geometry != base.geometry),
        // A slow restart may not have a frame yet, and must say so in time.
        Err(error) => assert!(error.contains("no frame received"), "{error}"),
    }
    assert!(started.elapsed() < Duration::from_millis(1800)); // up to a second to start the capture itself
}

#[test]
#[ignore = "needs a real desktop"]
fn a_change_is_seen_also_when_it_comes_late() {
    let desk = desk();
    let mut windows = Windows::start();
    let [paint, other] = contrast(&desk);
    windows.order("open|DeskSurf change test|200,200,700,700");
    windows.order(&format!("paint|DeskSurf change test|{other}"));
    thread::sleep(Duration::from_millis(500));
    for (delay, timeout_ms, patience_ms) in [(0, 3000, 0), (800, 200, 4000)] {
        let before = desk.capture_frame().unwrap();
        let sent = desk.now_ms();
        let started = Instant::now();
        let colour = if delay == 0 { paint } else { other };
        thread::scope(|scope| {
            let waiting = scope.spawn(|| RealDesk.await_screen(sent, &before, 200, timeout_ms, patience_ms).unwrap());
            thread::sleep(Duration::from_millis(delay));
            windows.order(&format!("paint|DeskSurf change test|{colour}"));
            let (after, changed) = waiting.join().unwrap();
            assert!(changed && after.composed_ms > sent);
        });
        assert!(started.elapsed() < Duration::from_secs(3)); // the reaction ends the wait, not the end of its time
    }
}

#[test]
#[ignore = "needs a real desktop"]
fn a_click_lands_where_the_model_points() {
    let desk = desk();
    let mut windows = Windows::start();
    let frame = desk.capture_frame().unwrap();
    let (x, y) = (frame.screen_width as i32 / 2, frame.screen_height as i32 / 2);
    windows.order(&format!("open|DeskSurf click test|{},{},400,300", x - 200, y - 150));
    assert_eq!(run("click", json!({"x": 500, "y": 500})), json!({"ok": true}));
    let clicked = windows.expect("click");
    let at: Vec<i32> = clicked.split(' ').skip(1).map(|n| n.parse().unwrap()).collect();
    assert!((at[0] - x).abs() <= 2 && (at[1] - y).abs() <= 2, "{clicked} instead of {x} {y}");
}

#[test]
#[ignore = "needs a real desktop"]
fn replacing_text_leaves_only_the_new_text_also_in_a_slow_app() {
    let _desk = desk();
    let mut windows = Windows::start();
    for (name, frozen_ms) in [("DeskSurf paste test 1", 0), ("DeskSurf paste test 2", 900)] {
        windows.order(&format!("open|{name}|400,300,300,80"));
        windows.order(&format!("field|{name}|old text"));
        // Never paste anywhere else: the keys go to whatever is in front.
        let focused = run("focus_window", json!({"id": window_id(name)}));
        assert_eq!(focused["ok"], true, "{focused}");
        windows.order(&format!("freeze|{name}|{frozen_ms}"));
        assert_eq!(run("type_text", json!({"text": "new text", "replace": true})), json!({"ok": true}));
        windows.expect("text new text");
    }
}

#[test]
#[ignore = "needs a real desktop"]
fn closing_a_window_leaves_the_other_window_of_the_app_open() {
    let _desk = desk();
    let mut windows = Windows::start();
    let names = ["DeskSurf close test 1", "DeskSurf close test 2", "DeskSurf close test 3"];
    for name in names {
        windows.order(&format!("open|{name}|400,300,300,80"));
    }
    windows.order(&format!("refuse|{}|", names[2])); // like an app asking to save
    let close = |name: &str| run("close_window", json!({"id": window_id(name)}));
    assert_eq!(close(names[0]), json!({"ok": true, "closed": names[0]}));
    assert_eq!(close(names[2]), json!({"ok": true, "still_open": names[2]}));
    assert!(window_id(names[0]).is_none() && window_id(names[1]).is_some());
}

#[test]
#[ignore = "needs a real desktop"]
fn at_most_one_window_is_in_front() {
    let _desk = desk();
    let windows = run("list_windows", json!({}));
    assert!(windows["windows"].as_array().unwrap().iter().filter(|w| w["in_front"] == true).count() <= 1);
}

#[test]
#[ignore = "needs a real desktop"]
fn the_start_menu_is_read_and_an_unknown_app_is_not_found() {
    let desk = desk();
    assert!(!desk.load_start_apps().unwrap().is_empty());
    assert_eq!(run("launch_app", json!({"name": "zzzz-nope"})), json!({"error": "not_found"}));
    let helpers = desk.helpers();
    assert!(helpers.everything_cli.is_none_or(|path| path.ends_with("es.exe")));
}

#[test]
#[ignore = "needs a real desktop"]
fn a_wait_ends_when_it_is_cancelled() {
    let desk = desk();
    let started = Instant::now();
    let result = thread::scope(|scope| {
        let waiting = scope.spawn(|| run("wait", json!({"seconds": 5})));
        thread::sleep(Duration::from_millis(200));
        desk.cancel_tool(false);
        waiting.join().unwrap()
    });
    // A desktop that happens to move ends the wait before it can be cancelled.
    assert!(result.get("interrupted").is_some() || result == json!({"screen_changed": true}), "{result}");
    assert!(started.elapsed() < Duration::from_secs(1));
}

#[test]
#[ignore = "needs a real desktop"]
fn taking_control_back_stops_a_running_command() {
    let desk = desk();
    desk.warm_shell();
    thread::scope(|scope| {
        let running = scope.spawn(|| run("run_powershell", json!({"command": "Start-Sleep 20"})));
        thread::sleep(Duration::from_millis(500)); // long enough to have been sent; the test holds either way
        let started = Instant::now();
        desk.set_agent_control(false);
        desk.stop_shell();
        assert_eq!(running.join().unwrap(), json!({"error": "blocked", "reason": "user_control"}));
        assert!(started.elapsed() < Duration::from_secs(2));
    });
    desk.set_agent_control(true);
}

#[test]
#[ignore = "needs a microphone"]
fn the_microphone_delivers_sound_in_even_chunks() {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    runtime.block_on(async {
        let mut mic = desksurf_native::voice::audio::Mic::open().await.unwrap();
        let started = Instant::now();
        for _ in 0..25 {
            assert_eq!(mic.next().await.unwrap().len(), 1280);
        }
        // 25 chunks of 40 ms are a second of sound.
        assert!((0.7..1.5).contains(&started.elapsed().as_secs_f64()), "{:?}", started.elapsed());
    });
}

#[test]
#[ignore = "needs a real desktop"]
fn a_control_is_found_by_its_name() {
    let _desk = desk();
    let mut windows = Windows::start();
    windows.order("open|DeskSurf find test|400,300,300,80");
    windows.order("button|DeskSurf find test|Frobnicate");
    let found = run("find_element", json!({"name": "Frobnicate"}));
    let hits = found["elements"].as_array().unwrap();
    assert!(hits.iter().any(|hit| hit["role"].as_str().unwrap().contains("Button")), "{found}");
    let on_screen = |value: &Value| (0..=1000).contains(&value.as_i64().unwrap());
    assert!(hits.iter().all(|hit| on_screen(&hit["x"]) && on_screen(&hit["y"])));
}

/// From the order to change a window's colour until a frame that shows it is handed over.
/// Needs an idle GPU: one that another app keeps busy delays both the compositor and the readback.
#[test]
#[ignore = "needs a real desktop with an idle GPU"]
fn the_capture_lag_is_under_150_ms() {
    let desk = desk();
    let mut windows = Windows::start();
    windows.order("open|DeskSurf lag test|200,200,600,600");
    let mut lags: Vec<u128> = (0..11)
        .map(|flip| {
            thread::sleep(Duration::from_millis(600));
            let before = desk.capture_frame().unwrap();
            let (sent, started) = (desk.now_ms(), Instant::now());
            thread::scope(|scope| {
                let waiting = scope.spawn(|| RealDesk.await_screen(sent, &before, 0, 2000, 0).unwrap());
                windows.order(["paint|DeskSurf lag test|Black", "paint|DeskSurf lag test|White"][flip % 2]);
                assert!(waiting.join().unwrap().1, "the change never showed");
            });
            started.elapsed().as_millis()
        })
        .collect();
    lags.sort_unstable();
    println!("capture lag ms: {lags:?}");
    assert!(lags[5] < 150);
}

#[test]
#[ignore = "needs someone who moves the mouse or presses Esc twice within 5 seconds"]
fn input_of_the_user_is_noticed() {
    let desk = desk();
    let deadline = Instant::now() + Duration::from_secs(5);
    while desk.poll_event().is_none() {
        assert!(Instant::now() < deadline, "no event");
        thread::sleep(Duration::from_millis(50));
    }
}
