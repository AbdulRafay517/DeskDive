//! One session: the checks at its start, the screen it watches, and the backend that runs it.

pub mod agent;
pub mod control;
pub mod dispatch;
pub mod gpt_live;
pub mod live;

use std::cell::RefCell;
use std::convert::Infallible;
use std::future::Future;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::{mpsc, Notify};
use tokio::task::{spawn_blocking, spawn_local};
use tokio::time::sleep;

use crate::desktop::capture::Frame;
use crate::model::{load_sdk, make_brain, Brain};
use crate::model::prompt::build_instruction;
use crate::model::sdk::{self, LiveApi, ResponsesApi, SdkError, TranscriptionApi, Wrapper};
use crate::session::agent::Agent;
use crate::session::control::{supervise, SessionControl, SessionError, SessionResult, SessionRunner};
use crate::session::dispatch::ToolContext;
use crate::settings::{is_gpt_live, Settings};
use crate::support::{log, LocalFuture};
use crate::tools::apps::which;
use crate::tools::browser::{self, Browser};
use crate::tools::desk::Desk;
use crate::tools::overlay_host::OverlayHost;
use crate::tools::registry;
use crate::voice::audio::Mic;
use crate::voice::ear::{hear_audio, hear_with_openai, EarError, Listener, OpenMic};

const LOG: &str = "desksurf.session";
const FRAME_PERIOD: Duration = Duration::from_secs(1);
const POLL_PERIOD: Duration = Duration::from_millis(50);

impl From<SdkError> for SessionError {
    fn from(error: SdkError) -> Self {
        Self::failed(error.origin.clone(), error)
    }
}

impl From<EarError> for SessionError {
    fn from(error: EarError) -> Self {
        match error {
            EarError::Mic(error) => Self::failed("PortAudioError", error),
            EarError::Sdk(error) => Self::failed(error.origin.clone(), error),
        }
    }
}

/// The user pressed Esc twice.
pub struct EscapedTwice;

/// What turns the user's speech into words for the standard agent.
enum Hearing {
    OpenAi(Rc<dyn TranscriptionApi>),
    GptLive(Rc<dyn ResponsesApi>),
    /// The model hears recordings of the speech itself.
    Model,
}

type Closer = Box<dyn FnOnce() -> LocalFuture<'static, ()>>;

/// What has to be closed at the end of a session, however it ends.
#[derive(Default)]
pub struct Closers(RefCell<Vec<Closer>>);

impl Closers {
    pub fn add(&self, close: impl FnOnce() -> LocalFuture<'static, ()> + 'static) {
        self.0.borrow_mut().push(Box::new(close));
    }

    async fn close(&self) {
        loop {
            let last = self.0.borrow_mut().pop();
            let Some(close) = last else { return };
            close().await;
        }
    }
}

/// Runs the sessions the Windows app asks for.
pub struct Runner {
    desk: Arc<dyn Desk>,
    overlay: Arc<OverlayHost>,
}

impl Runner {
    pub fn new(desk: Arc<dyn Desk>, overlay: Arc<OverlayHost>) -> Self {
        Self { desk, overlay }
    }
}

impl SessionRunner for Runner {
    fn run(&self, settings: Settings, control: Rc<SessionControl>) -> LocalFuture<'static, SessionResult> {
        let ctx = ToolContext::new(self.desk.clone(), self.overlay.clone(), control);
        Box::pin(async move { run(&settings, ctx).await })
    }
}

/// Runs one session until it ends by itself or its control is revoked.
async fn run(settings: &Settings, ctx: ToolContext) -> SessionResult {
    let closers = Closers::default();
    let control = ctx.control.clone();
    let result = tokio::select! {
        biased;
        () = control.cancelled() => Err(SessionError::Cancelled),
        result = run_backend(settings, ctx, &closers) => result,
    };
    closers.close().await;
    result
}

async fn run_backend(settings: &Settings, ctx: ToolContext, closers: &Closers) -> SessionResult {
    log_model(settings);
    let modules = sdk_modules(settings);
    // Before the screen capture starts, which would compete with it for the processor.
    let load = move || {
        sdk::start()?;
        modules.into_iter().try_for_each(sdk::import)
    };
    ctx.control.run_blocking(load).await??;
    let ctx = prepare(settings, ctx).await?;
    let open_mic = || -> LocalFuture<'static, _> { Box::pin(Mic::open()) };
    if settings.backend == "live" {
        let key = settings.api_key.clone();
        let api = Rc::new(ctx.control.run_blocking(move || Wrapper::live(&key)).await??);
        let closing = api.clone();
        closers.add(move || Box::pin(async move { close(LiveApi::close(&*closing)).await }));
        return live::run(&*api, &settings.model, &open_mic, &ctx).await;
    }
    let (instructions, declarations) = (instruction(&ctx, true), declarations(&ctx));
    let (model, key, live) = (settings.for_agent(), settings.openai_api_key.clone(), is_gpt_live(&settings.model));
    let (told, tools) = (instructions.clone(), declarations.clone());
    let loaded = ctx.control.run_blocking(move || {
        let brain = load_sdk(&model, &told, &tools)?;
        let ears = key.map(|key| if live { Wrapper::gpt_live(&key) } else { Wrapper::transcription(&key) }).transpose()?;
        Ok::<_, SdkError>((brain, ears))
    });
    let (sdk, ears) = loaded.await??;
    let brain = make_brain(&settings.for_agent(), sdk, &instructions, &declarations, ctx.overlay.clone());
    let closing = brain.clone();
    closers.add(move || Box::pin(async move { closing.close().await }));
    let ears = ears.map(Rc::new);
    if let Some(api) = ears.clone() {
        closers.add(move || Box::pin(async move { close(TranscriptionApi::close(&*api)).await })); // the same for GPT-Live
    }
    let hearing = match ears {
        Some(api) if live => Hearing::GptLive(api),
        Some(api) => Hearing::OpenAi(api),
        None => Hearing::Model,
    };
    run_standard(settings, brain, hearing, &open_mic, Rc::new(ctx)).await
}

async fn close(closing: impl Future<Output = Result<(), SdkError>>) {
    // Taking back control must not wait for a server that does not answer.
    let _ = tokio::time::timeout(Duration::from_secs(1), closing).await;
}

/// The SDK wrappers a session with these settings uses.
fn sdk_modules(settings: &Settings) -> Vec<&'static str> {
    let gemini = (settings.provider() == "gemini").then_some("desksurf_sdk.gemini_api");
    let hears_with_openai = settings.backend == "standard" && settings.openai_api_key.is_some();
    gemini.into_iter().chain(hears_with_openai.then_some("desksurf_sdk.openai_api")).collect()
}

fn log_model(settings: &Settings) {
    let mut fields = json!({"backend": settings.backend, "provider": settings.provider(), "model": settings.model});
    if settings.backend == "standard" {
        fields["reasoning"] = settings.reasoning.as_str().into();
        fields["fast"] = settings.fast.into();
        let transcription = settings.openai_api_key.as_ref().map_or("native", |_| &settings.transcribe_model);
        fields["transcription"] = if is_gpt_live(&settings.model) { "native" } else { transcription }.into();
    }
    log::info(LOG, "model selected", fields);
}

/// Starts the native stack and finds out which tools this machine has.
async fn prepare(settings: &Settings, ctx: ToolContext) -> Result<ToolContext, SessionError> {
    ctx.on_desk(|desk| desk.start()).await?.map_err(|error| SessionError::failed("RuntimeError", error))?;
    let app_names = ctx.on_desk(|desk| desk.load_start_apps()).await?.unwrap_or_else(|error| {
        log::error(LOG, "failed to load start apps", json!({"exc": error}));
        Vec::new()
    });
    let browser = browser::connect(settings.browser_mcp_url.as_deref()).await.map(|bridge| Rc::new(bridge) as Rc<dyn Browser>);
    let helpers = ctx.desk.helpers();
    let elevated = ctx.desk.is_elevated();
    let powershell = ctx.desk.has_powershell() && !elevated;
    if let Some(folder) = helpers.everything_cli.as_ref().filter(|_| which("es").is_none()).and_then(|es| es.parent()) {
        // The commands the model writes call es.exe by its bare name.
        let path = std::env::var_os("PATH").unwrap_or_default();
        let folders = std::iter::once(folder.to_owned()).chain(std::env::split_paths(&path));
        if let Ok(path) = std::env::join_paths(folders) {
            std::env::set_var("PATH", path);
        }
    }
    let everything = helpers.everything_cli.is_some();
    log::info(LOG, "startup checks", json!({
        "raycast": helpers.raycast, "powershell": powershell, "everything": everything, "browser": browser.is_some(),
    }));
    if !everything && helpers.everything_app {
        log::info(LOG, "Everything app is installed, but es.exe (CLI) was not found; install with: winget install voidtools.Everything.Cli", json!({}));
    }
    if elevated {
        log::warning(LOG, "PowerShell tool off: DeskSurf is running as administrator", json!({}));
    } else if !powershell {
        log::warning(LOG, "PowerShell tool off: powershell.exe not found", json!({}));
    } else {
        let desk = ctx.desk.clone();
        spawn_blocking(move || desk.warm_shell()); // nothing waits for it: closing the shell ends it
    }
    let hotkey = helpers.raycast.then_some(settings.raycast_hotkey.as_str());
    ctx.desk.configure_tools(powershell, hotkey);
    Ok(ToolContext { app_names, browser, powershell, raycast: hotkey.is_some(), everything, ..ctx })
}

pub fn declarations(ctx: &ToolContext) -> Vec<Value> {
    let browser = ctx.browser.as_ref().map_or(&[][..], |browser| browser.declarations());
    registry::declarations(ctx.powershell, ctx.raycast, browser)
}

pub fn instruction(ctx: &ToolContext, standard: bool) -> String {
    build_instruction(ctx.raycast, ctx.powershell, ctx.everything, standard)
}

/// Keeps the latest screenshot at most a second old, and hands each one to on_frame. Ends when that fails.
pub async fn frame_loop<E: From<crate::session::control::Blocked>>(
    ctx: &ToolContext,
    on_frame: impl AsyncFn(&Frame) -> Result<(), E>,
) -> Result<Infallible, E> {
    loop {
        match ctx.on_desk(|desk| desk.capture_frame()).await? {
            Err(error) => log::warning(LOG, "frame capture failed", json!({"exc": error})),
            Ok(frame) => {
                ctx.update_frame(&frame);
                on_frame(&frame).await?;
            }
        }
        sleep(FRAME_PERIOD).await;
    }
}

/// Returns once the user has pressed Esc twice.
pub async fn escaped_twice(desk: &dyn Desk) -> EscapedTwice {
    // user_took_over needs nothing here: native input waits for the user to go idle, then the agent carries on.
    while desk.poll_event() != Some("cancel") {
        sleep(POLL_PERIOD).await;
    }
    log::info(LOG, "cancelled by user (Esc Esc)", json!({}));
    EscapedTwice
}

async fn run_standard(
    settings: &Settings,
    brain: Rc<dyn Brain>,
    ears: Hearing,
    open_mic: OpenMic<'_>,
    ctx: Rc<ToolContext>,
) -> SessionResult {
    let (tell, mut replies) = mpsc::unbounded_channel();
    let agent = Agent::new(brain.clone(), ctx.clone());
    let agent = if matches!(ears, Hearing::GptLive(_)) { agent.telling(tell) } else { agent };
    let mic_on = Notify::new();
    let hearing = |words: &str| agent.hearing(words);
    let listener = Listener {
        heard: &|heard| agent.heard(heard),
        // Starting early costs an extra request per command, which Gemini's per-minute quotas cannot spare.
        words: if settings.provider() == "openai" { Some(&hearing) } else { None },
        ready: &|| mic_on.notify_one(),
    };
    let listen = async {
        match &ears {
            Hearing::OpenAi(api) => hear_with_openai(&**api, &settings.transcribe_model, open_mic, &listener).await.into(),
            Hearing::GptLive(api) => {
                gpt_live::hear(&**api, &settings.model, open_mic, &agent, &ctx.overlay, &mut replies, listener.ready).await
            }
            Hearing::Model => hear_audio(open_mic, &listener).await.into(),
        }
    };
    let act = async {
        mic_on.notified().await; // the agent reports "listening", which must not show before it can hear
        agent.run().await
    };
    let warm = async {
        brain.warm().await;
        std::future::pending::<Infallible>().await
    };
    tokio::select! {
        biased;
        EscapedTwice = escaped_twice(&*ctx.desk) => Ok(()),
        stopped = frame_loop(&ctx, async |_: &Frame| Ok::<_, SessionError>(())) => match stopped { Err(error) => Err(error) },
        error = listen => Err(error),
        never = warm => match never {},
        blocked = act => Err(blocked.into()),
    }
}

/// Runs one session with the settings from the environment. Returns the exit code of the process.
pub async fn run_from_environment(desk: Arc<dyn Desk>, overlay: Arc<OverlayHost>, runner: Rc<Runner>) -> i32 {
    let env = |name: &str| std::env::var(name).ok();
    let settings = match Settings::from_values(&Default::default(), &env, true) {
        Ok(settings) => settings,
        Err(error) => {
            eprintln!("desksurf: {}", error.message);
            return 1;
        }
    };
    let indicator = desk.clone();
    let show = move |activity: &str, detail: Option<&str>| indicator.overlay_status(Some(activity), detail);
    let control = Rc::new(SessionControl::new(desk.clone(), show));
    let interrupted = control.clone();
    spawn_local(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            interrupted.revoke();
        }
    });
    match supervise(runner.run(settings, control.clone()), &control, &desk, &overlay).await {
        Err(SessionError::Failed { error_type, message }) => {
            log::error(LOG, "desktop session failed", json!({"error_type": error_type, "exc": message}));
            1
        }
        Ok(()) | Err(SessionError::Cancelled) => 0,
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::sync::atomic::Ordering::SeqCst;

    use tokio::sync::mpsc;
    use tokio::time::timeout;

    use super::*;
    use crate::model::{Call, Heard, ModelError, Outcome};
    use crate::session::dispatch::testing::context;
    use crate::support::testing::local;
    use crate::support::lock;
    use crate::tools::apps::Helpers;
    use crate::tools::desk::fake::FakeDesk;
    use crate::voice::audio::MicError;

    fn settings(model: &str) -> Settings {
        let env = |name: &str| match name {
            "OPENAI_API_KEY" | "GEMINI_API_KEY" => Some("key".to_owned()),
            "DESKSURF_MODEL" => Some(model.to_owned()),
            _ => None,
        };
        Settings::from_values(&Default::default(), &env, true).unwrap()
    }

    fn logged() -> Vec<String> {
        log::recorded::take().into_iter().map(|(msg, _)| msg).collect()
    }

    #[test]
    fn a_session_loads_only_the_sdks_it_uses() {
        let (openai, gemini) = ("desksurf_sdk.openai_api", "desksurf_sdk.gemini_api");
        assert_eq!(sdk_modules(&settings("gpt-6.1-terra")), [openai]);
        assert_eq!(sdk_modules(&settings("gemini-4-live")), [gemini]);
        assert_eq!(sdk_modules(&settings("gemini-4-hydrogen")), [gemini, openai]);
    }

    #[test]
    fn the_model_is_logged_without_keys() {
        log_model(&settings("gpt-6.1-terra"));
        log_model(&settings("gemini-4-live"));
        assert_eq!(log::recorded::take(), [
            ("model selected".into(), json!({
                "backend": "standard", "provider": "openai", "model": "gpt-6.1-terra", "reasoning": "none",
                "fast": false, "transcription": "gpt-live-transcribe",
            })),
            ("model selected".into(), json!({"backend": "live", "provider": "gemini", "model": "gemini-4-live"})),
        ]);
    }

    #[tokio::test]
    async fn the_startup_checks_decide_which_tools_there_are() {
        let desk = Arc::new(FakeDesk::default());
        lock(&desk.helpers).raycast = true;
        let ctx = prepare(&settings("gpt-6.1-terra"), context(&desk)).await.ok().unwrap();
        assert!(ctx.powershell && ctx.raycast && !ctx.everything && ctx.browser.is_none());
        assert_eq!(ctx.app_names[0], "Notepad");
        let events = log::recorded::take();
        assert!(events.contains(&("startup checks".into(),
            json!({"raycast": true, "powershell": true, "everything": false, "browser": false}))));
        assert!(desk.calls().contains(&"configure true Some(\"win+alt+space\")".into()));
        assert_eq!(desk.calls()[0], "start");
        let names: Vec<Value> = declarations(&ctx).iter().map(|d| d["name"].clone()).collect();
        assert!(names.ends_with(&[json!("run_powershell"), json!("raycast")]));
        assert_eq!(instruction(&ctx, true), build_instruction(true, true, false, true));
    }

    #[tokio::test]
    async fn powershell_is_off_when_elevated_or_missing() {
        for (elevated, installed, warning) in [
            (true, true, "PowerShell tool off: DeskSurf is running as administrator"),
            (false, false, "PowerShell tool off: powershell.exe not found"),
        ] {
            let desk = Arc::new(FakeDesk::default());
            desk.elevated.store(elevated, SeqCst);
            desk.powershell.store(installed, SeqCst);
            let ctx = prepare(&settings("gpt-6.1-terra"), context(&desk)).await.ok().unwrap();
            assert!(!ctx.powershell && logged().contains(&warning.into()));
            assert!(!desk.calls().contains(&"warm_shell".into()));
        }
    }

    #[tokio::test]
    async fn the_folder_of_everythings_command_line_is_put_on_the_path() {
        let folder = crate::support::testing::TempDir::new();
        let cli = folder.path().join("es.exe");
        std::fs::write(&cli, "").unwrap();
        let desk = Arc::new(FakeDesk::default());
        *lock(&desk.helpers) = Helpers { raycast: false, everything_cli: Some(cli.clone()), everything_app: true };
        let already = which("es");
        let ctx = prepare(&settings("gpt-6.1-terra"), context(&desk)).await.ok().unwrap();
        assert!(ctx.everything);
        // Windows finds it by an extension of PATHEXT, which are upper case.
        assert!(which("es").unwrap().as_os_str().eq_ignore_ascii_case(already.unwrap_or(cli)));
    }

    /// Never speaks.
    #[derive(Default)]
    struct QuietBrain {
        heard: RefCell<Vec<Heard>>,
        closed: Cell<bool>,
    }

    impl Brain for QuietBrain {
        fn warm(&self) -> LocalFuture<'_, ()> {
            Box::pin(async {})
        }
        fn hear(&self, heard: &[Heard], _: &[String], _: Option<&[u8]>) {
            self.heard.borrow_mut().extend_from_slice(heard);
        }
        fn results(&self, _: Vec<Outcome>) {}
        fn think<'a>(&'a self, _: &'a dyn Fn(&str), _: &'a dyn Fn(Call)) -> LocalFuture<'a, Result<(), ModelError>> {
            Box::pin(async { Ok(()) })
        }
        fn close(&self) -> LocalFuture<'_, ()> {
            self.closed.set(true);
            Box::pin(async {})
        }
    }

    #[tokio::test(start_paused = true)]
    async fn listening_is_reported_only_once_the_microphone_is_on() {
        local(async {
            let desk = Arc::new(FakeDesk::default());
            let reports: Rc<RefCell<Vec<String>>> = Rc::default();
            let seen = reports.clone();
            let control = SessionControl::new(desk.clone(), move |activity, _| seen.borrow_mut().push(activity.into()));
            let ctx = Rc::new(ToolContext { control: Rc::new(control), ..context(&desk) });
            let open_mic = || -> LocalFuture<'static, Result<Mic, MicError>> {
                Box::pin(async {
                    sleep(Duration::from_millis(50)).await; // still being turned on
                    let (sender, chunks) = mpsc::unbounded_channel();
                    std::mem::forget(sender); // stays on
                    Ok(Mic::fake(chunks))
                })
            };
            let settings = settings("gemini-4-hydrogen");
            let session = run_standard(&settings, Rc::new(QuietBrain::default()), Hearing::Model, &open_mic, ctx);
            tokio::pin!(session);
            assert!(timeout(Duration::from_millis(40), &mut session).await.is_err());
            assert!(reports.borrow().is_empty());
            assert!(timeout(Duration::from_millis(40), &mut session).await.is_err());
            assert_eq!(*reports.borrow(), ["listening"]);
            lock(&desk.events).extend(["user_took_over", "cancel"]);
            assert_eq!(session.await, Ok(())); // taking over does not stop the agent, Esc Esc does
            assert!(logged().contains(&"cancelled by user (Esc Esc)".into()));
        }).await;
    }

    #[tokio::test]
    async fn a_session_without_a_microphone_fails() {
        local(async {
            let desk = Arc::new(FakeDesk::default());
            let open_mic = || -> LocalFuture<'static, Result<Mic, MicError>> {
                Box::pin(async { Err(MicError::Unavailable("none".into())) })
            };
            let settings = settings("gemini-4-hydrogen");
            let session = run_standard(&settings, Rc::new(QuietBrain::default()), Hearing::Model, &open_mic, Rc::new(context(&desk)));
            assert!(matches!(session.await, Err(SessionError::Failed { .. })));
        }).await;
    }

    #[tokio::test]
    async fn what_was_opened_is_closed_newest_first() {
        let order: Rc<RefCell<Vec<u8>>> = Rc::default();
        let closers = Closers::default();
        for n in [1, 2] {
            let order = order.clone();
            closers.add(move || Box::pin(async move { order.borrow_mut().push(n) }));
        }
        closers.close().await;
        closers.close().await;
        assert_eq!(*order.borrow(), [2, 1]);
    }

    #[tokio::test]
    async fn revoking_control_during_the_startup_checks_ends_the_session() {
        local(async {
            let desk = Arc::new(FakeDesk::default());
            let ctx = context(&desk);
            ctx.control.revoke();
            assert_eq!(run(&settings("gpt-6.1-terra"), ctx).await, Err(SessionError::Cancelled));
            assert!(!desk.calls().contains(&"start".into()));
        }).await;
    }
}
