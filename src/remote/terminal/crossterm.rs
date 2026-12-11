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

    fn attach_slot<T: Send + 'static>(
        slot: &Arc<Mutex<Option<T>>>,
        enable_raw: bool,
        make_value: impl FnOnce() -> T,
    ) -> Result<RawModeGuard> {
        let slot_clone = slot.clone();
        let guard = RawModeGuard::with_cleanup(enable_raw, move || {
            if let Ok(mut lock) = slot_clone.lock() {
                *lock = None;
            }
        })?;
        let value = make_value();
        if let Ok(mut lock) = slot.lock() {
            *lock = Some(value);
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
        Self::attach_slot(&self.active_stream, true, EventStream::new)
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

        // Verify slot attach/detach lifecycle unconditionally without requiring a TTY
        // (EventStream::new() panics with "reader source not set" in headless CI).
        let slot = Arc::new(Mutex::new(None));
        {
            let mut guard = CrosstermTerminal::attach_slot(&slot, false, || ()).unwrap();
            assert!(slot.lock().unwrap().is_some());
            guard.disable();
            assert!(!guard.is_enabled());
            assert!(slot.lock().unwrap().is_none());
        }
        {
            let _guard = CrosstermTerminal::attach_slot(&slot, false, || ()).unwrap();
            assert!(slot.lock().unwrap().is_some());
        }
        assert!(slot.lock().unwrap().is_none());

        // When a TTY is available, also verify enter_raw attaches/detaches the real EventStream.
        let mut terminal = CrosstermTerminal::new();
        if let Ok(mut guard) = terminal.enter_raw() {
            assert!(terminal.active_stream.lock().unwrap().is_some());
            guard.disable();
            assert!(!guard.is_enabled());
            assert!(terminal.active_stream.lock().unwrap().is_none());
        }
        assert!(terminal.active_stream.lock().unwrap().is_none());
    }
}
