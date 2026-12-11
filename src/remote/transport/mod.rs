//! # Remote Transport Architecture
//!
//! This module defines the transport layer responsible for establishing and driving interactive
//! communication sessions with remote execution environments (such as OpenSSH hosts).
//!
//! ## First Principles & Architectural Design Rationale
//!
//! Driving an interactive remote shell requires precise terminal semantics:
//! 1. **Terminal Line Discipline & Keystroke Fidelity**: Interactive CLI programs (`vim`, `less`, `htop`, `fzf`) expect
//!    raw key events, escape sequences, and terminal control modes without interference from local line-buffering.
//! 2. **Dynamic Window Dimension Propagation**: When an end-user resizes their local terminal window, the remote shell
//!    and running child processes must receive OS window-change notifications (`SIGWINCH` on POSIX systems,
//!    `ResizePseudoConsole` on Windows) so full-screen TUI applications recompute layouts without rendering artifacts
//!    or line wrapping issues.
//!
//! To achieve this, the transport layer couples the local process to a genuine pseudo-terminal (PTY)
//! master/slave pair. OpenSSH runs attached to the slave PTY; when `RemoteTransport::resize` is invoked,
//! resizing the local master PTY automatically prompts OpenSSH to negotiate remote terminal window resize
//! packets across the wire.
//!
//! ## Alternatives Considered & Design Tradeoffs
//!
//! - **Anonymous Piped I/O (`Stdio::piped()`) \[Rejected\]**:
//!   - *Rationale*: Standard OS pipes carry unstructured byte streams but lack terminal line discipline and window
//!     dimension metadata. Resizing the client terminal cannot signal the remote child process, leaving full-screen TUI
//!     tools with frozen rows/columns.
//! - **Platform-Specific Syscalls (`openpty` + `AsyncFd` on Unix, Win32 threads on Windows) \[Rejected\]**:
//!   - *Rationale*: Hand-rolling OS-specific PTY primitives creates significant code duplication, divergent concurrency
//!     behaviors, and high maintenance burden across Linux, macOS, and Windows.
//! - **Cross-Platform PTY Abstraction via `portable-pty` \[Selected\]**:
//!   - *Tradeoff*: Pulls in `portable-pty` as a platform abstraction dependency in exchange for battle-tested ConPTY
//!     support on Windows, POSIX `openpty` fidelity on Unix, and uniform cancellation-safe asynchronous streaming via
//!     Tokio channels.

use async_trait::async_trait;

#[cfg(feature = "remote")]
pub mod ssh;

#[cfg(feature = "remote")]
pub use ssh::{SshConnectionSpec, connect_ssh_session, connect_ssh_session_with_terminal, spawn_ssh_session};

/// Default timeout for background / multiplexed remote commands
pub const REMOTE_COMMAND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Transport-agnostic process exit status.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TransportExitStatus {
    pub exit_code: u32,
}

impl TransportExitStatus {
    pub const fn new(exit_code: u32) -> Self {
        Self { exit_code }
    }

    pub const fn success(&self) -> bool {
        self.exit_code == 0
    }
}

impl std::fmt::Display for TransportExitStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "exit code {}", self.exit_code)
    }
}

/// Abstraction for communicating with a remote shell environment
#[async_trait]
pub trait RemoteTransport: Send + Sync {
    /// Writes raw bytes to the interactive session stdin
    async fn write_input(&mut self, data: &[u8]) -> crate::errors::Result<()>;

    /// Flushes the interactive session stdin
    async fn flush_input(&mut self) -> crate::errors::Result<()>;

    /// Convenience helper that writes bytes to stdin and immediately flushes the input stream.
    async fn send(&mut self, data: &[u8]) -> crate::errors::Result<()> {
        self.write_input(data).await?;
        self.flush_input().await
    }

    /// Reads raw bytes from the interactive session stdout.
    ///
    /// # Cancel Safety
    /// This method is cancellation-safe: dropping or cancelling the returned future
    /// before it completes will not lose data or corrupt internal buffers, as underlying
    /// reads pull from a Tokio channel receiver or async buffer without partial consumption.
    async fn read_output(&mut self, buf: &mut [u8]) -> crate::errors::Result<usize>;

    /// Sends an interrupt signal (`\x03`, Ctrl-C) down the interactive channel.
    async fn send_interrupt(&mut self) -> crate::errors::Result<()> {
        self.send(b"\x03").await
    }

    /// Resizes the remote PTY window dimensions.
    ///
    /// # Receiver Mutability
    /// Takes `&self` because PTY resize operations are thread-safe and re-entrant: resizing
    /// performs an OS-level `ioctl(TIOCSWINSZ)` or calls Win32 `ResizePseudoConsole` on an
    /// underlying OS handle or mutex-guarded PTY reference without mutating the logical state
    /// of the transport.
    fn resize(&self, cols: u16, rows: u16) -> crate::errors::Result<()>;

    /// Checks if the underlying process is still alive, returning exit status if terminated.
    ///
    /// # Receiver Mutability
    /// Takes `&mut self` because querying or harvesting child process status modifies internal
    /// transport state (such as latching a terminated status or calling non-const OS wait primitives
    /// on the child handle).
    fn try_wait(&mut self) -> Option<TransportExitStatus>;

    /// Drains any pending unread output currently buffered in the transport.
    fn drain_pending_output(&mut self);

    /// Checks whether the interactive session's pre-authentication readiness barrier has been satisfied.
    ///
    /// Transports requiring an asynchronous pre-authentication negotiation or out-of-band readiness signaling
    /// override this method to report when the interactive stream is ready for handshake exchange.
    /// Default implementation returns `true` (immediately ready).
    async fn poll_auth_ready(&mut self) -> bool {
        true
    }

    /// Checks whether the transport connection has been established to the remote target.
    ///
    /// Used during handshake error attribution to distinguish between connection establishment failures
    /// (e.g. host unreachable, port closed, bad transport credentials) and shell initialization failures
    /// (where the transport connected but the remote shell was unresponsive or incompatible).
    /// Default implementation returns `true`.
    async fn is_connection_established(&self) -> bool {
        true
    }

    /// Returns `true` if a diagnostic transcript line is transport-specific noise (e.g. host key confirmation warnings,
    /// transport banners) that should be omitted when reporting user-facing errors.
    /// Default implementation returns `false` (no filtering).
    fn is_diagnostic_noise(&self, _line: &str) -> bool {
        false
    }

    /// Checks whether the transport is currently blocked on a prompt that requires interactive user confirmation
    /// (such as a host key verification prompt), returning a descriptive error reason if so.
    ///
    /// Used in non-interactive mode to fail fast instead of waiting for the pre-authentication timeout.
    /// Default implementation returns `None`.
    fn interactive_confirmation_required(&self, _transcript: &[u8]) -> Option<&'static str> {
        None
    }
}
