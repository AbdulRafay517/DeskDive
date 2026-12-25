//! Sees and drives the desktop. Depends on no other module of this crate.

pub(crate) mod capture;
mod gate;
pub(crate) mod hooks;
pub(crate) mod input;
pub(crate) mod overlay;
pub(crate) mod system;
pub(crate) mod uia;
pub(crate) mod window;

use std::sync::Once;

use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};

static START: Once = Once::new();

type Step<'a> = (&'a dyn Fn() -> Result<(), String>, &'a dyn Fn() -> Result<(), String>);

// Runs each (start, stop) step in order; on failure, stops the steps already started, newest first.
fn start_all(steps: &[Step<'_>]) -> Result<(), String> {
    for (i, (start, _)) in steps.iter().enumerate() {
        if let Err(e) = start() {
            for (_, stop) in steps[..i].iter().rev() {
                let _ = stop();
            }
            return Err(e);
        }
    }
    Ok(())
}

pub(crate) fn start() -> Result<(), String> {
    START.call_once(|| {
        // Fails harmlessly if the host process already fixed its DPI context.
        // SAFETY: plain Win32 call with a constant context handle.
        let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    });
    start_all(&[
        (&hooks::start_hooks, &hooks::stop_hooks),
        (&capture::start_capture, &capture::stop_capture),
        (&overlay::start_overlay, &overlay::stop_overlay),
    ])
}

pub(crate) fn stop() -> Result<(), String> {
    input::finish_paste();
    overlay::stop_overlay().and(capture::stop_capture()).and(hooks::stop_hooks())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[test]
    fn start_all_rolls_back_started_steps() {
        let cell = RefCell::new(Vec::new());
        let log = &cell;
        let ok = |name: &'static str| move || -> Result<(), String> {
            log.borrow_mut().push(name);
            Ok(())
        };
        let fail = || -> Result<(), String> { Err("capture failed".into()) };
        let (a_start, a_stop, c_stop) = (ok("a+"), ok("a-"), ok("c-"));
        let (b_start, b_stop) = (ok("b+"), ok("b-"));
        let err = start_all(&[(&a_start, &a_stop), (&b_start, &b_stop), (&fail, &c_stop)]);
        assert_eq!(err, Err("capture failed".to_string()));
        assert_eq!(*cell.borrow(), ["a+", "b+", "b-", "a-"]);
    }
}
