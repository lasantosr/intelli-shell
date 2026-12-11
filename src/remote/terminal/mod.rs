//! # Terminal Abstraction, Input Encoding & Raw Mode Control
//!
//! Provides the local terminal port decoupling remote sessions from local process terminal state:
//! - [`LocalTerminal`]: Abstraction defining interactive vs. headless capabilities, dimension queries, raw mode guards,
//!   event streaming, and output sinking.
//! - [`CrosstermTerminal`]: Production implementation wrapping real terminal I/O and crossterm events.
//! - [`HeadlessTerminal`]: Headless implementation for non-interactive execution and output capturing.
//! - [`RawModeGuard`]: RAII guard ensuring raw terminal state and event streams are safely torn down.
//! - [`key_event_to_bytes`]: Translates crossterm [`KeyEvent`]s into ANSI VT input byte sequences.

pub mod crossterm;
pub mod headless;
pub mod vt;

use ::crossterm::{
    event::Event,
    terminal::{disable_raw_mode, enable_raw_mode},
};
use async_trait::async_trait;

pub use self::{crossterm::CrosstermTerminal, headless::HeadlessTerminal, vt::key_event_to_bytes};
use crate::errors::Result;

/// Narrow port decoupling remote session execution from host terminal I/O and process-level state.
#[async_trait]
pub trait LocalTerminal: Send {
    /// Returns true if the terminal supports interactive input and raw-mode rendering.
    fn is_interactive(&self) -> bool;

    /// Queries the current window dimensions `(cols, rows)`. Returns `None` in headless environments.
    fn size(&self) -> Option<(u16, u16)>;

    /// Enters terminal raw mode, returning an RAII guard that restores original terminal state on drop.
    fn enter_raw(&mut self) -> Result<RawModeGuard>;

    /// Awaits the next terminal input event, pending indefinitely if no event is available or stream is closed.
    async fn next_event(&mut self) -> Option<Event>;

    /// Sinks user-facing output bytes to the local terminal device or capture buffer.
    async fn write_output(&mut self, bytes: &[u8]);
}

/// RAII guard to safely manage raw terminal mode state and teardown callbacks.
pub struct RawModeGuard {
    enabled: bool,
    cleanup: Option<Box<dyn FnOnce() + Send>>,
}

impl RawModeGuard {
    /// Creates a raw mode guard, optionally enabling raw mode immediately.
    pub fn new(enable_now: bool) -> Result<Self> {
        if enable_now {
            enable_raw_mode()
                .map_err(|e| color_eyre::Report::from(e).wrap_err("Failed to enable terminal raw mode"))?;
        }
        Ok(Self {
            enabled: enable_now,
            cleanup: None,
        })
    }

    /// Creates a raw mode guard with an additional cleanup closure invoked when raw mode is disabled or dropped.
    pub fn with_cleanup(enable_now: bool, cleanup: impl FnOnce() + Send + 'static) -> Result<Self> {
        if enable_now {
            enable_raw_mode()
                .map_err(|e| color_eyre::Report::from(e).wrap_err("Failed to enable terminal raw mode"))?;
        }
        Ok(Self {
            enabled: enable_now,
            cleanup: Some(Box::new(cleanup)),
        })
    }

    /// Returns `true` if raw mode was successfully enabled and has not yet been disabled.
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Disables raw mode if currently enabled, and executes any pending cleanup callback.
    pub fn disable(&mut self) {
        if self.enabled {
            let _ = disable_raw_mode();
            self.enabled = false;
        }
        if let Some(cleanup) = self.cleanup.take() {
            cleanup();
        }
    }
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        self.disable();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    use super::*;

    #[test]
    fn test_raw_mode_guard_lifecycle() {
        let mut guard = RawModeGuard::new(false).unwrap();
        assert!(!guard.enabled);
        guard.disable();
        assert!(!guard.enabled);
    }

    #[test]
    fn test_raw_mode_guard_cleanup_called() {
        let cleaned_up = Arc::new(AtomicBool::new(false));
        let cleaned_up_clone = cleaned_up.clone();
        {
            let mut guard = RawModeGuard::with_cleanup(false, move || {
                cleaned_up_clone.store(true, Ordering::SeqCst);
            })
            .unwrap();
            guard.disable();
            assert!(cleaned_up.load(Ordering::SeqCst));
        }
    }

    #[test]
    fn test_raw_mode_guard_drop_triggers_cleanup() {
        let cleaned_up = Arc::new(AtomicBool::new(false));
        let cleaned_up_clone = cleaned_up.clone();
        {
            let _guard = RawModeGuard::with_cleanup(false, move || {
                cleaned_up_clone.store(true, Ordering::SeqCst);
            })
            .unwrap();
        }
        assert!(cleaned_up.load(Ordering::SeqCst));
    }
}
