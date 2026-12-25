//! Sessions of the Rust worker.

use std::rc::Rc;
use std::sync::Arc;

use super::control::{LocalFuture, SessionControl, SessionError, SessionResult, SessionRunner};
use super::desk::Desk;
use super::overlay_host::OverlayHost;
use super::sdk::Wrapper;
use super::settings::Settings;

pub struct Runner;

impl Runner {
    pub fn new(_desk: Arc<dyn Desk>, _overlay: Arc<OverlayHost>) -> Self {
        Self
    }
}

impl SessionRunner for Runner {
    fn run(&self, settings: Settings, control: Rc<SessionControl>) -> LocalFuture<'static, SessionResult> {
        Box::pin(async move {
            // Until sessions are ported this only shows that the SDK loads.
            let loaded = control.run_blocking(move || Wrapper::responses(&settings.api_key).map(|_| ())).await?;
            loaded.map_err(|error| SessionError::failed(error.origin, error.message))?;
            Err(SessionError::failed("NotAvailable", "sessions are not available in this worker yet"))
        })
    }
}

/// Runs one session with the settings from the environment. Returns the exit code of the process.
pub async fn run_from_environment(_desk: Arc<dyn Desk>, _overlay: Arc<OverlayHost>, _runner: Rc<Runner>) -> i32 {
    eprintln!("desksurf: sessions are not available in this worker yet");
    1
}
