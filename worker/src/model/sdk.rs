//! The OpenAI and Gemini SDKs, reached through the Python package desksurf_sdk.
//!
//! Python runs in this process, with one asyncio loop on a thread of its own. Only JSON text and bytes cross over.
//! A call is handed to that loop when it is made, so calls start in the order they were made. Dropping the future of a
//! call does not stop its coroutine: disconnect, stop and close end whatever is still running.

use std::fmt;
use std::sync::Mutex;
use std::thread;

use pyo3::call::PyCallArgs;
use pyo3::prelude::*;
use pyo3::types::PyBytes;
use pyo3_async_runtimes::{into_future_with_locals, TaskLocals};
use serde_json::Value;

use crate::support::{lock, LocalFuture};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// The connection failed or dropped.
    Connection,
    /// The provider answered with an error.
    Api,
    /// Python, or one of its packages, does not work.
    Runtime,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SdkError {
    pub kind: Kind,
    pub code: Option<String>,
    pub status: Option<i64>,
    pub message: String,
    pub details: Box<Value>, // boxed to keep the error small
    /// The name of the exception behind this error, for the log.
    pub origin: String,
}

impl fmt::Display for SdkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.origin, self.message)
    }
}

impl SdkError {
    fn runtime(message: impl ToString, origin: &str) -> Self {
        let (code, status, details) = (None, None, Box::default());
        Self { kind: Kind::Runtime, code, status, message: message.to_string(), details, origin: origin.into() }
    }
}

// Reads the fields of desksurf_sdk.errors.SdkError. None for any other exception.
fn wrapped(py: Python<'_>, error: &PyErr) -> PyResult<Option<SdkError>> {
    let value = error.value(py);
    if !value.is_instance(&py.import("desksurf_sdk.errors")?.getattr("SdkError")?)? {
        return Ok(None);
    }
    let kind: String = value.getattr("kind")?.extract()?;
    let details: String = value.getattr("details")?.extract()?;
    Ok(Some(SdkError {
        kind: if kind == "connection" { Kind::Connection } else { Kind::Api },
        // Providers send codes as text; anything else is of no use here.
        code: value.getattr("code")?.extract().ok(),
        status: value.getattr("status")?.extract().ok(),
        message: value.getattr("message")?.extract()?,
        details: serde_json::from_str(&details).unwrap_or_default(),
        origin: value.getattr("origin")?.extract()?,
    }))
}

impl From<PyErr> for SdkError {
    fn from(error: PyErr) -> Self {
        Python::attach(|py| match wrapped(py, &error) {
            Ok(Some(known)) => known,
            _ => {
                let origin = error.get_type(py).name().map_or_else(|_| "Exception".into(), |name| name.to_string());
                Self::runtime(error.value(py), &origin)
            }
        })
    }
}

// The loop every call runs on. Set once Python is up.
static LOOP: Mutex<Option<TaskLocals>> = Mutex::new(None);

// Python ends the whole process when it finds no standard library, so look before starting it.
fn check_runtime() -> Result<(), SdkError> {
    let exe = std::env::current_exe().map_err(|e| SdkError::runtime(e, "OSError"))?;
    let folder = exe.with_file_name("");
    // The installed worker sits in the folder of the Python it ships with. In development the environment says where
    // Python is (PYTHONHOME).
    if folder.join("python312.dll").is_file() && !folder.join("python312.zip").is_file() {
        return Err(SdkError::runtime("the Python runtime is incomplete", "RuntimeError"));
    }
    Ok(())
}

/// Starts Python and its event loop on the first call, and loads the SDK package. Takes a while the first time.
pub fn start() -> Result<(), SdkError> {
    let mut running = lock(&LOOP);
    if running.is_none() {
        check_runtime()?;
        Python::initialize();
        let (locals, event_loop) = Python::attach(|py| {
            // Standard output may be the control channel to the Windows app.
            let sys = py.import("sys")?;
            sys.setattr("stdout", sys.getattr("stderr")?)?;
            let event_loop = py.import("asyncio")?.call_method0("new_event_loop")?;
            Ok::<_, PyErr>((TaskLocals::new(event_loop.clone()), event_loop.unbind()))
        })?;
        thread::spawn(move || {
            Python::attach(|py| {
                if let Err(error) = event_loop.call_method0(py, "run_forever") {
                    error.print(py); // to stderr; every call still waiting ends with an error of its own
                }
            });
        });
        *running = Some(locals);
    }
    drop(running);
    import("desksurf_sdk.errors")
}

/// Loads a Python module, to find out early whether it works.
pub fn import(module: &str) -> Result<(), SdkError> {
    Ok(Python::attach(|py| py.import(module).map(|_| ()))?)
}

/// What a wrapper method answers with.
pub trait FromPython: Sized + 'static {
    fn read(value: &Bound<'_, PyAny>) -> PyResult<Self>;
}

impl FromPython for () {
    fn read(_: &Bound<'_, PyAny>) -> PyResult<Self> {
        Ok(())
    }
}

impl FromPython for String {
    fn read(value: &Bound<'_, PyAny>) -> PyResult<Self> {
        value.extract()
    }
}

impl FromPython for Option<String> {
    fn read(value: &Bound<'_, PyAny>) -> PyResult<Self> {
        value.extract()
    }
}

/// Calls an async method. The call is under way when this returns; the future only waits for its result.
pub fn call<R: FromPython>(
    object: &Py<PyAny>,
    method: &str,
    args: impl for<'py> PyCallArgs<'py>,
) -> LocalFuture<'static, Result<R, SdkError>> {
    let locals = lock(&LOOP).clone();
    let result = Python::attach(|py| {
        let locals = locals.ok_or_else(|| pyo3::exceptions::PyRuntimeError::new_err("Python has not been started"))?;
        into_future_with_locals(&locals, object.bind(py).call_method1(method, args)?)
    });
    Box::pin(async move {
        let value = result?.await?;
        Ok(Python::attach(|py| R::read(value.bind(py)))?)
    })
}

type Answer<'a, T> = LocalFuture<'a, Result<T, SdkError>>;

/// One WebSocket to the OpenAI Responses API.
pub trait ResponsesApi {
    /// Does nothing when connected.
    fn connect(&self) -> Answer<'static, ()>;
    fn send(&self, request: String) -> Answer<'static, ()>;
    /// The next event, as JSON.
    fn recv(&self) -> Answer<'static, String>;
    /// Ends the connection and whatever is being received on it.
    fn disconnect(&self) -> Answer<'static, ()>;
    fn close(&self) -> Answer<'static, ()>;
}

/// One live transcription session at OpenAI.
pub trait TranscriptionApi {
    fn connect(&self, session: String) -> Answer<'static, ()>;
    /// 24 kHz 16-bit mono.
    fn append(&self, pcm: Vec<u8>) -> Answer<'static, ()>;
    fn commit(&self) -> Answer<'static, ()>;
    fn clear(&self) -> Answer<'static, ()>;
    fn recv(&self) -> Answer<'static, String>;
    fn close(&self) -> Answer<'static, ()>;
}

/// Streamed replies from Gemini, one at a time.
pub trait GenerateApi {
    /// contents is a JSON list of Content.
    fn start(&self, contents: String) -> Answer<'static, ()>;
    /// {"finish_reason", "parts"} as JSON, or None at the end of the reply.
    fn next(&self) -> Answer<'static, Option<String>>;
    /// Ends the reply, if one is being received.
    fn stop(&self) -> Answer<'static, ()>;
    fn close(&self) -> Answer<'static, ()>;
}

/// One Gemini Live session.
pub trait LiveApi {
    fn connect(&self, model: String, config: String) -> Answer<'static, ()>;
    fn send_audio(&self, pcm: Vec<u8>) -> Answer<'static, ()>;
    fn send_frame(&self, jpeg: Vec<u8>) -> Answer<'static, ()>;
    fn send_tool_response(&self, response: String, jpeg: Option<Vec<u8>>) -> Answer<'static, ()>;
    fn say(&self, text: String) -> Answer<'static, ()>;
    fn recv(&self) -> Answer<'static, String>;
    fn disconnect(&self) -> Answer<'static, ()>;
    fn close(&self) -> Answer<'static, ()>;
}

/// Bytes that arrive in Python as bytes, not as a list of numbers.
struct Bytes(Vec<u8>);

impl<'py> IntoPyObject<'py> for Bytes {
    type Target = PyBytes;
    type Output = Bound<'py, PyBytes>;
    type Error = std::convert::Infallible;

    fn into_pyobject(self, py: Python<'py>) -> Result<Self::Output, Self::Error> {
        Ok(PyBytes::new(py, &self.0))
    }
}

/// An object of one of the wrapper classes.
pub struct Wrapper(Py<PyAny>);

impl Wrapper {
    /// Loads the SDK behind the class, which can take a second or two.
    fn new(module: &str, class: &str, args: impl for<'py> PyCallArgs<'py>) -> Result<Self, SdkError> {
        start()?;
        Ok(Python::attach(|py| py.import(module)?.getattr(class)?.call1(args).map(|object| Self(object.unbind())))?)
    }

    pub fn responses(api_key: &str) -> Result<Self, SdkError> {
        Self::new("desksurf_sdk.openai_api", "Responses", (api_key,))
    }

    /// GPT-Live, whose events travel like those of the Responses API: as JSON over one WebSocket.
    pub fn gpt_live(api_key: &str) -> Result<Self, SdkError> {
        Self::new("desksurf_sdk.openai_api", "GptLive", (api_key,))
    }

    pub fn transcription(api_key: &str) -> Result<Self, SdkError> {
        Self::new("desksurf_sdk.openai_api", "Transcription", (api_key,))
    }

    pub fn generate(api_key: &str, model: &str, config: &str) -> Result<Self, SdkError> {
        Self::new("desksurf_sdk.gemini_api", "Generate", (api_key, model, config))
    }

    pub fn live(api_key: &str) -> Result<Self, SdkError> {
        Self::new("desksurf_sdk.gemini_api", "Live", (api_key,))
    }

    fn call<R: FromPython>(&self, method: &str, args: impl for<'py> PyCallArgs<'py>) -> Answer<'static, R> {
        call(&self.0, method, args)
    }
}

impl ResponsesApi for Wrapper {
    fn connect(&self) -> Answer<'static, ()> {
        self.call("connect", ())
    }
    fn send(&self, request: String) -> Answer<'static, ()> {
        self.call("send", (request,))
    }
    fn recv(&self) -> Answer<'static, String> {
        self.call("recv", ())
    }
    fn disconnect(&self) -> Answer<'static, ()> {
        self.call("disconnect", ())
    }
    fn close(&self) -> Answer<'static, ()> {
        self.call("close", ())
    }
}

impl TranscriptionApi for Wrapper {
    fn connect(&self, session: String) -> Answer<'static, ()> {
        self.call("connect", (session,))
    }
    fn append(&self, pcm: Vec<u8>) -> Answer<'static, ()> {
        self.call("append", (Bytes(pcm),))
    }
    fn commit(&self) -> Answer<'static, ()> {
        self.call("commit", ())
    }
    fn clear(&self) -> Answer<'static, ()> {
        self.call("clear", ())
    }
    fn recv(&self) -> Answer<'static, String> {
        self.call("recv", ())
    }
    fn close(&self) -> Answer<'static, ()> {
        self.call("close", ())
    }
}

impl GenerateApi for Wrapper {
    fn start(&self, contents: String) -> Answer<'static, ()> {
        self.call("start", (contents,))
    }
    fn next(&self) -> Answer<'static, Option<String>> {
        self.call("next", ())
    }
    fn stop(&self) -> Answer<'static, ()> {
        self.call("stop", ())
    }
    fn close(&self) -> Answer<'static, ()> {
        self.call("close", ())
    }
}

impl LiveApi for Wrapper {
    fn connect(&self, model: String, config: String) -> Answer<'static, ()> {
        self.call("connect", (model, config))
    }
    fn send_audio(&self, pcm: Vec<u8>) -> Answer<'static, ()> {
        self.call("send_audio", (Bytes(pcm),))
    }
    fn send_frame(&self, jpeg: Vec<u8>) -> Answer<'static, ()> {
        self.call("send_frame", (Bytes(jpeg),))
    }
    fn send_tool_response(&self, response: String, jpeg: Option<Vec<u8>>) -> Answer<'static, ()> {
        self.call("send_tool_response", (response, jpeg.map(Bytes)))
    }
    fn say(&self, text: String) -> Answer<'static, ()> {
        self.call("say", (text,))
    }
    fn recv(&self) -> Answer<'static, String> {
        self.call("recv", ())
    }
    fn disconnect(&self) -> Answer<'static, ()> {
        self.call("disconnect", ())
    }
    fn close(&self) -> Answer<'static, ()> {
        self.call("close", ())
    }
}
