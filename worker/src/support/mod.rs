//! What every other module may use. Knows nothing of sessions, models or tools.

pub mod b64;
pub mod log;
pub mod pyjson;
#[cfg(test)]
pub(crate) mod testing;

use std::future::Future;
use std::pin::Pin;
use std::sync::{Mutex, MutexGuard};

/// A future of the session's own thread.
pub type LocalFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

// Nothing in this crate leaves shared data half-written when it panics.
pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}
