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
use crate::errors::Result;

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
                Poll::Ready(None)
            }
            Poll::Ready(None) => {
                *lock = None;
                Poll::Ready(None)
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

    fn attach_stream(&self, enable_raw: bool) -> Result<RawModeGuard> {
        let stream_slot = self.active_stream.clone();
        let guard = RawModeGuard::with_cleanup(enable_raw, move || {
            if let Ok(mut lock) = stream_slot.lock() {
                *lock = None;
            }
        })?;
        let stream = EventStream::new();
        if let Ok(mut lock) = self.active_stream.lock() {
            *lock = Some(stream);
        }
        Ok(guard)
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

    fn enter_raw(&mut self) -> Result<RawModeGuard> {
        self.attach_stream(true)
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
        let terminal = CrosstermTerminal::new();
        assert!(terminal.is_interactive());

        // Size query should not panic even in headless test environments
        let _ = terminal.size();

        // Before entering raw mode, no active stream
        assert!(terminal.active_stream.lock().unwrap().is_none());

        // Verify stream attach/detach lifecycle unconditionally (without requiring a TTY).
        {
            let mut guard = terminal.attach_stream(false).unwrap();
            assert!(terminal.active_stream.lock().unwrap().is_some());
            guard.disable();
            assert!(!guard.is_enabled());
            assert!(terminal.active_stream.lock().unwrap().is_none());
        }

        // Dropping guard also drops active stream.
        {
            let _guard = terminal.attach_stream(false).unwrap();
            assert!(terminal.active_stream.lock().unwrap().is_some());
        }
        assert!(terminal.active_stream.lock().unwrap().is_none());
    }
}
