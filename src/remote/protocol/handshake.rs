//! Handshake sentinel detection and shell environment probing.

pub use super::super::shell::{INIT_SENTINEL_END, INIT_SENTINEL_START};
use super::super::shell::{RemoteShell, ShellProbeToken};

/// Parsed metadata from the remote environment handshake
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HandshakeResult {
    pub user: String,
    pub host: String,
    pub cwd: String,
    pub shell: Option<String>,
    pub home: Option<String>,
}

/// Pure parser for handshake stream lines
#[derive(Clone, Default)]
pub struct HandshakeParser {
    verified_probe: bool,
    expected_token: Option<ShellProbeToken>,
    shell: Option<RemoteShell>,
    recording: bool,
    captured: Vec<String>,
    detected_shell: Option<RemoteShell>,
}

impl HandshakeParser {
    #[cfg(test)]
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a parser configured for the specific remote shell dialect
    pub fn for_shell(shell: &RemoteShell) -> Self {
        let has_precheck = shell.precheck_command().is_some();
        let expected_token = shell.expected_precheck_token();
        Self {
            verified_probe: !has_precheck,
            expected_token,
            shell: Some(shell.clone()),
            recording: false,
            captured: Vec::new(),
            detected_shell: None,
        }
    }

    /// Returns `true` if the shell compatibility probe or precheck has been verified
    pub fn is_probe_verified(&self) -> bool {
        self.verified_probe
    }

    /// Returns any remote shell specifically detected during compatibility probing
    pub fn detected_shell(&self) -> Option<RemoteShell> {
        self.detected_shell.clone()
    }

    /// Feeds a line received during initial handshake
    pub fn feed_line(&mut self, raw_line: &str) -> bool {
        let stripped = strip_ansi_escapes::strip_str(raw_line);
        let trimmed_line = stripped.trim_matches(['\r', '\n']);
        let line = trimmed_line.trim();

        let is_echo = self
            .shell
            .as_ref()
            .map_or_else(|| RemoteShell::is_handshake_echo(line), |s| s.is_command_echo(line));
        if is_echo {
            return false;
        }

        if self.recording {
            if Self::is_sentinel_line(line, INIT_SENTINEL_END) {
                self.recording = false;
                return true; // Finished handshake sentinels
            }
            if !trimmed_line.is_empty() {
                self.captured.push(trimmed_line.to_string());
            }
            return false;
        }

        if let Some(token) = self.expected_token {
            if token.matches_exact(line) {
                self.verified_probe = true;
                return false;
            }
        } else if RemoteShell::is_exact_probe_token(line) {
            self.verified_probe = true;
            return false;
        }

        if let Some(probe_result) = RemoteShell::parse_probe_line(line) {
            if let Some(detected) = probe_result {
                self.detected_shell = Some(detected);
                if self.expected_token.is_none() {
                    self.verified_probe = true;
                }
            }
            return false;
        }

        if Self::is_sentinel_line(line, INIT_SENTINEL_START) {
            self.recording = true;
            return false;
        }

        false
    }

    fn is_sentinel_line(line: &str, sentinel: &str) -> bool {
        line == sentinel
            || (line.ends_with(sentinel)
                && !line.contains('"')
                && !line.contains('\'')
                && !line.contains(';')
                && !line.contains("Write-Output")
                && !line.contains("echo "))
    }

    /// Evaluates the captured lines and returns the parsed metadata if valid
    pub fn finish(self) -> Result<HandshakeResult, &'static str> {
        if !self.verified_probe {
            return Err("remote shell precheck failed: unsupported shell or compatibility verification failed");
        }
        if self.captured.len() < 3 {
            return Err("incomplete shell environment metadata");
        }

        let user = self.captured[0].trim().to_string();
        let host = self.captured[1].trim().to_string();
        let cwd = if self.captured[2].is_empty() {
            "/".to_string()
        } else {
            self.captured[2].clone()
        };

        let shell = self
            .captured
            .get(3)
            .and_then(|s| RemoteShell::clean_shell_name(s))
            .or_else(|| self.detected_shell.as_ref().map(|d| d.name().to_string()));

        let home = self
            .captured
            .get(4)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        Ok(HandshakeResult {
            user,
            host,
            cwd,
            shell,
            home,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_handshake_parser_success() {
        let mut parser = HandshakeParser::new();
        assert!(!parser.feed_line("stty: standard input: Inappropriate ioctl for device"));
        assert!(!parser.feed_line("__POSIX_OK__"));
        assert!(!parser.feed_line(INIT_SENTINEL_START));
        assert!(!parser.feed_line("ubuntu"));
        assert!(!parser.feed_line("my-server"));
        assert!(!parser.feed_line("/home/ubuntu/app"));
        assert!(!parser.feed_line("/bin/bash"));
        assert!(parser.feed_line(INIT_SENTINEL_END));

        let res = parser.finish().unwrap();
        assert_eq!(
            res,
            HandshakeResult {
                user: "ubuntu".to_string(),
                host: "my-server".to_string(),
                cwd: "/home/ubuntu/app".to_string(),
                shell: Some("bash".to_string()),
                home: None,
            }
        );
    }

    #[test]
    fn test_handshake_parser_non_posix_failure() {
        let mut parser = HandshakeParser::new();
        assert!(!parser.feed_line(INIT_SENTINEL_START));
        assert!(!parser.feed_line("ubuntu"));
        assert!(!parser.feed_line("my-server"));
        assert!(!parser.feed_line("/home/ubuntu"));
        assert!(parser.feed_line(INIT_SENTINEL_END));

        let err = parser.finish().unwrap_err();
        assert_eq!(
            err,
            "remote shell precheck failed: unsupported shell or compatibility verification failed"
        );
    }

    #[test]
    fn test_handshake_parser_polyglot_probe_detection() {
        let mut parser = HandshakeParser::new();
        assert!(!parser.feed_line("__PROBE_START__"));
        assert!(!parser.feed_line("BASH:"));
        assert!(!parser.feed_line("ZSH:"));
        assert!(!parser.feed_line("FISH:3.7.0"));
        assert!(!parser.feed_line("PS:"));
        assert!(!parser.feed_line("__POSIX_OK__"));
        assert!(parser.is_probe_verified());
        assert_eq!(parser.detected_shell(), Some(RemoteShell::Fish));

        assert!(!parser.feed_line(INIT_SENTINEL_START));
        assert!(!parser.feed_line("ubuntu"));
        assert!(!parser.feed_line("remote-host"));
        assert!(!parser.feed_line("/home/ubuntu"));
        assert!(parser.feed_line(INIT_SENTINEL_END));

        let res = parser.finish().unwrap();
        assert_eq!(res.shell, Some("fish".to_string()));
    }

    #[test]
    fn test_handshake_parser_precheck_echo_rejection() {
        // 1. Bash: echoed precheck command must not verify probe
        let bash_shell = RemoteShell::Bash;
        let mut bash_parser = HandshakeParser::for_shell(&bash_shell);
        let bash_echo = bash_shell.precheck_command().unwrap();
        assert!(!bash_parser.feed_line(bash_echo.trim()));
        assert!(!bash_parser.is_probe_verified());
        // Real probe stdout line arrives
        assert!(!bash_parser.feed_line("__POSIX_OK__"));
        assert!(bash_parser.is_probe_verified());

        // 2. Fish: echoed precheck command must not verify probe
        let fish_shell = RemoteShell::Fish;
        let mut fish_parser = HandshakeParser::for_shell(&fish_shell);
        let fish_echo = fish_shell.precheck_command().unwrap();
        assert!(!fish_parser.feed_line(fish_echo.trim()));
        assert!(!fish_parser.is_probe_verified());
        // Real probe stdout line arrives
        assert!(!fish_parser.feed_line("__FISH_OK__"));
        assert!(fish_parser.is_probe_verified());

        // 3. PowerShellCore: echoed precheck command must not verify probe
        let pwsh_shell = RemoteShell::PowerShellCore;
        let mut pwsh_parser = HandshakeParser::for_shell(&pwsh_shell);
        let pwsh_echo = pwsh_shell.precheck_command().unwrap();
        assert!(!pwsh_parser.feed_line(pwsh_echo.trim()));
        assert!(!pwsh_parser.is_probe_verified());
        // Real probe stdout line arrives
        assert!(!pwsh_parser.feed_line("__PWSH_OK__"));
        assert!(pwsh_parser.is_probe_verified());

        // 4. Unknown: echoed precheck command must not verify probe or detect shell prematurely
        let unknown_shell = RemoteShell::Unknown("unknown".to_string());
        let mut unknown_parser = HandshakeParser::for_shell(&unknown_shell);
        let unknown_echo = unknown_shell.precheck_command().unwrap();
        assert!(!unknown_parser.feed_line(unknown_echo.trim()));
        assert!(!unknown_parser.is_probe_verified());
        assert_eq!(unknown_parser.detected_shell(), None);

        // Real polyglot probe stdout stream arrives line by line
        assert!(!unknown_parser.feed_line("__PROBE_START__"));
        assert!(!unknown_parser.is_probe_verified());
        assert_eq!(unknown_parser.detected_shell(), None);

        assert!(!unknown_parser.feed_line("BASH:"));
        assert!(!unknown_parser.is_probe_verified());
        assert_eq!(unknown_parser.detected_shell(), None);

        assert!(!unknown_parser.feed_line("ZSH:"));
        assert!(!unknown_parser.is_probe_verified());
        assert_eq!(unknown_parser.detected_shell(), None);

        assert!(!unknown_parser.feed_line("FISH:3.6.0"));
        assert!(unknown_parser.is_probe_verified());
        assert_eq!(unknown_parser.detected_shell(), Some(RemoteShell::Fish));

        assert!(!unknown_parser.feed_line("PS:"));
        assert!(unknown_parser.is_probe_verified());
        assert_eq!(unknown_parser.detected_shell(), Some(RemoteShell::Fish));

        assert!(!unknown_parser.feed_line("__POSIX_OK__"));
        assert!(unknown_parser.is_probe_verified());
        assert_eq!(unknown_parser.detected_shell(), Some(RemoteShell::Fish));
    }

    #[test]
    fn test_handshake_parser_preserves_cwd_whitespace() {
        let mut parser = HandshakeParser::new();
        assert!(!parser.feed_line("__POSIX_OK__"));
        assert!(!parser.feed_line(INIT_SENTINEL_START));
        assert!(!parser.feed_line("  ubuntu  "));
        assert!(!parser.feed_line("  my-server  "));
        assert!(!parser.feed_line("/tmp/dir with trailing space \r\n"));
        assert!(!parser.feed_line("bash"));
        assert!(parser.feed_line(INIT_SENTINEL_END));

        let res = parser.finish().expect("Handshake should succeed");
        assert_eq!(res.user, "ubuntu");
        assert_eq!(res.host, "my-server");
        assert_eq!(res.cwd, "/tmp/dir with trailing space ");
        assert_eq!(res.shell, Some("bash".to_string()));
    }

    #[test]
    fn test_handshake_parser_polyglot_powershell_detection() {
        let unknown_shell = RemoteShell::Unknown("sh".to_string());
        let mut parser = HandshakeParser::for_shell(&unknown_shell);

        assert!(!parser.feed_line("__PROBE_START__"));
        assert!(!parser.feed_line("BASH:"));
        assert!(!parser.feed_line("ZSH:"));
        assert!(!parser.feed_line("FISH:"));
        assert!(!parser.feed_line("PS:System.Collections.Hashtable"));
        assert!(parser.is_probe_verified());
        assert_eq!(parser.detected_shell(), Some(RemoteShell::PowerShellCore));

        assert!(!parser.feed_line(INIT_SENTINEL_START));
        assert!(!parser.feed_line("alice"));
        assert!(!parser.feed_line("win-host"));
        assert!(!parser.feed_line("C:\\Users\\alice"));
        assert!(parser.feed_line(INIT_SENTINEL_END));

        let res = parser.finish().expect("PowerShell polyglot probe should succeed");
        assert_eq!(res.shell, Some("pwsh".to_string()));
    }

    #[test]
    fn test_handshake_parser_ignores_unexpanded_probe_vars() {
        let unknown_shell = RemoteShell::Unknown("sh".to_string());
        let mut parser = HandshakeParser::for_shell(&unknown_shell);

        assert!(!parser.feed_line("__PROBE_START__"));
        assert!(!parser.feed_line("BASH:$BASH_VERSION"));
        assert!(!parser.feed_line("ZSH:$ZSH_VERSION"));
        assert!(!parser.feed_line("FISH:$FISH_VERSION"));
        assert!(!parser.feed_line("PS:$PSVersionTable"));
        assert!(!parser.is_probe_verified());
        assert_eq!(parser.detected_shell(), None);
    }

    #[test]
    fn test_handshake_parser_ignores_prompt_prefixed_and_wrapped_powershell_echoes() {
        let pwsh = RemoteShell::PowerShellCore;
        let mut parser = HandshakeParser::for_shell(&pwsh);

        // Prompt-prefixed precheck echo and actual token
        assert!(!parser.feed_line("PS C:\\Users\\alice> Write-Output ('__PWSH_' + 'OK__')"));
        assert!(!parser.feed_line("__PWSH_OK__"));
        assert!(parser.is_probe_verified());

        // Prompt-prefixed and wrapped init command echoes (both split and unsplit forms)
        let init_cmd = pwsh.handshake_init_command(INIT_SENTINEL_START, INIT_SENTINEL_END);
        let prompted_echo = format!("PS C:\\Users\\alice> {}", init_cmd.trim());
        assert!(!parser.feed_line(&prompted_echo));
        assert!(!parser.feed_line("PS C:\\Users\\alice> Write-Output \"__INTELLI_SHELL_INIT_START__\"; whoami;"));
        // Wrapped fragment containing literal sentinel with quote/semicolon
        assert!(!parser.feed_line("Write-Output \"__INTELLI_SHELL_INIT_START__\";"));

        // Actual init output
        assert!(!parser.feed_line(INIT_SENTINEL_START));
        assert!(!parser.feed_line("alice"));
        assert!(!parser.feed_line("win-host"));
        assert!(!parser.feed_line("C:\\Users\\alice"));
        assert!(!parser.feed_line("powershell"));
        assert!(parser.feed_line(INIT_SENTINEL_END));

        let res = parser.finish().expect("Handshake should succeed cleanly");
        assert_eq!(
            res,
            HandshakeResult {
                user: "alice".to_string(),
                host: "win-host".to_string(),
                cwd: "C:\\Users\\alice".to_string(),
                shell: Some("powershell".to_string()),
                home: None,
            }
        );
    }

    #[test]
    fn test_handshake_parser_strips_ansi_csi_sequences() {
        let mut parser = HandshakeParser::new();

        // Probe token wrapped in CSI color codes
        assert!(!parser.feed_line("\x1b[1;32m__POSIX_OK__\x1b[0m"));
        assert!(parser.is_probe_verified());

        // Start sentinel preceded by CSI containing ';' (SGR) and bracketed paste mode
        assert!(!parser.feed_line(&format!("\x1b[1;32m\x1b[?2004h{INIT_SENTINEL_START}")));

        // CSI-only noise line during recording should be ignored
        assert!(!parser.feed_line("\x1b[?2004l\r\n"));

        // Captured metadata fields polluted with CSI sequences
        assert!(!parser.feed_line("\x1b[36mubuntu\x1b[0m"));
        assert!(!parser.feed_line("\x1b[1;33mmy-server\x1b[0m"));
        assert!(!parser.feed_line("\x1b[38;5;42m/home/ubuntu/app\x1b[0m"));
        assert!(!parser.feed_line("\x1b[32m/bin/zsh\x1b[0m"));

        // End sentinel followed by trailing CSI sequences (SGR, bracketed paste, cursor move)
        assert!(parser.feed_line(&format!("{INIT_SENTINEL_END}\x1b[0m\x1b[?2004l\x1b[1;1H")));

        let res = parser.finish().expect("Handshake with CSI sequences should succeed");
        assert_eq!(
            res,
            HandshakeResult {
                user: "ubuntu".to_string(),
                host: "my-server".to_string(),
                cwd: "/home/ubuntu/app".to_string(),
                shell: Some("zsh".to_string()),
                home: None,
            }
        );
    }

    #[test]
    fn test_handshake_parser_strips_csi_with_semicolon_on_prompt_prefixed_sentinel() {
        let mut parser = HandshakeParser::new();

        assert!(!parser.feed_line("__POSIX_OK__"));
        assert!(!parser.feed_line(&format!("user@host:~$ \x1b[1;34m{INIT_SENTINEL_START}\x1b[0m")));
        assert!(!parser.feed_line("ubuntu"));
        assert!(!parser.feed_line("my-server"));
        assert!(!parser.feed_line("/home/ubuntu"));
        assert!(!parser.feed_line("bash"));
        assert!(parser.feed_line(&format!("{INIT_SENTINEL_END}\x1b[0;0m")));

        let res = parser
            .finish()
            .expect("Prompt-prefixed sentinel with CSI should succeed");
        assert_eq!(
            res,
            HandshakeResult {
                user: "ubuntu".to_string(),
                host: "my-server".to_string(),
                cwd: "/home/ubuntu".to_string(),
                shell: Some("bash".to_string()),
                home: None,
            }
        );
    }

    #[test]
    fn test_handshake_parser_rejects_wrapped_polyglot_probe_at_every_split() {
        let unknown_shell = RemoteShell::Unknown("sh".to_string());
        let probe = unknown_shell.precheck_command().unwrap();
        let echoed = format!("ubuntu@prod-server:~/work$ {}", probe.trim());

        // Test splitting the echoed polyglot probe at every possible character boundary
        // (simulating arbitrary terminal column widths and prompt lengths).
        for split in 1..echoed.len() {
            if !echoed.is_char_boundary(split) {
                continue;
            }
            let (first, second) = echoed.split_at(split);
            let mut parser = HandshakeParser::for_shell(&unknown_shell);
            assert!(!parser.feed_line(first));
            assert!(!parser.feed_line(second));
            assert!(
                !parser.is_probe_verified(),
                "Split at {split} falsely verified probe: first={first:?}, second={second:?}"
            );
            assert_eq!(
                parser.detected_shell(),
                None,
                "Split at {split} falsely detected shell: first={first:?}, second={second:?}"
            );
        }

        // Also test realistic 80-column 3-line wrapping followed by real Bash output
        let mut parser = HandshakeParser::for_shell(&unknown_shell);
        for chunk in echoed.as_bytes().chunks(80) {
            let line = std::str::from_utf8(chunk).unwrap();
            assert!(!parser.feed_line(line));
            assert!(!parser.is_probe_verified());
            assert_eq!(parser.detected_shell(), None);
        }

        assert!(!parser.feed_line("__PROBE_START__"));
        assert!(!parser.feed_line("BASH:5.2.21(1)-release"));
        assert!(parser.is_probe_verified());
        assert_eq!(parser.detected_shell(), Some(RemoteShell::Bash));
    }

    #[test]
    fn test_handshake_ignores_motd_containing_probe_token() {
        let mut bash_parser = HandshakeParser::for_shell(&RemoteShell::Bash);
        assert!(!bash_parser.feed_line("MOTD: ignore __POSIX_OK__ in banner"));
        assert!(!bash_parser.is_probe_verified());
        assert!(!bash_parser.feed_line("  __POSIX_OK__  "));
        assert!(bash_parser.is_probe_verified());

        let mut unknown_parser = HandshakeParser::for_shell(&RemoteShell::Unknown("sh".to_string()));
        assert!(!unknown_parser.feed_line("Welcome banner mentioning __FISH_OK__"));
        assert!(!unknown_parser.is_probe_verified());
        assert!(!unknown_parser.feed_line("__POSIX_OK__"));
        assert!(unknown_parser.is_probe_verified());
    }
}
