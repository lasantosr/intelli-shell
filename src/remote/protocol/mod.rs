//! # Shell Integration & Delimitation Protocol (ANSI OSC 133 / OSC 1337)
//!
//! This module implements the headless protocol framing, escape-code decoders, and dynamic prompt
//! setup for remote command execution across POSIX shells.
//!
//! ## First Principles & Architectural Design Rationale
//!
//! Driving a remote shell programmatically while maintaining an interactive REPL requires solving two
//! core problems:
//! 1. **Command Completion Delimitation**: Knowing exactly when a submitted command has finished running, what its exit
//!    status (`$?`) was, and whether it changed the working directory (`$PWD`).
//! 2. **Zero-Impact Execution & Terminal Hygiene**: Achieving delimitation without polluting the remote user's shell
//!    history, mangling interactive tools (such as Atuin or Starship), or displaying visual "ghost prompt" artifacts to
//!    the end user.
//!
//! Rather than wrapping commands in synthetic scripts, `intelli-shell` adopts the industry-standard
//! **Shell Integration** architecture (FinalTerm / VS Code / iTerm2 ANSI OSC 133 / OSC 1337):
//! - **Prompt Hooks & Delimiters**: Configures `PROMPT_COMMAND` (Bash), `precmd_functions` (Zsh), prompt function
//!   (PowerShell), and dynamic `PS1` (minimal POSIX shells). Upon command completion, the hook evaluates the exit
//!   status (`$?`) and working directory (`$PWD`) and emits OSC 133 (`CommandFinished`) and OSC 1337 (`CurrentDir`)
//!   with a cryptographic session nonce.
//! - **Raw Command Submission**: User commands are submitted completely untampered (`format!("{command}\n")`). Because
//!   commands are executed directly, native history mechanisms (`.bash_history`, `.zsh_history`, `~/.ash_history`,
//!   `HISTCONTROL`) and third-party history managers (Atuin) function authentically.
//! - **Automatic Line Discipline Reset**: Executing `stty -echo` inside prompt hooks guarantees terminal discipline
//!   recovery whenever a prompt renders, automatically healing the terminal even if an interactive command (e.g.,
//!   `vim`, `less`, `fzf`) crashed or modified termios modes.
//!
//! ## Alternatives Considered & Design Tradeoffs
//!
//! - **Synthetic Command Wrapping (`history -s ...; echo __START__; cmd; echo __END__`) \[Rejected\]**:
//!   - *Rationale*: Pollutes remote shell history with internal delimiters, breaks `HISTCONTROL=ignorespace`, and
//!     mangles Atuin / Starship shell hooks by executing an artificial compound command.
//! - **Pre-Execution Hooks (`trap ... DEBUG` / `preexec`) \[Rejected\]**:
//!   - *Rationale*:
//!     1. Minimal POSIX shells (`/bin/sh`, `dash`, `busybox ash`) lack `preexec`, `trap ... DEBUG`, and
//!        `PROMPT_COMMAND`. Imposing pre-exec traps breaks Tier 2 shells completely.
//!     2. `intelli-shell` is the parent process driving the shell via `reedline` and already knows the command string
//!        and start timestamp locally. Only the command completion event is needed, which is universally accessible via
//!        standard `PS1` command substitution on all POSIX shells.
//!
//! ## Hook Behavior & Limitations
//!
//! Shell hooks (`PROMPT_COMMAND`, `precmd_functions`, `PS1`, `fish_prompt`, `prompt`) are installed once during session
//! setup. While `PROMPT_COMMAND` and `precmd_functions` are preserved/chained where supported, `PS1` and `fish_prompt`
//! are overwritten, and nothing automatically re-arms hooks if a user command sources an rc file or resets them.

pub mod handshake;
pub mod osc;

pub use handshake::{HandshakeParser, HandshakeResult, INIT_SENTINEL_END, INIT_SENTINEL_START};
pub use osc::{CPR_RESPONSE, DSR_QUERY, Osc133Decoder, PromptPhase, TerminalEvent, sanitize_telemetry_value};
