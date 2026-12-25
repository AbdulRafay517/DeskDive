//! The DeskSurf worker: everything between the Windows app and the model.

use std::sync::{Mutex, MutexGuard};

pub mod log;
pub mod pyjson;
pub mod settings;
#[cfg(test)]
mod testing;

// Nothing in this crate leaves shared data half-written when it panics.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}
