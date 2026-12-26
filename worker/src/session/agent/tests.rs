use std::collections::VecDeque;
use std::sync::atomic::Ordering::SeqCst;
use std::sync::{Arc, Mutex};

use tokio::time::sleep;

use super::*;
use crate::support::testing::local;
use crate::session::dispatch::testing::context;
use crate::support::{lock, LocalFuture};
use crate::tools::desk::fake::FakeDesk;

/// What a scripted model does, one after the other.
#[derive(Clone)]
enum Step {
    Say(&'static str),
    Call(Call),
    /// Goes on once this has been notified.
    Until(Rc<Notify>),
    Forever,
    Fail(ModelError),
}

#[derive(Debug, Clone, PartialEq)]
enum Event {
    Hear(Vec<String>, Vec<String>, Option<String>),
    Results(Vec<(String, Value, Option<String>)>),
}

/// A model that plays one script per request, and then only listens.
#[derive(Default)]
struct FakeBrain {
    scripts: RefCell<VecDeque<Vec<Step>>>,
    events: RefCell<Vec<Event>>,
    thinks: Cell<usize>,
}

fn text(jpeg: &[u8]) -> String {
    String::from_utf8_lossy(jpeg).into_owned()
}

impl Brain for FakeBrain {
    fn warm(&self) -> LocalFuture<'_, ()> {
        Box::pin(async {})
    }
    fn hear(&self, heard: &[Heard], notes: &[String], jpeg: Option<&[u8]>) {
        let texts = heard.iter().map(|heard| heard.text.clone().unwrap_or_default()).collect();
        self.events.borrow_mut().push(Event::Hear(texts, notes.to_vec(), jpeg.map(text)));
    }
    fn results(&self, outcomes: Vec<Outcome>) {
        let results = outcomes.into_iter().map(|o| (o.call.name, o.result, o.jpeg.as_deref().map(text))).collect();
        self.events.borrow_mut().push(Event::Results(results));
    }
    fn think<'a>(
        &'a self,
        on_text: &'a dyn Fn(&str),
        on_call: &'a dyn Fn(Call),
    ) -> LocalFuture<'a, Result<(), ModelError>> {
        self.thinks.set(self.thinks.get() + 1);
        let script = self.scripts.borrow_mut().pop_front().unwrap_or_default();
        Box::pin(async move {
            for step in script {
                match step {
                    Step::Say(text) => on_text(text),
                    Step::Call(call) => on_call(call),
                    Step::Until(notify) => notify.notified().await,
                    Step::Forever => std::future::pending().await,
                    Step::Fail(error) => return Err(error),
                }
            }
            Ok(())
        })
    }
    fn close(&self) -> LocalFuture<'_, ()> {
        Box::pin(async {})
    }
}

impl FakeBrain {
    fn results(&self) -> Vec<Vec<(String, Value, Option<String>)>> {
        let events = self.events.borrow();
        events.iter().filter_map(|event| match event {
            Event::Results(results) => Some(results.clone()),
            Event::Hear(..) => None,
        }).collect()
    }

    /// Everything the model was told in words.
    fn told(&self) -> Vec<String> {
        let events = self.events.borrow();
        events.iter().filter_map(|event| match event {
            Event::Hear(texts, notes, _) => Some(notes.iter().chain(texts).cloned().collect::<Vec<_>>()),
            Event::Results(_) => None,
        }).flatten().collect()
    }
}

fn call(id: &str, name: &str, args: Value) -> Call {
    Call { id: id.into(), name: name.into(), args }
}

fn click() -> Call {
    call("c1", "click", json!({"x": 1, "y": 1}))
}

fn enter() -> Call {
    call("c2", "press_keys", json!({"combo": "enter"}))
}

struct Fixture {
    agent: Rc<Agent>,
    brain: Rc<FakeBrain>,
    desk: Arc<FakeDesk>,
}

fn fixture(scripts: Vec<Vec<Step>>) -> Fixture {
    let desk = Arc::new(FakeDesk::default());
    let app_names = ["Notepad", "Visual Studio", "Visual Studio Code"].map(Into::into).to_vec();
    let ctx = Rc::new(ToolContext { app_names, ..context(&desk) });
    let brain = Rc::new(FakeBrain { scripts: RefCell::new(scripts.into()), ..FakeBrain::default() });
    Fixture { agent: Rc::new(Agent::new(brain.clone(), ctx)), brain, desk }
}

impl Fixture {
    /// Runs the agent while the user does what script says.
    async fn play(&self, script: impl Future<Output = ()>) {
        let playing = async {
            tokio::select! {
                biased;
                () = script => {}
                _ = self.agent.run() => panic!("the agent stopped"),
            }
        };
        timeout(Duration::from_secs(10), local(playing)).await.expect("the script ends");
    }

    /// Says something and waits until the agent has nothing left to do.
    async fn say_and_finish(&self, words: &str) {
        self.play(async {
            self.agent.heard(Heard::text(words));
            self.idle().await;
        }).await;
    }

    async fn idle(&self) {
        sleep(Duration::from_millis(20)).await;
        while self.agent.busy() || !self.agent.inbox.borrow().is_empty() {
            sleep(Duration::from_millis(5)).await;
        }
    }

    async fn act(&self, calls: Vec<Call>) -> Vec<Outcome> {
        let (sender, queue) = mpsc::unbounded_channel();
        for call in calls {
            sender.send(call).unwrap();
        }
        drop(sender);
        self.agent.act(queue).await.unwrap()
    }

    fn see(&self, jpeg: &[u8]) {
        *self.agent.seen.borrow_mut() = Some(Frame::fake(jpeg, 0, 0, (1280, 720)));
    }

    fn answer(&self, answer: impl Fn(&str, &Value) -> Value + Send + 'static) {
        *lock(&self.desk.on_tool) = Some(Box::new(answer));
    }
}

use std::future::Future;

fn ran(name: &str, jpeg: Option<&str>) -> (String, Value, Option<String>) {
    (name.into(), json!({"ok": true}), jpeg.map(Into::into))
}

fn hear(text: &str, jpeg: Option<&str>) -> Event {
    Event::Hear(vec![text.into()], vec![], jpeg.map(Into::into))
}

#[test]
fn captions_stay_up_longer_the_more_they_say() {
    assert_eq!((caption_ms(""), caption_ms("0123456789"), caption_ms(&"x".repeat(500))), (4000, 4500, 15000));
}

#[test]
fn stop_and_correction_phrases() {
    for stop in ["Stop.", "stop it now", "Never mind", "nevermind", "Hold on, please!", "That's enough.", "cancel that"] {
        assert!(STOP.is_match(stop), "{stop}");
    }
    for other in ["Stop the music.", "don't stop", "Pause.", ""] {
        assert!(!STOP.is_match(other), "{other}");
    }
    for correction in ["No, open Brave", "wait, not there", "Actually don't", "Not that one", "stop the music"] {
        assert!(CORRECTION.is_match(correction), "{correction}");
    }
    for other in ["Now open Brave", "Notepad", "and type hello", "waiting"] {
        assert!(!CORRECTION.is_match(other), "{other}");
    }
}

#[tokio::test]
async fn the_agent_keeps_working_while_the_user_adds_speech() {
    let f = fixture(vec![vec![Step::Call(call("c1", "launch_app", json!({"name": "Notepad"})))]]);
    let (entered, in_tool) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let released = Mutex::new(released);
    f.answer(move |_, _| {
        entered.send(()).unwrap();
        lock(&released).recv().unwrap();
        json!({"ok": true})
    });
    f.play(async {
        f.agent.heard(Heard::text("open notepad"));
        while in_tool.try_recv().is_err() {
            sleep(Duration::from_millis(1)).await;
        }
        // The user speaks while the tool is running; it must NOT cancel or lose the tool result.
        f.agent.heard(Heard::text("and type hello"));
        release.send(()).unwrap();
        f.idle().await;
    }).await;
    assert_eq!(f.desk.tool_names(), ["launch_app"]);
    assert_eq!(*f.brain.events.borrow(), [
        hear("open notepad", Some("after")),
        Event::Results(vec![ran("launch_app", Some("after"))]),
        hear("[said while you were working] and type hello", None),
    ]);
}

#[tokio::test]
async fn a_correction_cancels_the_request_in_flight() {
    let f = fixture(vec![vec![Step::Forever]]);
    f.play(async {
        f.agent.heard(Heard::text("open chrome"));
        while f.brain.thinks.get() == 0 {
            sleep(Duration::from_millis(1)).await;
        }
        f.agent.heard(Heard::text("no, open brave"));
        f.idle().await;
    }).await;
    assert_eq!(f.brain.told(), ["open chrome", "no, open brave"]);
    assert_eq!(f.brain.thinks.get(), 2);
}

#[tokio::test]
async fn stop_halts_without_another_request() {
    let f = fixture(vec![vec![Step::Call(call("c1", "wait", json!({})))]]);
    f.play(async {
        f.agent.heard(Heard::text("wait there"));
        while f.desk.tool_names().is_empty() {
            sleep(Duration::from_millis(1)).await;
        }
        f.agent.heard(Heard::text("stop"));
        f.idle().await;
    }).await;
    assert_eq!(f.brain.thinks.get(), 1);
    // The tool result was still recorded so the provider's history stays valid.
    let events = f.brain.events.borrow();
    assert!(matches!(events[..], [Event::Hear(..), Event::Results(_), Event::Hear(..)]));
    assert_eq!(f.desk.shown(), ["Stopped."]);
    assert_eq!(*lock(&f.desk.cancelled_tools), [true]);
    assert_eq!(f.desk.calls(), ["cancel_decision", "overlay_clear"]);
}

#[tokio::test]
async fn a_pause_while_idle_reaches_the_model() {
    let f = fixture(vec![]);
    f.say_and_finish("Pause.").await;
    assert_eq!(f.brain.told(), ["Pause."]);
}

#[tokio::test]
async fn new_speech_ends_a_wait_but_not_the_task() {
    let f = fixture(vec![vec![Step::Call(call("c1", "wait", json!({})))]]);
    f.play(async {
        f.agent.heard(Heard::text("go"));
        while f.desk.tool_names().is_empty() {
            sleep(Duration::from_millis(1)).await;
        }
        f.agent.heard(Heard::text("and hurry"));
        f.idle().await;
    }).await;
    assert_eq!(*lock(&f.desk.cancelled_tools), [false]);
    assert_eq!(f.brain.told(), ["go", "[said while you were working] and hurry"]);
}

#[tokio::test]
async fn a_batch_gets_one_screenshot_and_stops_on_an_error() {
    let typing = call("c2", "type_text", json!({"text": "hi"}));
    let f = fixture(vec![vec![Step::Call(click()), Step::Call(typing), Step::Call(enter())]]);
    f.answer(|name, _| if name == "type_text" { json!({"error": "blocked"}) } else { json!({"ok": true}) });
    f.say_and_finish("search hi").await;
    assert_eq!(f.desk.tool_names(), ["click", "type_text"]);
    assert_eq!(f.brain.results(), [vec![
        ran("click", None),
        ("type_text".into(), json!({"error": "blocked"}), Some("after".into())),
        ("press_keys".into(), json!({"error": "skipped", "reason": "earlier tool type_text failed"}), None),
    ]]);
}

#[tokio::test]
async fn a_declined_confirmation_skips_what_follows() {
    let ask = call("c1", "request_confirmation", json!({"action": "send"}));
    let f = fixture(vec![]);
    f.answer(|_, _| json!({"approved": false}));
    let outcomes = f.act(vec![ask, enter()]).await;
    assert_eq!(outcomes[1].result, json!({"error": "skipped", "reason": "confirmation declined"}));
}

#[tokio::test]
async fn only_the_reply_is_shown_as_a_caption() {
    let f = fixture(vec![vec![Step::Call(click())], vec![Step::Say("  "), Step::Say("Clicked. ")]]);
    f.say_and_finish("click it").await;
    assert_eq!(*lock(&f.desk.captions), [("Clicked.".into(), caption_ms("Clicked."), "reply".into())]);
}

#[tokio::test]
async fn actions_start_while_the_reply_is_still_arriving() {
    let clicked = Rc::new(Notify::new());
    let f = fixture(vec![vec![Step::Call(click()), Step::Until(clicked.clone()), Step::Call(enter())]]);
    f.play(async {
        f.agent.heard(Heard::text("go"));
        while f.desk.tool_names().is_empty() {
            sleep(Duration::from_millis(1)).await; // the reply goes on only once the click has run
        }
        clicked.notify_one();
        f.idle().await;
    }).await;
    assert_eq!(f.desk.tool_names(), ["click", "press_keys"]);
}

#[tokio::test]
async fn stop_mid_reply_keeps_the_calls_that_ran() {
    let f = fixture(vec![vec![Step::Call(click()), Step::Forever]]);
    f.play(async {
        f.agent.heard(Heard::text("go"));
        while f.desk.tool_names().is_empty() {
            sleep(Duration::from_millis(1)).await;
        }
        f.agent.heard(Heard::text("stop"));
        f.idle().await;
    }).await;
    assert_eq!(f.desk.tool_names(), ["click"]);
    assert_eq!(f.brain.results(), [vec![ran("click", Some("after"))]]);
}

#[tokio::test]
async fn stop_during_the_screenshot_before_an_action_prevents_it() {
    let f = fixture(vec![vec![Step::Call(click())]]);
    let captures = Arc::new(Mutex::new(0));
    let (reached, capturing) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel::<()>();
    *lock(&f.desk.on_capture) = Some(Box::new(move || {
        *lock(&captures) += 1;
        if *lock(&captures) == 2 { // the screenshot just before the click, not the one sent with the request
            reached.send(()).unwrap();
            released.recv().unwrap();
        }
    }));
    f.play(async {
        f.agent.heard(Heard::text("go"));
        while capturing.try_recv().is_err() {
            sleep(Duration::from_millis(1)).await;
        }
        f.agent.heard(Heard::text("stop"));
        release.send(()).unwrap();
        f.idle().await;
    }).await;
    assert!(f.desk.tool_names().is_empty());
    assert_eq!(f.brain.results()[0][0].1["reason"], "stopped by user");
}

#[tokio::test]
async fn the_task_goes_on_when_the_request_fails_after_a_call() {
    let failure = ModelError { message: "dropped".into(), ..ModelError::default() };
    let f = fixture(vec![vec![Step::Call(click()), Step::Fail(failure)]]);
    f.say_and_finish("go").await;
    assert_eq!((f.desk.tool_names().len(), f.brain.thinks.get()), (1, 2));
    assert!(f.desk.shown().is_empty());
}

#[tokio::test]
async fn a_failed_request_is_announced() {
    for (status_code, quota, notice) in [
        (Some(429), Some("PerDay, limit 20"), "Model quota exhausted: PerDay, limit 20."),
        (Some(429), None, "Model quota exhausted. Check your plan's rate limits."),
        (None, None, "Model request failed. Speak again to continue."),
    ] {
        let f = fixture(vec![vec![Step::Fail(ModelError { status_code, quota: quota.map(Into::into), ..ModelError::default() })]]);
        f.say_and_finish("go").await;
        assert_eq!(*lock(&f.desk.captions), [(notice.into(), 4000, "notice".into())]);
    }
}

#[tokio::test]
async fn a_task_pauses_after_thirty_steps() {
    let f = fixture(vec![vec![Step::Call(call("c", "look", json!({})))]; 40]);
    f.say_and_finish("go").await;
    assert_eq!(f.brain.thinks.get(), 30);
    assert_eq!(f.desk.shown(), ["Paused after 30 steps. Speak to continue."]);
}

#[tokio::test]
async fn an_unchanged_screen_is_reported_to_the_model() {
    let f = fixture(vec![vec![Step::Call(click())]]);
    f.desk.changed.store(false, SeqCst);
    f.say_and_finish("go").await;
    assert_eq!(f.brain.results(), [vec![("click".into(), json!({"ok": true, "screen": "unchanged"}), Some("after".into()))]]);
    let [(baseline, still_ms, timeout_ms, patience_ms)] = lock(&f.desk.awaited)[..] else { panic!("one wait") };
    assert_eq!(baseline, 2); // the frame captured just before the click, after the one sent with the request
    assert!(still_ms == 200 && (500..=700).contains(&timeout_ms) && patience_ms == 800);
}

#[tokio::test]
async fn a_changed_screen_is_not_labelled() {
    let f = fixture(vec![vec![Step::Call(click())]]);
    f.say_and_finish("go").await;
    assert_eq!(f.brain.results(), [vec![ran("click", Some("after"))]]);
}

#[tokio::test]
async fn calls_that_show_nothing_on_the_desktop_are_never_labelled_or_waited_for() {
    for name in ["run_powershell", "look", "show_text", "annotate", "request_confirmation"] {
        let f = fixture(vec![]);
        f.desk.changed.store(false, SeqCst);
        let outcomes = f.act(vec![call("c1", name, json!({}))]).await;
        assert_eq!((&outcomes[0].result, outcomes[0].jpeg.as_deref()), (&json!({"ok": true}), Some(&b"after"[..])), "{name}");
        assert!(lock(&f.desk.awaited).is_empty(), "{name}");
    }
}

#[tokio::test]
async fn a_failed_action_is_not_labelled_or_waited_for() {
    let f = fixture(vec![]);
    f.desk.changed.store(false, SeqCst);
    f.answer(|_, _| json!({"error": "blocked"}));
    assert_eq!(f.act(vec![click()]).await[0].result, json!({"error": "blocked"}));
    let [(_, _, timeout_ms, patience_ms)] = lock(&f.desk.awaited)[..] else { panic!("one wait") };
    assert_eq!((timeout_ms, patience_ms), (0, 0));
}

#[tokio::test]
async fn a_skipped_call_does_not_move_the_baseline_of_the_action_before_it() {
    let f = fixture(vec![]);
    let outcomes = f.act(vec![click(), call("c2", "nope", json!({})), enter()]).await;
    assert_eq!(outcomes[1].result, json!({"error": "unknown_tool"}));
    assert_eq!(outcomes[2].result["error"], "skipped");
    let f = fixture(vec![]);
    let captures = Arc::new(Mutex::new(0));
    let second = captures.clone();
    *lock(&f.desk.on_capture) = Some(Box::new(move || *lock(&second) += 1));
    // A correction arrives while the screen before the second action is captured.
    let (sender, queue) = mpsc::unbounded_channel();
    sender.send(click()).unwrap();
    let correct = async {
        while f.desk.tool_names().is_empty() {
            sleep(Duration::from_millis(1)).await;
        }
        f.agent.heard(Heard::text("no, the other one"));
        sender.send(enter()).unwrap();
        drop(sender);
    };
    let (outcomes, ()) = tokio::join!(f.agent.act(queue), correct);
    assert_eq!(outcomes.unwrap()[1].result, json!({"error": "skipped", "reason": "redirected by user"}));
    assert_eq!(f.desk.tool_names(), ["click"]);
    assert!(lock(&f.desk.awaited).iter().all(|(baseline, ..)| *baseline == 1));
}

#[tokio::test]
async fn a_new_request_is_sent_with_a_fresh_capture() {
    let f = fixture(vec![]);
    f.agent.ctx.update_frame(&Frame::fake(b"up to a second old", 9, 0, (1280, 720)));
    f.say_and_finish("go").await;
    assert_eq!(*f.brain.events.borrow(), [hear("go", Some("after"))]);
    assert_eq!(f.agent.ctx.frame().unwrap().jpeg(), b"after");
}

#[tokio::test]
async fn a_request_falls_back_to_the_last_frame_when_capture_fails() {
    let f = fixture(vec![]);
    f.agent.ctx.update_frame(&Frame::fake(b"last", 9, 0, (1280, 720)));
    f.desk.capture_fails.store(true, SeqCst);
    f.say_and_finish("go").await;
    assert_eq!(*f.brain.events.borrow(), [hear("go", Some("last"))]);
}

#[tokio::test]
async fn grouped_actions_each_wait_for_the_screen() {
    let f = fixture(vec![]);
    f.act(vec![click(), enter()]).await;
    assert_eq!(f.desk.tool_names(), ["click", "press_keys"]);
    assert_eq!(lock(&f.desk.awaited).len(), 2); // Enter goes out once the click has shown, not after a fixed pause
}

fn stale(jpeg: Option<&str>) -> (String, Value, Option<String>) {
    ("click".into(), json!({"error": "skipped", "reason": "screen changed since you looked"}), jpeg.map(Into::into))
}

#[tokio::test]
async fn an_action_is_skipped_when_the_screen_changed_since_the_model_looked() {
    let f = fixture(vec![]);
    f.desk.cells.store(40, SeqCst);
    f.see(b"old");
    let outcomes = f.act(vec![click(), enter()]).await;
    assert!(f.desk.tool_names().is_empty());
    assert_eq!((&outcomes[0].result, outcomes[0].jpeg.as_deref()), (&stale(None).1, Some(&b"after"[..])));
    assert_eq!((&outcomes[1].result, &outcomes[1].jpeg), (&stale(None).1, &None));
    assert_eq!(f.agent.seen.borrow().as_ref().unwrap().jpeg(), b"after");
}

#[tokio::test]
async fn the_second_stale_step_in_a_row_acts_anyway() {
    // A playing video never holds still, and must not keep the agent from acting.
    let f = fixture(vec![vec![Step::Call(click())]; 3]);
    f.desk.cells.store(40, SeqCst);
    f.say_and_finish("go").await;
    assert_eq!(f.desk.tool_names(), ["click"]);
    let steps: Vec<_> = f.brain.results().into_iter().map(|step| step[0].1.clone()).collect();
    assert_eq!(steps, [stale(None).1, json!({"ok": true}), stale(None).1]);
}

#[tokio::test]
async fn what_does_not_count_as_stale() {
    for (cells, name) in [
        (6, "click"), // a small change
        (40, "look"), (40, "run_powershell"), // these do not depend on the screen
        (40, "launch_app"), (40, "focus_window"), (40, "close_window"), // right whatever is on the screen
    ] {
        let f = fixture(vec![]);
        f.desk.cells.store(cells, SeqCst);
        f.see(b"old");
        f.act(vec![call("c1", name, json!({}))]).await;
        assert_eq!(f.desk.tool_names(), [name]);
    }
}

#[tokio::test]
async fn only_the_first_action_of_a_step_is_checked() {
    // The first action is meant to change the screen; the rest of the batch was planned with that in mind.
    let f = fixture(vec![]);
    f.see(b"old");
    let desk = Arc::downgrade(&f.desk);
    f.answer(move |_, _| {
        desk.upgrade().unwrap().cells.store(40, SeqCst);
        json!({"ok": true})
    });
    f.act(vec![click(), enter()]).await;
    assert_eq!(f.desk.tool_names(), ["click", "press_keys"]);
}

#[tokio::test]
async fn an_action_after_a_lookup_is_still_checked() {
    let f = fixture(vec![]);
    f.desk.cells.store(40, SeqCst);
    f.see(b"old");
    let outcomes = f.act(vec![call("c1", "find_element", json!({"name": "OK"})), click()]).await;
    assert_eq!(f.desk.tool_names(), ["find_element"]);
    assert_eq!(outcomes[1].result, stale(None).1);
}

#[tokio::test]
async fn stop_wins_over_a_stale_skip() {
    let f = fixture(vec![]);
    f.desk.cells.store(40, SeqCst);
    f.see(b"old");
    f.agent.halt.set(true);
    assert_eq!(f.act(vec![click()]).await[0].result["reason"], "stopped by user");
    assert!(f.desk.tool_names().is_empty());
}

#[tokio::test]
async fn no_coordinate_is_used_after_the_screen_changed_its_size() {
    let f = fixture(vec![]);
    let mut seen = Frame::fake(b"old", 0, 0, (1280, 720));
    seen.geometry = 7;
    *f.agent.seen.borrow_mut() = Some(seen);
    let outcomes = f.act(vec![click(), enter()]).await;
    assert_eq!(outcomes[0].result, json!({"error": "screen_geometry_changed"}));
    assert_eq!(outcomes[1].result["reason"], "screen_geometry_changed");
    assert!(f.desk.tool_names().is_empty());
}

fn launch(app: &str) -> Vec<Step> {
    vec![Step::Call(call("c1", "launch_app", json!({"name": app})))]
}

fn typing() -> Vec<Step> {
    vec![Step::Call(call("c2", "type_text", json!({"text": "hello"})))]
}

async fn moment() {
    sleep(Duration::from_millis(100)).await;
}

#[tokio::test]
async fn an_app_opens_while_the_user_is_still_talking() {
    let f = fixture(vec![launch("Notepad")]);
    f.play(async {
        f.agent.hearing("Open Notepad and");
        moment().await;
        assert!(!f.agent.busy()); // one early action, then it waits for the rest instead of thinking again
        f.agent.heard(Heard::text("Open Notepad and type hello."));
        f.idle().await;
    }).await;
    assert_eq!(f.desk.tool_names(), ["launch_app"]);
    assert_eq!(f.brain.told(), ["[still speaking] Open Notepad and", "[whole request] Open Notepad and type hello."]);
}

#[tokio::test]
async fn words_that_mention_no_app_start_nothing_early() {
    let f = fixture(vec![]);
    f.play(async {
        f.agent.hearing("Could you please scroll");
        moment().await;
        f.agent.heard(Heard::text("Could you please scroll down."));
        f.idle().await;
    }).await;
    assert_eq!(f.brain.told(), ["Could you please scroll down."]);
}

#[tokio::test]
async fn any_other_action_waits_until_the_user_has_finished() {
    let f = fixture(vec![typing()]);
    f.play(async {
        f.agent.hearing("Type hello.");
        moment().await;
        assert!(f.agent.busy() && f.desk.tool_names().is_empty());
        f.agent.heard(Heard::text("Type hello."));
        f.idle().await;
    }).await;
    assert_eq!(f.desk.tool_names(), ["type_text"]);
    assert_eq!(f.brain.told(), ["[still speaking] Type hello.", "[the user has finished: that was the whole request]"]);
    assert_eq!(f.brain.results(), [vec![ran("type_text", Some("after"))]]);
}

#[tokio::test]
async fn a_held_action_is_dropped_when_more_was_said() {
    let f = fixture(vec![typing()]);
    f.play(async {
        f.agent.hearing("Type hello.");
        moment().await;
        f.agent.heard(Heard::text("Type hello. Actually don't."));
        f.idle().await;
    }).await;
    assert!(f.desk.tool_names().is_empty());
    assert_eq!(f.brain.told().last().unwrap(), "[whole request] Type hello. Actually don't.");
    assert_eq!(f.brain.results()[0][0].1["reason"], "the user had not finished the request");
}

#[tokio::test(start_paused = true)]
async fn a_held_action_is_dropped_when_the_speech_is_lost() {
    let f = fixture(vec![typing()]);
    f.play(async {
        f.agent.hearing("Type hello.");
        sleep(Duration::from_millis(2900)).await;
        assert!(f.agent.busy());
        sleep(Duration::from_millis(200)).await;
        assert!(!f.agent.busy());
    }).await;
    assert!(f.desk.tool_names().is_empty());
}

#[tokio::test]
async fn a_whole_request_that_begins_like_a_correction_still_runs() {
    let f = fixture(vec![vec![Step::Call(call("c1", "run_powershell", json!({"command": "x"})))]]);
    f.play(async {
        f.agent.hearing("Stop the music.");
        moment().await;
        f.agent.heard(Heard::text("Stop the music."));
        f.idle().await;
    }).await;
    assert_eq!(f.desk.tool_names(), ["run_powershell"]);
}

#[tokio::test]
async fn an_app_opens_early_only_once_its_name_is_complete() {
    for (so_far, whole, opened) in [
        ("Open Visual Studio", "Open Visual Studio Code.", false), // the name was not finished
        ("Open Visual Studio and", "Open Visual Studio and wait.", true),
    ] {
        let f = fixture(vec![launch("Visual Studio")]);
        f.play(async {
            f.agent.hearing(so_far);
            moment().await;
            assert_eq!(!f.desk.tool_names().is_empty(), opened);
            f.agent.heard(Heard::text(whole));
            f.idle().await;
        }).await;
        assert_eq!(!f.desk.tool_names().is_empty(), opened, "{whole}");
    }
}

#[tokio::test]
async fn words_heard_while_a_task_is_running_start_nothing_early() {
    let f = fixture(vec![vec![Step::Forever]]);
    f.play(async {
        f.agent.heard(Heard::text("go"));
        moment().await;
        f.agent.hearing("Open Notepad and");
        moment().await;
    }).await;
    assert_eq!(f.brain.told(), ["go"]);
}

#[test]
fn after_an_early_start_that_led_to_nothing_more_words_are_needed() {
    let f = fixture(vec![]);
    f.agent.early_words.set(2);
    for (hearing, enough) in [
        ("Open Notepad", false), ("Open Notepad and then", false), ("Open Notepad and then type", true),
        ("Open Notepad now.", true), ("Open Notepad.", false),
    ] {
        *f.agent.hearing.borrow_mut() = hearing.into();
        assert_eq!(f.agent.can_start_early(), enough, "{hearing}");
    }
}

#[tokio::test]
async fn stop_works_while_an_early_action_is_running() {
    let waiting = call("c1", "wait", json!({}));
    let f = fixture(vec![[vec![Step::Call(waiting)], typing()].concat()]);
    f.play(async {
        f.agent.hearing("Wait, then type hello.");
        moment().await;
        f.agent.heard(Heard::text("Wait, then type hello."));
        while f.desk.tool_names().is_empty() {
            sleep(Duration::from_millis(1)).await;
        }
        f.agent.heard(Heard::text("Stop."));
        f.idle().await;
    }).await;
    assert_eq!(f.desk.tool_names(), ["wait"]);
    assert_eq!(f.desk.shown(), ["Stopped."]);
}
