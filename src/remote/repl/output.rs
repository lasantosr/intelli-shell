//! REPL output abstraction decoupling stdout/stderr from process standard streams.

use std::{
    io::{self, Write},
    sync::{Arc, Mutex},
};

use crate::{config::Theme, format_error};

/// Decoupled output sink for REPL printing, formatting, and diagnostics.
pub struct ReplOutput {
    stdout: Box<dyn Write + Send>,
    stderr: Box<dyn Write + Send>,
}

impl Default for ReplOutput {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for ReplOutput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReplOutput").finish_non_exhaustive()
    }
}

/// Thread-safe in-memory buffer used to capture REPL output streams during testing.
pub type CapturedBuffer = Arc<Mutex<Vec<u8>>>;

impl ReplOutput {
    /// Creates a new `ReplOutput` writing directly to standard process stdout and stderr.
    pub fn new() -> Self {
        Self {
            stdout: Box::new(io::stdout()),
            stderr: Box::new(io::stderr()),
        }
    }

    /// Creates a `ReplOutput` writing to custom boxed writers.
    pub fn from_writers(stdout: Box<dyn Write + Send>, stderr: Box<dyn Write + Send>) -> Self {
        Self { stdout, stderr }
    }

    /// Creates a no-op `ReplOutput` discarding all output.
    pub(crate) fn sink() -> Self {
        Self {
            stdout: Box::new(io::sink()),
            stderr: Box::new(io::sink()),
        }
    }

    /// Creates a test `ReplOutput` capturing stdout and stderr into thread-safe memory buffers.
    pub fn new_captured() -> (Self, CapturedBuffer, CapturedBuffer) {
        let stdout_buf = Arc::new(Mutex::new(Vec::new()));
        let stderr_buf = Arc::new(Mutex::new(Vec::new()));

        let stdout_writer = SharedWriter(stdout_buf.clone());
        let stderr_writer = SharedWriter(stderr_buf.clone());

        (
            Self::from_writers(Box::new(stdout_writer), Box::new(stderr_writer)),
            stdout_buf,
            stderr_buf,
        )
    }

    /// Writes content to stdout without a trailing newline.
    pub fn print(&mut self, msg: impl std::fmt::Display) {
        let _ = write!(self.stdout, "{msg}");
    }

    /// Writes content to stdout followed by a newline.
    pub fn println(&mut self, msg: impl std::fmt::Display) {
        let _ = writeln!(self.stdout, "{msg}");
    }

    /// Writes content to stderr followed by a newline.
    pub fn eprintln(&mut self, msg: impl std::fmt::Display) {
        let _ = writeln!(self.stderr, "{msg}");
    }

    /// Writes a formatted error message to stderr.
    pub fn error(&mut self, theme: &Theme, msg: impl std::fmt::Display) {
        let _ = writeln!(self.stderr, "{}", format_error!(theme, "{msg}"));
    }

    /// Flushes both stdout and stderr streams.
    pub fn flush(&mut self) {
        let _ = self.stdout.flush();
        let _ = self.stderr.flush();
    }

    /// Returns a mutable reference to the underlying stdout writer.
    pub fn stdout_mut(&mut self) -> &mut (dyn Write + Send) {
        &mut *self.stdout
    }

    /// Returns a mutable reference to the underlying stderr writer.
    pub fn stderr_mut(&mut self) -> &mut (dyn Write + Send) {
        &mut *self.stderr
    }

    /// Clears the prompt area from the terminal display without leaking to process stdout.
    pub fn clear_prompt_area(&mut self, prompt_display: &str) {
        super::editor::clear_prompt_area(&mut self.stdout, prompt_display);
    }

    /// Clears the prompt and user buffer area from the terminal display without leaking to process stdout.
    pub fn clear_prompt_area_with_buffer(&mut self, prompt_display: &str, user_buf: &str, cursor_byte: usize) {
        super::editor::clear_prompt_area_with_buffer(&mut self.stdout, prompt_display, user_buf, cursor_byte);
    }

    /// Clears the prompt area and prints the prompt, optionally followed by an executed command line.
    pub fn print_prompt_and_command(&mut self, prompt_display: &str, cmd: Option<&str>) {
        super::editor::print_prompt_and_command(&mut self.stdout, prompt_display, cmd);
    }

    /// Prints the interrupt indicator (`^C\r\n`) to stdout and flushes.
    pub fn print_ctrl_c(&mut self) {
        let _ = crossterm::execute!(&mut self.stdout, crossterm::style::Print("^C\r\n"));
        let _ = self.stdout.flush();
    }

    /// Prints the EOF indicator (`exit\r\n`) to stdout and flushes.
    pub fn print_ctrl_d(&mut self) {
        let _ = crossterm::execute!(&mut self.stdout, crossterm::style::Print("exit\r\n"));
        let _ = self.stdout.flush();
    }
}

impl Write for ReplOutput {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.stdout.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stdout.flush()
    }
}

#[derive(Clone)]
struct SharedWriter(Arc<Mutex<Vec<u8>>>);

impl Write for SharedWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut guard = self.0.lock().map_err(|e| io::Error::other(e.to_string()))?;
        guard.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        let mut guard = self.0.lock().map_err(|e| io::Error::other(e.to_string()))?;
        guard.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_repl_output_captures_stdout_and_stderr() {
        let (mut output, stdout, stderr) = ReplOutput::new_captured();

        output.print("hello ");
        output.println("world");
        output.eprintln("warning message");
        output.flush();

        let out_str = String::from_utf8(stdout.lock().unwrap().clone()).unwrap();
        let err_str = String::from_utf8(stderr.lock().unwrap().clone()).unwrap();

        assert_eq!(out_str, "hello world\n");
        assert_eq!(err_str, "warning message\n");
    }

    #[test]
    fn test_repl_output_error_formatting() {
        let (mut output, _stdout, stderr) = ReplOutput::new_captured();
        let theme = Theme::default();

        output.error(&theme, "test failure");
        output.flush();

        let err_str = String::from_utf8(stderr.lock().unwrap().clone()).unwrap();
        assert!(err_str.contains("test failure"));
        assert!(err_str.contains("[Error] "));
    }

    #[test]
    fn test_repl_output_signal_escape_sequences_captured() {
        let (mut output, stdout, _stderr) = ReplOutput::new_captured();

        output.print_ctrl_c();
        output.print_ctrl_d();

        let out_str = String::from_utf8(stdout.lock().unwrap().clone()).unwrap();
        assert!(out_str.contains("^C\r\n"));
        assert!(out_str.contains("exit\r\n"));
    }

    #[test]
    fn test_repl_output_prompt_and_command_captured() {
        let (mut output, stdout, _stderr) = ReplOutput::new_captured();

        output.print_prompt_and_command("user@host:~$ ", Some("ls -la"));

        let out_str = String::from_utf8(stdout.lock().unwrap().clone()).unwrap();
        assert!(out_str.contains("user@host:~$ "));
        assert!(out_str.contains("ls -la\r\n"));
    }
}
