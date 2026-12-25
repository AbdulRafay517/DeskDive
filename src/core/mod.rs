//! The DeskSurf worker: everything between the Windows app and the model.

use std::sync::{Mutex, MutexGuard};

pub mod agent;
pub mod audio;
pub mod brain;
pub mod browser;
pub mod control;
pub mod desk;
pub mod dispatch;
pub mod ear;
pub mod live;
pub mod log;
pub mod overlay_host;
pub mod prompt;
pub mod protocol;
pub mod pyjson;
pub mod registry;
pub mod sdk;
pub mod session;
pub mod settings;
#[cfg(test)]
mod testing;

// Nothing in this crate leaves shared data half-written when it panics.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}
