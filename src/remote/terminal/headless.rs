//! # Headless Local Terminal Implementation
//!
//! Provides a headless (non-interactive, capture-capable) implementation of [`LocalTerminal`].

use std::sync::Arc;

use async_trait::async_trait;
use crossterm::event::Event;
use tokio::sync::Mutex as TokioMutex;

use super::{LocalTerminal, RawModeGuard};
use crate::errors::Result;

/// Non-interactive [`LocalTerminal`] implementation that performs no raw mode operations,
/// yields no keyboard events (pending indefinitely), and routes output to an optional in-memory capture buffer.
pub struct HeadlessTerminal {
    capture: Option<Arc<TokioMutex<Vec<u8>>>>,
    size: Option<(u16, u16)>,
}

impl Default for HeadlessTerminal {
    fn default() -> Self {
        Self::new()
    }
}

impl HeadlessTerminal {
    /// Constructs a headless terminal with no capture buffer and no dimensions.
    pub fn new() -> Self {
        Self {
            capture: None,
            size: None,
        }
    }

    /// Constructs a headless terminal that captures all written bytes into a shared buffer.
    pub fn with_capture(capture: Arc<TokioMutex<Vec<u8>>>) -> Self {
        Self {
            capture: Some(capture),
            size: None,
        }
    }

    /// Configures the reported dimensions of the headless terminal.
    pub fn with_size(mut self, cols: u16, rows: u16) -> Self {
        self.size = Some((cols, rows));
        self
    }
}

#[async_trait]
impl LocalTerminal for HeadlessTerminal {
    fn is_interactive(&self) -> bool {
        false
    }

    fn size(&self) -> Option<(u16, u16)> {
        self.size
    }

    fn enter_raw(&mut self) -> Result<RawModeGuard> {
        RawModeGuard::new(false)
    }

    async fn next_event(&mut self) -> Option<Event> {
        futures_util::future::pending().await
    }

    async fn write_output(&mut self, bytes: &[u8]) {
        if let Some(ref capture) = self.capture {
            let mut lock = capture.lock().await;
            lock.extend_from_slice(bytes);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_headless_terminal_lifecycle() {
        let capture = Arc::new(TokioMutex::new(Vec::new()));
        let mut term = HeadlessTerminal::with_capture(capture.clone()).with_size(80, 24);

        assert!(!term.is_interactive());
        assert_eq!(term.size(), Some((80, 24)));

        let mut guard = term.enter_raw().unwrap();
        guard.disable();

        term.write_output(b"hello world").await;
        assert_eq!(*capture.lock().await, b"hello world");
    }
}
