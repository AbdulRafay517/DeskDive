//! The DeskSurf worker: everything between the Windows app and the model.
//!
//! Each module uses only the ones after it: protocol, session, voice, model, tools, support, desktop.
//! `settings` is plain data that any of them may read.

mod desktop;
pub mod model;
pub mod protocol;
pub mod session;
pub mod settings;
pub mod support;
pub mod tools;
pub mod voice;

pub use desktop::system::take_stdio;
