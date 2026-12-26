//! Model adapters for the standard backend: one request per step, history kept on our side.
//!
//! Each adapter keeps the provider's own history items, so reasoning state (OpenAI encrypted reasoning, Gemini thought
//! signatures) goes back to the model untouched. Only the newest screenshots stay in that history; older ones are
//! replaced with a short note so a long task does not resend every frame it has seen.
//!
//! Tool calls are handed over one by one as the model finishes writing them, so the first can run while the rest of
//! the reply is still arriving. A call handed over is always kept in the history, even if the request then fails.

mod gemini;
mod openai;
pub mod prompt;
pub mod sdk;

use std::rc::Rc;
use std::time::Duration;

use serde_json::Value;

use crate::model::sdk::{Kind, SdkError, Wrapper};
use crate::settings::Settings;
use crate::support::LocalFuture;
use crate::tools::overlay_host::OverlayHost;

const KEEP_SCREENSHOTS: usize = 3;
const OLD_SCREENSHOT: &str = "[older screenshot removed]";
const TRIM_AT: usize = 120; // history items; trimmed back to about half at the next user message
const CLOSE: Duration = Duration::from_secs(1); // taking back control must not wait for a server that does not answer

/// One finished stretch of the user's speech: a transcript, or raw audio (WAV) for a model that hears.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Heard {
    pub text: Option<String>,
    pub audio: Option<Vec<u8>>,
}

impl Heard {
    pub fn text(text: impl Into<String>) -> Self {
        Self { text: Some(text.into()), audio: None }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Call {
    pub id: String,
    pub name: String,
    pub args: Value,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Outcome {
    pub call: Call,
    pub result: Value,
    pub jpeg: Option<Vec<u8>>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ModelError {
    pub message: String,
    pub code: Option<String>,
    pub status_code: Option<i64>,
    pub quota: Option<String>, // which limit was reached, where the provider says so
}

impl From<SdkError> for ModelError {
    fn from(error: SdkError) -> Self {
        Self { message: error.to_string(), quota: gemini::quota(&error), code: error.code, status_code: error.status }
    }
}

pub trait Brain {
    /// Gets ready for the first request, so that it does not wait for a connection.
    fn warm(&self) -> LocalFuture<'_, ()>;
    fn hear(&self, heard: &[Heard], notes: &[String], jpeg: Option<&[u8]>);
    fn results(&self, outcomes: Vec<Outcome>);
    /// One model request. If it fails or is dropped, history keeps the reply up to the last call handed over.
    /// on_text gets the words so far, on_call each tool call.
    fn think<'a>(
        &'a self,
        on_text: &'a dyn Fn(&str),
        on_call: &'a dyn Fn(Call),
    ) -> LocalFuture<'a, Result<(), ModelError>>;
    fn close(&self) -> LocalFuture<'_, ()>;
}

/// Loads the SDK for the model that is set. Blocks for as long as that takes.
pub fn load_sdk(settings: &Settings, instructions: &str, declarations: &[Value]) -> Result<Wrapper, SdkError> {
    if settings.provider() == "openai" {
        return Wrapper::responses(&settings.api_key);
    }
    let config = gemini::generate_config(&settings.model, instructions, declarations);
    Wrapper::generate(&settings.api_key, &settings.model, &config.to_string())
}

/// The brain for the model that is set, on the SDK load_sdk has loaded for it.
pub fn make_brain(
    settings: &Settings,
    sdk: Wrapper,
    instructions: &str,
    declarations: &[Value],
    overlay: std::sync::Arc<OverlayHost>,
) -> Rc<dyn Brain> {
    if settings.provider() == "openai" {
        return Rc::new(openai::OpenAiBrain::new(Rc::new(sdk), settings, instructions, declarations));
    }
    Rc::new(gemini::GeminiBrain::new(Rc::new(sdk), &settings.model, overlay))
}

fn dropped(error: &SdkError) -> bool {
    error.kind == Kind::Connection
}
