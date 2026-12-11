//! # Real Crossterm Local Terminal Adapter
//!
//! Provides the production interactive [`LocalTerminal`] implementation wrapping standard I/O,
//! crossterm raw mode management, and terminal event streaming.

use std::{
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
};

use async_trait::async_trait;
use crossterm::event::{Event, EventStream};
use futures_util::Stream;
use tokio::io::AsyncWriteExt;

use super::{LocalTerminal, RawModeGuard};

/// Future yielding the next crossterm event from the active event stream,
/// or pending forever if no event stream is active.
struct EventStreamNext {
    stream: Arc<Mutex<Option<EventStream>>>,
}

impl Future for EventStreamNext {
    type Output = Option<Event>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut lock = match self.stream.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        let Some(stream) = lock.as_mut() else {
            return Poll::Pending;
        };
        match Pin::new(stream).poll_next(cx) {
            Poll::Ready(Some(Ok(event))) => Poll::Ready(Some(event)),
            Poll::Ready(Some(Err(err))) => {
                tracing::debug!("Terminal event stream error: {err}");
                *lock = None;
                Poll::Pending
            }
            Poll::Ready(None) => {
                *lock = None;
                Poll::Pending
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

/// Production [`LocalTerminal`] implementation wrapping local stdout, crossterm raw mode,
/// and an event stream whose lifecycle is strictly bound to active raw mode execution.
pub struct CrosstermTerminal {
    active_stream: Arc<Mutex<Option<EventStream>>>,
}

impl Default for CrosstermTerminal {
    fn default() -> Self {
        Self::new()
    }
}

impl CrosstermTerminal {
    /// Constructs a new crossterm local terminal adapter.
    pub fn new() -> Self {
        Self {
            active_stream: Arc::new(Mutex::new(None)),
        }
    }
}

#[async_trait]
impl LocalTerminal for CrosstermTerminal {
    fn is_interactive(&self) -> bool {
        true
    }

    fn size(&self) -> Option<(u16, u16)> {
        crossterm::terminal::size().ok()
    }

    fn enter_raw(&mut self) -> RawModeGuard {
        let stream_slot = self.active_stream.clone();
        let guard = RawModeGuard::with_cleanup(true, move || {
            if let Ok(mut lock) = stream_slot.lock() {
                *lock = None;
            }
        });
        if guard.is_enabled() {
            let stream = EventStream::new();
            if let Ok(mut lock) = self.active_stream.lock() {
                *lock = Some(stream);
            }
        }
        guard
    }

    async fn next_event(&mut self) -> Option<Event> {
        EventStreamNext {
            stream: self.active_stream.clone(),
        }
        .await
    }

    async fn write_output(&mut self, bytes: &[u8]) {
        let mut stdout = tokio::io::stdout();
        let _ = stdout.write_all(bytes).await;
        let _ = stdout.flush().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_crossterm_terminal_properties_and_stream_lifecycle() {
        let mut terminal = CrosstermTerminal::new();
        assert!(terminal.is_interactive());

        // Size query should not panic even in headless test environments
        let _ = terminal.size();

        // Before entering raw mode, no active stream
        assert!(terminal.active_stream.lock().unwrap().is_none());

        // Enter raw mode creates guard and instantiates stream when a TTY is available;
        // in headless environments (e.g., CI runners), it cleanly stays a no-op without panicking.
        {
            let mut guard = terminal.enter_raw();
            assert_eq!(terminal.active_stream.lock().unwrap().is_some(), guard.is_enabled());
            guard.disable();
            assert!(!guard.is_enabled());
            // Disabling guard drops active stream
            assert!(terminal.active_stream.lock().unwrap().is_none());
        }

        // Dropping guard also drops active stream
        {
            let guard = terminal.enter_raw();
            assert_eq!(terminal.active_stream.lock().unwrap().is_some(), guard.is_enabled());
        }
        assert!(terminal.active_stream.lock().unwrap().is_none());
    }
}
