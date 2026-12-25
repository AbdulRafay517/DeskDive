//! The DeskSurf worker: serves the Windows app over stdin and stdout, or runs one session from the environment.

use std::path::PathBuf;
use std::process::ExitCode;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use desksurf_native::{protocol, session};
use desksurf_native::session::control::{Controller, SessionRunner};
use desksurf_native::support::log;
use desksurf_native::tools::desk::{Desk, RealDesk};
use desksurf_native::tools::overlay_host::{host_overlay_enabled, OverlayHost};
use tokio::task::LocalSet;

// How long a desktop call that hangs may hold up the end of the process.
const LAST_CALLS: Duration = Duration::from_secs(1);

fn start_logs() {
    let folder = std::env::var_os("LOCALAPPDATA").map(|local| PathBuf::from(local).join("DeskSurf").join("logs"));
    let wanted = std::env::var("DESKSURF_DEBUG_LOG").unwrap_or_default().trim().to_lowercase();
    let debug = ["1", "true", "yes", "on"].contains(&wanted.as_str());
    let file = |name: &str| folder.as_ref().map(|folder| folder.join(name));
    log::init(file("timing.log").as_deref(), file("debug.log").filter(|_| debug).as_deref());
}

async fn serve(desk: Arc<dyn Desk>, overlay: Arc<OverlayHost>, runner: Rc<dyn SessionRunner>) -> i32 {
    let (input, output) = match desksurf_native::take_stdio() {
        Ok(pipes) => pipes,
        Err(error) => {
            eprintln!("desksurf: {error}");
            return 1;
        }
    };
    let sessions = {
        let overlay = overlay.clone();
        move |on_status: Rc<dyn Fn(&_)>| Controller::new(move |status| on_status(status), runner, desk, overlay)
    };
    protocol::serve(input, output, overlay, sessions).await
}

fn main() -> ExitCode {
    start_logs();
    let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("desksurf: {error}");
            return ExitCode::FAILURE;
        }
    };
    let desk: Arc<dyn Desk> = Arc::new(RealDesk);
    let overlay = Arc::new(OverlayHost::new(desk.clone(), host_overlay_enabled()));
    desksurf_native::tools::set_presenter(Some(overlay.clone()));
    let runner = Rc::new(session::Runner::new(desk.clone(), overlay.clone()));
    let code = if std::env::args().skip(1).eq(["--desktop-worker"]) {
        LocalSet::new().block_on(&runtime, serve(desk, overlay, runner))
    } else {
        LocalSet::new().block_on(&runtime, session::run_from_environment(desk, overlay, runner))
    };
    runtime.shutdown_timeout(LAST_CALLS);
    // Leaves at once: Python and its event loop have no orderly end of their own.
    std::process::exit(code)
}
