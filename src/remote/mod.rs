//! Remote session architecture and services.
//!
//! # Architecture Overview
//!
//! The remote subsystem provides an interactive REPL session over remote transports (such as SSH) with seamless TUI
//! integration. It is structured into three distinct layers:
//!
//! 1. **Transport Layer ([`transport`](crate::remote::transport))**:
//!    - Abstracts low-level process execution and pseudo-terminal (PTY) allocation.
//!    - Uses [`portable_pty`] for cross-platform PTY master/slave management (Unix PTYs and Windows ConPTY), enabling
//!      transparent mid-command terminal resizing (`SIGWINCH`), interactive curses/TUI support, and robust sub-process
//!      lifecycle control.
//!    - Multiplexes background queries over transport multiplexing (e.g. OpenSSH `ControlMaster` Unix domain sockets).
//!
//! 2. **Protocol Layer ([`protocol`](crate::remote::protocol))**:
//!    - Implements ANSI OSC 133 / OSC 1337 shell integration.
//!    - Configures shell hooks (`PROMPT_COMMAND` on Bash, `precmd_functions` on Zsh, prompt functions on PowerShell,
//!      and dynamic `PS1` on minimal POSIX shells) that act as an invisible delimiter emitting command completion
//!      status (`$?`) and working directory (`$PWD`) with cryptographic nonces without ghost prompts or terminal
//!      pollution.
//!    - Delivers raw, unmodified command execution to remote shells while maintaining remote history purity.
//!
//! 3. **Session Layer ([`session`](crate::remote::session))**:
//!    - Manages the interactive session lifecycle, environment probe handshakes, terminal raw mode RAII, and
//!      asynchronous event multiplexing across local crossterm events, signals, and remote PTY output streams.

#[cfg(feature = "remote")]
pub(crate) mod protocol;
#[cfg(feature = "remote")]
pub(crate) mod repl;
pub(crate) mod session;
pub(crate) mod shell;
#[cfg(feature = "remote")]
pub(crate) mod terminal;
#[cfg(test)]
pub(crate) mod testing;
#[cfg(feature = "remote")]
pub(crate) mod transport;

#[cfg(feature = "remote")]
pub use repl::RemoteRepl;
pub use session::{CommandCapture, NoopRemoteExecutor, RemoteContext, RemoteExecutor, RemotePathKind};
#[cfg(feature = "remote")]
pub use session::{ExecOptions, Ready, RemoteExecutionResult, RemoteSession, SessionTimeouts};
pub use shell::{RemoteShell, is_posix_compatible_shell};
#[cfg(feature = "remote")]
pub use terminal::{CrosstermTerminal, HeadlessTerminal, LocalTerminal};
#[cfg(feature = "remote")]
pub use transport::{SshConnectionSpec, connect_ssh_session, connect_ssh_session_with_terminal, spawn_ssh_session};
