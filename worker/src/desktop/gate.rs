pub const ESC_DOUBLE_MS: u64 = 400;
pub const USER_GRACE_MS: u64 = 1500;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateEvent {
    Cancel,
    UserTookOver,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockReason {
    Cancelled,
    UserActive,
    UserControl,
}

impl BlockReason {
    #[allow(dead_code)] // consumed by the input task
    pub fn as_str(&self) -> &'static str {
        match self {
            BlockReason::Cancelled => "cancelled",
            BlockReason::UserActive => "user_active",
            BlockReason::UserControl => "user_control",
        }
    }
}

#[derive(Debug, Default)]
pub struct Gate {
    cancelled: bool,
    blocked_until: u64,
    last_escape: Option<u64>,
    user_control: bool,
}

impl Gate {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn on_key(&mut self, is_escape: bool, injected: bool, now_ms: u64) -> Option<GateEvent> {
        if injected {
            return None;
        }
        if is_escape {
            let double = self
                .last_escape
                .is_some_and(|t| now_ms.saturating_sub(t) <= ESC_DOUBLE_MS);
            if double {
                self.last_escape = None;
                if !self.cancelled {
                    self.cancelled = true;
                    return Some(GateEvent::Cancel);
                }
                return None;
            }
            self.last_escape = Some(now_ms);
        }
        self.user_activity(now_ms)
    }

    pub fn on_mouse(&mut self, injected: bool, now_ms: u64) -> Option<GateEvent> {
        if injected {
            return None;
        }
        self.user_activity(now_ms)
    }

    pub fn check(&self, now_ms: u64) -> Result<(), BlockReason> {
        if self.user_control {
            Err(BlockReason::UserControl)
        } else if self.cancelled {
            Err(BlockReason::Cancelled)
        } else if now_ms < self.blocked_until {
            Err(BlockReason::UserActive)
        } else {
            Ok(())
        }
    }

    pub fn reset(&mut self) {
        *self = Self { user_control: self.user_control, ..Self::default() };
    }

    pub fn set_agent_control(&mut self, enabled: bool) {
        self.user_control = !enabled;
        self.reset();
    }

    fn user_activity(&mut self, now_ms: u64) -> Option<GateEvent> {
        let was_active = now_ms < self.blocked_until;
        self.blocked_until = now_ms + USER_GRACE_MS;
        (!was_active).then_some(GateEvent::UserTookOver)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test] fn injected_input_never_blocks() { let mut g = Gate::new(); assert!(g.on_mouse(true, 0).is_none()); assert!(g.check(1).is_ok()); }
    #[test] fn user_mouse_blocks_for_grace() { let mut g = Gate::new(); assert!(matches!(g.on_mouse(false, 100), Some(GateEvent::UserTookOver))); assert!(matches!(g.check(1599), Err(BlockReason::UserActive))); assert!(g.check(1600).is_ok()); }
    #[test] fn took_over_fires_once_per_block() { let mut g = Gate::new(); g.on_mouse(false, 0); assert!(g.on_mouse(false, 10).is_none()); }
    #[test] fn double_escape_cancels() { let mut g = Gate::new(); g.on_key(true, false, 0); assert!(matches!(g.on_key(true, false, 400), Some(GateEvent::Cancel))); assert!(matches!(g.check(10_000), Err(BlockReason::Cancelled))); }
    #[test] fn slow_escapes_do_not_cancel() { let mut g = Gate::new(); g.on_key(true, false, 0); assert!(!matches!(g.on_key(true, false, 401), Some(GateEvent::Cancel))); }
    #[test] fn reset_clears_cancel() { let mut g = Gate::new(); g.on_key(true, false, 0); g.on_key(true, false, 1); g.reset(); assert!(g.check(5).is_ok()); }
    #[test]
    fn reset_does_not_clear_user_control() {
        let mut gate = Gate::new();
        gate.set_agent_control(false);
        gate.reset();
        assert_eq!(gate.check(10_000), Err(BlockReason::UserControl));
        gate.set_agent_control(true);
        assert!(gate.check(10_000).is_ok());
    }

    #[test] fn reason_strings() { assert_eq!(BlockReason::Cancelled.as_str(), "cancelled"); assert_eq!(BlockReason::UserActive.as_str(), "user_active"); }
}
