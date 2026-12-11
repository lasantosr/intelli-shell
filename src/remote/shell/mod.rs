//! # Remote Shell Abstraction & Families
//!
//! Provides type-safe abstractions for remote shell environments, grouping supported shells into
//! recognized families (`Bash`, `Zsh`, `Fish`, `PowerShell`, `KnownPosix`, and `Unknown`) to configure
//! shell integration, precheck verification, prompt sentinels, and history preservation cleanly and modularly.
//! Known unsupported shells (e.g. `nu`, `tcsh`, `csh`) are rejected at parse time.

pub mod fish;
pub mod posix;
pub mod powershell;

use strum::{AsRefStr, Display, VariantArray};

use crate::{
    config::{RemoteElementConfig, is_valid_token_identifier},
    errors::UserFacingError,
};

/// Sentinels used to frame environment metadata during remote session handshake.
pub const INIT_SENTINEL_START: &str = "__INTELLI_SHELL_INIT_START__";
pub const INIT_SENTINEL_END: &str = "__INTELLI_SHELL_INIT_END__";

/// Checks whether a trimmed handshake line is a common `stty` command echo.
pub(super) fn is_common_stty_echo(trimmed: &str) -> bool {
    trimmed.starts_with("stty ")
        || trimmed.starts_with("stty\t")
        || trimmed == "stty"
        || trimmed.contains("stty cols")
        || trimmed.contains("stty -echo")
}

/// Splits a sentinel string at its midpoint on a UTF-8 char boundary so echoed commands never contain the literal
/// token.
pub(super) fn split_sentinel(s: &str) -> (&str, &str) {
    let mut mid = s.len() / 2;
    while !s.is_char_boundary(mid) {
        mid -= 1;
    }
    s.split_at(mid)
}

/// Checks whether a trimmed handshake line contains either the full or midpoint-split init sentinels.
pub(super) fn contains_init_sentinel(trimmed: &str) -> bool {
    let (s1, s2) = split_sentinel(INIT_SENTINEL_START);
    let (e1, e2) = split_sentinel(INIT_SENTINEL_END);
    trimmed.contains(INIT_SENTINEL_START)
        || trimmed.contains(INIT_SENTINEL_END)
        || (trimmed.contains(s1) && trimmed.contains(s2))
        || (trimmed.contains(e1) && trimmed.contains(e2))
        || trimmed.contains("__INTELLI_SHELL_")
        || trimmed.contains("\"__START__\"")
        || trimmed.contains("\"__END__\"")
}

/// Checks whether a trimmed handshake line is an `echo` command containing a handshake sentinel.
pub(super) fn is_echo_of_init_sentinel(trimmed: &str) -> bool {
    trimmed.contains("echo ") && contains_init_sentinel(trimmed)
}

/// Known probe verification sentinel tokens emitted during remote shell compatibility prechecks.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Display, AsRefStr, VariantArray)]
pub enum ShellProbeToken {
    /// Generic POSIX test verification sentinel (`__POSIX_OK__`)
    #[strum(serialize = "__POSIX_OK__")]
    Posix,
    /// Fish shell verification sentinel (`__FISH_OK__`)
    #[strum(serialize = "__FISH_OK__")]
    Fish,
    /// PowerShell Core verification sentinel (`__PWSH_OK__`)
    #[strum(serialize = "__PWSH_OK__")]
    PowerShellCore,
    /// Windows PowerShell verification sentinel (`__POWERSHELL_OK__`)
    #[strum(serialize = "__POWERSHELL_OK__")]
    WindowsPowerShell,
}

impl ShellProbeToken {
    /// Static slice of all known shell probe verification sentinels.
    pub const VARIANTS: &'static [Self] = <Self as VariantArray>::VARIANTS;

    /// Returns the static string representation of the probe token.
    #[inline]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Posix => "__POSIX_OK__",
            Self::Fish => "__FISH_OK__",
            Self::PowerShellCore => "__PWSH_OK__",
            Self::WindowsPowerShell => "__POWERSHELL_OK__",
        }
    }

    /// Checks if a string contains this probe token sentinel.
    #[inline]
    pub fn matches(&self, line: &str) -> bool {
        line.contains(self.as_str())
    }

    /// Checks if a trimmed line matches this probe token sentinel exactly.
    #[inline]
    pub fn matches_exact(&self, line: &str) -> bool {
        line == self.as_str()
    }
}

/// Remote shell family or variant
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemoteShell {
    /// GNU Bourne-Again Shell family
    Bash,
    /// Z Shell family
    Zsh,
    /// Friendly Interactive Shell (fish)
    Fish,
    /// PowerShell Core (pwsh 7+)
    PowerShellCore,
    /// Windows PowerShell (powershell 5.1 / Desktop)
    WindowsPowerShell,
    /// Known POSIX-compliant shells (ash, dash, sh, ksh, mksh, yash, busybox)
    KnownPosix(String),
    /// Unclassified / unknown shell (needs runtime probe verification)
    Unknown(String),
}

impl Default for RemoteShell {
    fn default() -> Self {
        Self::Unknown("sh".to_string())
    }
}

impl RemoteShell {
    /// Returns `true` if this shell belongs to the POSIX family (`Bash`, `Zsh`, `KnownPosix`, `Unknown`).
    pub fn is_posix_family(&self) -> bool {
        matches!(self, Self::Bash | Self::Zsh | Self::KnownPosix(_) | Self::Unknown(_))
    }

    /// Extracts and normalizes the shell name from a raw shell path or login shell indicator.
    pub fn clean_shell_name(raw: &str) -> Option<String> {
        let trimmed = raw.trim();
        let filename = trimmed
            .trim_start_matches('-')
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(trimmed)
            .to_lowercase();
        let clean = filename.strip_suffix(".exe").unwrap_or(&filename);
        if clean.is_empty()
            || !clean
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
        {
            None
        } else {
            Some(clean.to_string())
        }
    }

    /// Evaluates a line emitted during unknown shell probing.
    ///
    /// Returns:
    /// - `Some(Some(shell))` if a supported shell variant was definitively detected.
    /// - `Some(None)` if the line is a recognized probe sentinel/marker but did not indicate a detected shell.
    /// - `None` if the line is not part of probe diagnostics.
    pub fn parse_probe_line(line: &str) -> Option<Option<Self>> {
        if line == "__PROBE_START__" {
            return Some(None);
        }
        for (prefix, var_literal, shell) in [
            ("BASH:", "$BASH_VERSION", Self::Bash),
            ("ZSH:", "$ZSH_VERSION", Self::Zsh),
            ("FISH:", "$FISH_VERSION", Self::Fish),
            ("PS:", "$PSVersionTable", Self::PowerShellCore),
        ] {
            if let Some(rest) = line.strip_prefix(prefix) {
                let val = rest.trim();
                // Reject empty values, unexpanded variable literals, and wrapped PTY echo fragments
                // (e.g. `ZSH:$ZSH_VERSION"; echo ...` or truncated `ZSH:$ZSH_VER`).
                let is_detected =
                    !val.is_empty() && val != var_literal && !val.starts_with('$') && !val.contains(['"', '\'', ';']);
                return Some(is_detected.then_some(shell));
            }
        }
        None
    }

    /// Parses a shell command or path into a supported `RemoteShell` family.
    ///
    /// Rejects known unsupported non-POSIX shells (such as `nu`, `tcsh`, `csh`) with an informative error.
    pub fn parse(shell_name: &str) -> Result<Self, UserFacingError> {
        if shell_name.chars().any(|c| {
            c.is_ascii_control() || matches!(c, ';' | '&' | '|' | '`' | '$' | '(' | ')' | '<' | '>' | '"' | '\'')
        }) {
            return Err(UserFacingError::RemoteSessionFailed(format!(
                "Invalid remote shell name '{shell_name}': cannot contain control characters or shell metacharacters"
            )));
        }

        let clean = match Self::clean_shell_name(shell_name) {
            Some(clean) => clean,
            None => {
                return Err(UserFacingError::RemoteSessionFailed(format!(
                    "Invalid remote shell name '{shell_name}': binary name must contain only alphanumeric characters, \
                     '_', '-', or '.'"
                )));
            }
        };

        match clean.as_str() {
            "bash" => Ok(Self::Bash),
            "zsh" => Ok(Self::Zsh),
            "fish" => Ok(Self::Fish),
            "pwsh" => Ok(Self::PowerShellCore),
            "powershell" => Ok(Self::WindowsPowerShell),
            "dash" | "ash" | "sh" | "ksh" | "mksh" | "yash" | "busybox" => Ok(Self::KnownPosix(clean)),
            _ => {
                if is_known_non_posix_shell(&clean) {
                    Err(UserFacingError::RemoteSessionFailed(format!(
                        "Unsupported remote shell '{shell_name}': remote sessions require bash, zsh, fish, pwsh, \
                         powershell, or a POSIX-compatible shell (e.g. sh, dash, ash)."
                    )))
                } else {
                    Ok(Self::Unknown(clean))
                }
            }
        }
    }

    /// Returns human-readable shell name
    pub fn name(&self) -> &str {
        match self {
            Self::Bash => "bash",
            Self::Zsh => "zsh",
            Self::Fish => "fish",
            Self::PowerShellCore => "pwsh",
            Self::WindowsPowerShell => "powershell",
            Self::KnownPosix(name) | Self::Unknown(name) => name.as_str(),
        }
    }

    /// Returns the default OS family associated with this shell type ("Windows" or "Linux/Unix").
    pub fn os_family(&self) -> &'static str {
        match self {
            Self::WindowsPowerShell => "Windows",
            Self::PowerShellCore | Self::Fish | Self::Bash | Self::Zsh | Self::KnownPosix(_) | Self::Unknown(_) => {
                "Linux/Unix"
            }
        }
    }

    /// Checks if a line matches any valid shell probe sentinel token exactly.
    pub fn is_exact_probe_token(line: &str) -> bool {
        ShellProbeToken::VARIANTS.iter().any(|token| token.matches_exact(line))
    }

    /// Optional shell-specific precheck command sent during handshake to verify
    /// runtime compatibility, version requirements, or POSIX compliance.
    pub fn precheck_command(&self) -> Option<String> {
        match self {
            Self::Bash | Self::Zsh | Self::KnownPosix(_) | Self::Unknown(_) => posix::precheck_command(self),
            Self::Fish => fish::precheck_command(),
            Self::PowerShellCore => powershell::precheck_command(true),
            Self::WindowsPowerShell => powershell::precheck_command(false),
        }
    }

    /// The expected sentinel token that verifies the precheck succeeded.
    pub fn expected_precheck_token(&self) -> Option<ShellProbeToken> {
        match self {
            Self::Bash | Self::Zsh | Self::KnownPosix(_) => Some(ShellProbeToken::Posix),
            Self::Fish => Some(ShellProbeToken::Fish),
            Self::PowerShellCore => Some(ShellProbeToken::PowerShellCore),
            Self::WindowsPowerShell => Some(ShellProbeToken::WindowsPowerShell),
            Self::Unknown(_) => None,
        }
    }

    /// Command to configure initial terminal dimensions and mute prompts during handshake
    pub fn handshake_setup_command(&self, cols: u16, rows: u16) -> String {
        match self {
            Self::Bash | Self::Zsh | Self::KnownPosix(_) | Self::Unknown(_) => {
                posix::handshake_setup_command(self, cols, rows)
            }
            Self::Fish => fish::handshake_setup_command(cols, rows),
            Self::PowerShellCore | Self::WindowsPowerShell => powershell::handshake_setup_command(cols, rows),
        }
    }

    /// Command to emit user, host, cwd, and shell identity framed by sentinels
    pub fn handshake_init_command(&self, start_sentinel: &str, end_sentinel: &str) -> String {
        match self {
            Self::Fish => fish::handshake_init_command(start_sentinel, end_sentinel),
            Self::PowerShellCore => powershell::handshake_init_command(true, start_sentinel, end_sentinel),
            Self::WindowsPowerShell => powershell::handshake_init_command(false, start_sentinel, end_sentinel),
            Self::Bash | Self::Zsh | Self::KnownPosix(_) | Self::Unknown(_) => {
                posix::handshake_init_command(self, start_sentinel, end_sentinel)
            }
        }
    }

    /// Script to configure terminal echo, OSC 133 prompt markers with optional session nonce, and history options
    pub fn setup_script(&self, cols: u16, rows: u16, active_elements: &[(&str, &str)], nonce: Option<&str>) -> String {
        match self {
            Self::Fish => fish::setup_script_with_nonce(cols, rows, active_elements, nonce),
            Self::PowerShellCore | Self::WindowsPowerShell => {
                powershell::setup_script_with_nonce(cols, rows, active_elements, nonce)
            }
            Self::Bash | Self::Zsh | Self::KnownPosix(_) | Self::Unknown(_) => {
                posix::setup_script_with_nonce(self, cols, rows, active_elements, nonce)
            }
        }
    }

    /// Formats a command string for execution
    pub fn format_command(&self, command: &str) -> String {
        if !command.contains('\n') {
            return format!("{command}\n");
        }
        match self {
            Self::PowerShellCore | Self::WindowsPowerShell => {
                let encoded = powershell::powershell_encode_command(command);
                format!(
                    ". ([scriptblock]::Create([System.Text.Encoding]::Unicode.GetString([Convert]::FromBase64String('\
                     {encoded}'))))\n"
                )
            }
            Self::Fish => format!("begin\n{command}\nend\n"),
            Self::Bash | Self::Zsh | Self::KnownPosix(_) | Self::Unknown(_) => format!("{{\n{command}\n}}\n"),
        }
    }

    /// Command to wrap process execution at spawn (e.g. `HISTCONTROL=ignorespace exec {shell_path}`)
    pub fn wrapper_exec(&self, shell_path: &str) -> Option<String> {
        match self {
            Self::Bash | Self::Zsh | Self::KnownPosix(_) | Self::Unknown(_) => posix::wrapper_exec(self, shell_path),
            Self::Fish => fish::wrapper_exec(shell_path),
            Self::PowerShellCore => powershell::wrapper_exec(shell_path, true),
            Self::WindowsPowerShell => powershell::wrapper_exec(shell_path, false),
        }
    }

    /// Checks if a line is an echo of a handshake command
    pub fn is_command_echo(&self, line: &str) -> bool {
        match self {
            Self::PowerShellCore | Self::WindowsPowerShell => powershell::is_command_echo(line),
            Self::Fish => fish::is_command_echo(line),
            Self::Bash | Self::Zsh | Self::KnownPosix(_) | Self::Unknown(_) => posix::is_command_echo(self, line),
        }
    }

    /// Resolves the command string to execute for a specific remote shell variant.
    ///
    /// Prefers the shell-specific override when available; falls back to the universal `command`.
    pub fn resolve_element_command<'a>(&self, element: &'a RemoteElementConfig) -> Option<&'a str> {
        let RemoteElementConfig {
            prefix: _,
            suffix: _,
            color: _,
            command,
            bash,
            zsh,
            fish,
            pwsh,
        } = element;

        match self {
            Self::Bash => bash.as_deref().or(command.as_deref()),
            Self::Zsh => zsh.as_deref().or(command.as_deref()),
            Self::Fish => fish.as_deref().or(command.as_deref()),
            Self::PowerShellCore | Self::WindowsPowerShell => pwsh.as_deref().or(command.as_deref()),
            Self::KnownPosix(_) | Self::Unknown(_) => command.as_deref(),
        }
    }

    /// Returns the shell-specific script to discover workspace configuration files.
    pub fn find_workspace_files_script(&self) -> &'static str {
        match self {
            Self::Bash | Self::Zsh | Self::KnownPosix(_) | Self::Unknown(_) => posix::find_workspace_files_script(),
            Self::Fish => fish::find_workspace_files_script(),
            Self::PowerShellCore | Self::WindowsPowerShell => powershell::find_workspace_files_script(),
        }
    }

    /// Formats a shell-specific command to list `.intellishell` files inside a specific remote directory.
    pub fn find_dir_intellishell_files_command(&self, dir: &str) -> String {
        match self {
            Self::Bash | Self::Zsh | Self::KnownPosix(_) | Self::Unknown(_) => {
                posix::find_dir_intellishell_files_command(dir)
            }
            Self::Fish => fish::find_dir_intellishell_files_command(dir),
            Self::PowerShellCore | Self::WindowsPowerShell => powershell::find_dir_intellishell_files_command(dir),
        }
    }

    /// Formats a shell-specific command to check whether a remote path is a directory, file, or missing.
    pub fn check_path_kind_command(&self, path: &str) -> String {
        match self {
            Self::Bash | Self::Zsh | Self::KnownPosix(_) | Self::Unknown(_) => posix::check_path_kind_command(path),
            Self::Fish => fish::check_path_kind_command(path),
            Self::PowerShellCore | Self::WindowsPowerShell => powershell::check_path_kind_command(path),
        }
    }

    /// Formats a shell-specific command to read the entire contents of a remote file.
    pub fn read_file_command(&self, path: &str) -> String {
        match self {
            Self::Bash | Self::Zsh | Self::KnownPosix(_) | Self::Unknown(_) => posix::read_file_command(path),
            Self::Fish => fish::read_file_command(path),
            Self::PowerShellCore | Self::WindowsPowerShell => powershell::read_file_command(path),
        }
    }

    /// Checks if a line emitted during handshake is an echo of shell initialization commands.
    pub fn is_handshake_echo(line: &str) -> bool {
        posix::is_handshake_echo(line) || fish::is_handshake_echo(line) || powershell::is_handshake_echo(line)
    }

    /// Formats an isolated command to be run in `cwd` (e.g. over remote multiplexing)
    pub fn format_multiplex_command(&self, cwd: &str, command: &str) -> String {
        if cwd.is_empty() {
            return command.to_string();
        }
        match self {
            Self::PowerShellCore | Self::WindowsPowerShell => powershell::format_multiplex_command(cwd, command),
            Self::Fish => fish::format_multiplex_command(cwd, command),
            Self::Bash | Self::Zsh | Self::KnownPosix(_) | Self::Unknown(_) => {
                posix::format_multiplex_command(cwd, command)
            }
        }
    }

    /// Wraps a command string so that it executes within this target shell when invoked by
    /// OpenSSH over a non-interactive/multiplexed channel (which invokes the remote user's login shell from
    /// /etc/passwd).
    pub fn wrap_for_remote_exec(&self, cmd: &str) -> String {
        match self {
            Self::PowerShellCore => powershell::wrap_for_remote_exec(true, cmd),
            Self::WindowsPowerShell => powershell::wrap_for_remote_exec(false, cmd),
            Self::Fish => fish::wrap_for_remote_exec(cmd),
            Self::Bash | Self::Zsh | Self::KnownPosix(_) | Self::Unknown(_) => posix::wrap_for_remote_exec(self, cmd),
        }
    }

    /// Formats an environment variable name according to this shell's syntax
    pub fn format_env_var(&self, var: &str) -> String {
        match self {
            Self::PowerShellCore | Self::WindowsPowerShell => format!("$env:{var}"),
            _ => format!("${var}"),
        }
    }
}

impl std::fmt::Display for RemoteShell {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.name())
    }
}

impl AsRef<str> for RemoteShell {
    fn as_ref(&self) -> &str {
        self.name()
    }
}

/// Helper identifying known unsupported non-POSIX shells
pub fn is_known_non_posix_shell(clean_name: &str) -> bool {
    matches!(
        clean_name,
        "nu" | "nushell" | "cmd" | "cmd.exe" | "csh" | "tcsh" | "elvish" | "xonsh" | "ion"
    )
}

/// Checks if a shell name corresponds to a supported remote shell (e.g. sh, bash, zsh, fish, pwsh, powershell).
#[cfg(test)]
pub fn is_supported_remote_shell(shell_name: &str) -> bool {
    RemoteShell::parse(shell_name).is_ok()
}

/// Checks if a shell name corresponds to a POSIX-compatible shell (e.g. sh, bash, zsh, dash, ash, ksh).
///
/// Returns `false` for non-POSIX shells such as `fish`, `pwsh`, and `powershell`.
pub fn is_posix_compatible_shell(shell_name: &str) -> bool {
    matches!(
        RemoteShell::parse(shell_name),
        Ok(RemoteShell::Bash | RemoteShell::Zsh | RemoteShell::KnownPosix(_) | RemoteShell::Unknown(_))
    )
}

pub(super) fn format_telemetry_ext_tag(key: &str, nonce: Option<&str>) -> String {
    if let Some(n) = nonce {
        format!("1337;Ext;{n};{key}=")
    } else {
        format!("1337;Ext;{key}=")
    }
}

/// Emits `cmd` via `printf` octal escapes piped into `shell_cmd`, avoiding single-quote and backslash
/// quoting divergence between POSIX shells and Fish when `cmd` contains `\` or `'`.
pub(super) fn wrap_via_printf_pipe(shell_cmd: &str, cmd: &str) -> String {
    let mut fmt = String::with_capacity(cmd.len() + 16);
    fmt.push(' ');
    for ch in cmd.chars() {
        match ch {
            '\\' => fmt.push_str(r"\134"),
            '\'' => fmt.push_str(r"\047"),
            '%' => fmt.push_str("%%"),
            '\n' => fmt.push_str(r"\n"),
            '\r' => fmt.push_str(r"\r"),
            _ => fmt.push(ch),
        }
    }
    format!("printf '{fmt}\\n' | {shell_cmd}")
}

pub(super) fn valid_telemetry_elements<'a>(
    active_elements: &'a [(&'a str, &'a str)],
    nonce: Option<&'a str>,
) -> impl Iterator<Item = (&'a str, &'a str, String)> {
    active_elements.iter().filter_map(move |(key, cmd)| {
        let trimmed_cmd = cmd.trim();
        if is_valid_token_identifier(key) && !trimmed_cmd.is_empty() {
            Some((*key, trimmed_cmd, format_telemetry_ext_tag(key, nonce)))
        } else {
            None
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_resolve_shell_dialect_classification() {
        assert_eq!(RemoteShell::parse("bash").unwrap(), RemoteShell::Bash);
        assert_eq!(RemoteShell::parse("/bin/bash").unwrap(), RemoteShell::Bash);
        assert_eq!(RemoteShell::parse("-bash").unwrap(), RemoteShell::Bash);
        assert_eq!(RemoteShell::parse("/usr/bin/zsh").unwrap(), RemoteShell::Zsh);
        assert_eq!(RemoteShell::parse("fish").unwrap(), RemoteShell::Fish);
        assert_eq!(RemoteShell::parse("/usr/bin/fish").unwrap(), RemoteShell::Fish);
        assert_eq!(RemoteShell::parse("pwsh").unwrap(), RemoteShell::PowerShellCore);
        assert_eq!(RemoteShell::parse("pwsh.exe").unwrap(), RemoteShell::PowerShellCore);
        assert_eq!(
            RemoteShell::parse("powershell").unwrap(),
            RemoteShell::WindowsPowerShell
        );
        assert_eq!(
            RemoteShell::parse("powershell.exe").unwrap(),
            RemoteShell::WindowsPowerShell
        );
        assert_eq!(
            RemoteShell::parse("ash").unwrap(),
            RemoteShell::KnownPosix("ash".to_string())
        );
        assert_eq!(
            RemoteShell::parse("dash").unwrap(),
            RemoteShell::KnownPosix("dash".to_string())
        );
        assert_eq!(
            RemoteShell::parse("/bin/sh").unwrap(),
            RemoteShell::KnownPosix("sh".to_string())
        );
        assert_eq!(
            RemoteShell::parse("custom_sh").unwrap(),
            RemoteShell::Unknown("custom_sh".to_string())
        );

        // Known non-POSIX shells
        assert!(RemoteShell::parse("nu").is_err());
        assert!(RemoteShell::parse("nushell").is_err());
        assert!(RemoteShell::parse("cmd.exe").is_err());
        assert!(RemoteShell::parse("tcsh").is_err());
        assert!(RemoteShell::parse("csh").is_err());
    }

    #[test]
    fn test_normalize_shell_name_handles_login_and_version_suffixes() {
        assert_eq!(RemoteShell::clean_shell_name("-bash"), Some("bash".to_string()));
        assert_eq!(RemoteShell::clean_shell_name("/usr/bin/zsh"), Some("zsh".to_string()));
        assert_eq!(
            RemoteShell::clean_shell_name(r"C:\Windows\powershell.exe"),
            Some("powershell".to_string())
        );
        assert_eq!(RemoteShell::clean_shell_name("pwsh.exe"), Some("pwsh".to_string()));
        assert_eq!(RemoteShell::clean_shell_name("  "), None);
    }

    #[test]
    fn test_supported_and_posix_compatible_shell_classification() {
        assert!(is_supported_remote_shell("sh"));
        assert!(is_supported_remote_shell("/bin/bash"));
        assert!(is_supported_remote_shell("-bash"));
        assert!(is_supported_remote_shell("/usr/bin/zsh"));
        assert!(is_supported_remote_shell("dash"));
        assert!(is_supported_remote_shell("ash"));
        assert!(is_supported_remote_shell("fish"));
        assert!(is_supported_remote_shell("/usr/bin/fish"));
        assert!(is_supported_remote_shell("pwsh"));
        assert!(is_supported_remote_shell("powershell"));
        assert!(!is_supported_remote_shell("/usr/bin/nu"));
        assert!(!is_supported_remote_shell("tcsh"));
        assert!(!is_supported_remote_shell("csh"));
        assert!(!is_supported_remote_shell("elvish"));

        assert!(is_posix_compatible_shell("sh"));
        assert!(is_posix_compatible_shell("/bin/bash"));
        assert!(is_posix_compatible_shell("-bash"));
        assert!(is_posix_compatible_shell("/usr/bin/zsh"));
        assert!(is_posix_compatible_shell("dash"));
        assert!(is_posix_compatible_shell("ash"));

        // Fish and PowerShell are supported remote shells, but NOT POSIX-compatible
        assert!(!is_posix_compatible_shell("fish"));
        assert!(!is_posix_compatible_shell("/usr/bin/fish"));
        assert!(!is_posix_compatible_shell("pwsh"));
        assert!(!is_posix_compatible_shell("powershell"));
        assert!(!is_posix_compatible_shell("/usr/bin/nu"));
        assert!(!is_posix_compatible_shell("tcsh"));
        assert!(!is_posix_compatible_shell("csh"));
        assert!(!is_posix_compatible_shell("elvish"));
    }

    #[test]
    fn test_remote_shell_parse_rejects_metacharacters_and_invalid_names() {
        assert!(RemoteShell::parse("bash;rm -rf /").is_err());
        assert!(RemoteShell::parse("sh && id").is_err());
        assert!(RemoteShell::parse("bash | tee").is_err());
        assert!(RemoteShell::parse("`whoami`").is_err());
        assert!(RemoteShell::parse("$(whoami)").is_err());
        assert!(RemoteShell::parse("sh\n").is_err());
        assert!(RemoteShell::parse("sh\0").is_err());
        assert!(RemoteShell::parse("").is_err());
        assert!(RemoteShell::parse("   ").is_err());
        assert!(RemoteShell::parse("invalid name with spaces").is_err());
    }

    #[test]
    fn test_shell_probe_tokens() {
        assert!(ShellProbeToken::Posix.matches("prefix __POSIX_OK__ suffix"));
        assert!(!ShellProbeToken::Posix.matches("plain output"));
        assert_eq!(ShellProbeToken::Posix.as_str(), "__POSIX_OK__");

        assert!(ShellProbeToken::Fish.matches("output with __FISH_OK__"));
        assert!(ShellProbeToken::PowerShellCore.matches("__PWSH_OK__"));
        assert!(ShellProbeToken::WindowsPowerShell.matches("__POWERSHELL_OK__"));
    }

    #[test]
    fn test_setup_script_contains_nonce_and_osc_hooks() {
        let shells = [
            RemoteShell::Bash,
            RemoteShell::Zsh,
            RemoteShell::Fish,
            RemoteShell::PowerShellCore,
            RemoteShell::WindowsPowerShell,
            RemoteShell::KnownPosix("ash".to_string()),
        ];
        for shell in &shells {
            let script = shell.setup_script(80, 24, &[], Some("test_nonce_999"));
            assert!(
                script.contains("test_nonce_999"),
                "Setup script for {shell:?} must contain nonce"
            );
            assert!(
                script.contains("1337;") || script.contains("133;"),
                "Setup script for {shell:?} must contain OSC hooks"
            );
        }
    }

    #[test]
    fn test_dialect_command_wrapping_includes_osc_133_markers() {
        let shells = [
            RemoteShell::Bash,
            RemoteShell::Zsh,
            RemoteShell::Fish,
            RemoteShell::PowerShellCore,
            RemoteShell::WindowsPowerShell,
            RemoteShell::KnownPosix("ash".to_string()),
        ];
        for shell in &shells {
            let script = shell.setup_script(80, 24, &[], None);
            assert!(
                script.contains("133;D;") || script.contains("]133;D;"),
                "Shell {shell:?} must include OSC 133 command completion marker in prompt hooks"
            );
        }
    }

    #[test]
    fn test_multiplex_command_empty_cwd() {
        let shells = [
            RemoteShell::Bash,
            RemoteShell::Zsh,
            RemoteShell::Fish,
            RemoteShell::PowerShellCore,
            RemoteShell::WindowsPowerShell,
            RemoteShell::KnownPosix("ash".to_string()),
            RemoteShell::Unknown("tcsh".to_string()),
        ];
        for shell in &shells {
            assert_eq!(shell.format_multiplex_command("", "whoami"), "whoami");
        }
    }

    #[test]
    fn test_printf_specifier_operand_parity_with_and_without_nonce() {
        // Test Bash, Zsh, KnownPosix, and Fish without nonce (2 specifiers -> 2 operands)
        let posix_shells = [
            RemoteShell::Bash,
            RemoteShell::Zsh,
            RemoteShell::KnownPosix("ash".to_string()),
            RemoteShell::Unknown("custom_sh".to_string()),
        ];

        for shell in &posix_shells {
            let script_without_nonce = shell.setup_script(80, 24, &[], None);
            assert!(
                script_without_nonce.contains(r#""$PWD" "$__e""#),
                "Shell {:?} without nonce must pass exactly 2 arguments",
                shell
            );
            assert!(
                !script_without_nonce.contains(r#""$PWD" "$__e" "$__e""#),
                "Shell {:?} without nonce must not pass 3 arguments",
                shell
            );

            let script_with_nonce = shell.setup_script(80, 24, &[], Some("abc123nonce"));
            assert!(
                script_with_nonce.contains(r#""$PWD" "$__e""#),
                "Shell {:?} with nonce must pass exactly 2 arguments",
                shell
            );
            assert!(
                !script_with_nonce.contains(r#""$PWD" "$__e" "$__e""#),
                "Shell {:?} with nonce must not pass 3 arguments",
                shell
            );
        }

        // Test Fish parity
        let fish = RemoteShell::Fish;
        let fish_without = fish.setup_script(80, 24, &[], None);
        assert!(fish_without.contains(r#""$PWD" "$__e""#));
        assert!(!fish_without.contains(r#""$PWD" "$__e" "$__e""#));

        let fish_with = fish.setup_script(80, 24, &[], Some("fish_nonce_123"));
        assert!(fish_with.contains(r#""$PWD" "$__e""#));
        assert!(!fish_with.contains(r#""$PWD" "$__e" "$__e""#));
        assert!(fish_with.contains("IntelliShellDone=fish_nonce_123;"));
    }

    #[test]
    fn test_env_var_formatting() {
        assert_eq!(RemoteShell::Bash.format_env_var("TOKEN"), "$TOKEN");
        assert_eq!(RemoteShell::Fish.format_env_var("TOKEN"), "$TOKEN");
        assert_eq!(RemoteShell::PowerShellCore.format_env_var("TOKEN"), "$env:TOKEN");
        assert_eq!(RemoteShell::WindowsPowerShell.format_env_var("TOKEN"), "$env:TOKEN");
    }

    #[test]
    fn test_format_telemetry_ext_tag() {
        assert_eq!(format_telemetry_ext_tag("git_branch", None), "1337;Ext;git_branch=");
        assert_eq!(
            format_telemetry_ext_tag("git_branch", Some("sec456")),
            "1337;Ext;sec456;git_branch="
        );
    }

    #[test]
    fn test_valid_telemetry_elements() {
        let elements = [
            ("valid_key", "  echo test  "),
            ("invalid-key!", "echo ignore"),
            ("another_valid", "whoami"),
        ];
        let collected: Vec<_> = valid_telemetry_elements(&elements, Some("nonce1")).collect();
        assert_eq!(collected.len(), 2);
        assert_eq!(
            collected[0],
            ("valid_key", "echo test", "1337;Ext;nonce1;valid_key=".to_string())
        );
        assert_eq!(
            collected[1],
            ("another_valid", "whoami", "1337;Ext;nonce1;another_valid=".to_string())
        );
    }

    #[test]
    fn test_valid_telemetry_elements_skips_empty_commands() {
        let elements = [
            ("empty_cmd", ""),
            ("whitespace_cmd", "   \t\n  "),
            ("valid_cmd", "  echo ok "),
        ];
        let collected: Vec<_> = valid_telemetry_elements(&elements, None).collect();
        assert_eq!(collected.len(), 1);
        assert_eq!(
            collected[0],
            ("valid_cmd", "echo ok", "1337;Ext;valid_cmd=".to_string())
        );

        let bash_setup = RemoteShell::Bash.setup_script(80, 24, &[("empty", ""), ("ws", "   ")], None);
        assert!(!bash_setup.contains("(  )"));
        assert!(!bash_setup.contains("( )"));
    }

    #[test]
    fn test_resolve_element_command_universal_fallback() {
        let elem = RemoteElementConfig {
            command: Some("git rev-parse --abbrev-ref HEAD".to_string()),
            bash: None,
            zsh: None,
            fish: None,
            pwsh: None,
            ..Default::default()
        };

        assert_eq!(
            RemoteShell::Bash.resolve_element_command(&elem),
            Some("git rev-parse --abbrev-ref HEAD")
        );
        assert_eq!(
            RemoteShell::Zsh.resolve_element_command(&elem),
            Some("git rev-parse --abbrev-ref HEAD")
        );
        assert_eq!(
            RemoteShell::Fish.resolve_element_command(&elem),
            Some("git rev-parse --abbrev-ref HEAD")
        );
        assert_eq!(
            RemoteShell::PowerShellCore.resolve_element_command(&elem),
            Some("git rev-parse --abbrev-ref HEAD")
        );
        assert_eq!(
            RemoteShell::WindowsPowerShell.resolve_element_command(&elem),
            Some("git rev-parse --abbrev-ref HEAD")
        );
        assert_eq!(
            RemoteShell::KnownPosix("ash".to_string()).resolve_element_command(&elem),
            Some("git rev-parse --abbrev-ref HEAD")
        );
    }

    #[test]
    fn test_resolve_element_command_with_overrides() {
        let elem = RemoteElementConfig {
            command: Some("fallback_cmd".to_string()),
            bash: Some("bash_cmd".to_string()),
            zsh: None,
            fish: Some("fish_cmd".to_string()),
            pwsh: Some("pwsh_cmd".to_string()),
            ..Default::default()
        };

        assert_eq!(RemoteShell::Bash.resolve_element_command(&elem), Some("bash_cmd"));
        assert_eq!(RemoteShell::Zsh.resolve_element_command(&elem), Some("fallback_cmd"));
        assert_eq!(RemoteShell::Fish.resolve_element_command(&elem), Some("fish_cmd"));
        assert_eq!(
            RemoteShell::PowerShellCore.resolve_element_command(&elem),
            Some("pwsh_cmd")
        );
        assert_eq!(
            RemoteShell::WindowsPowerShell.resolve_element_command(&elem),
            Some("pwsh_cmd")
        );
        assert_eq!(
            RemoteShell::KnownPosix("ash".to_string()).resolve_element_command(&elem),
            Some("fallback_cmd")
        );
    }

    #[test]
    fn test_find_workspace_files_cmd_for_all_shells() {
        let shells = [
            (RemoteShell::PowerShellCore, "Get-Location"),
            (RemoteShell::WindowsPowerShell, "Get-Location"),
            (RemoteShell::Fish, "set d \"$PWD\""),
            (RemoteShell::Bash, "d=\"$PWD\""),
            (RemoteShell::Zsh, "d=\"$PWD\""),
            (RemoteShell::KnownPosix("ash".to_string()), "d=\"$PWD\""),
            (RemoteShell::Unknown("custom_sh".to_string()), "d=\"$PWD\""),
        ];

        for (sh, expected_needle) in shells {
            let cmd = sh.find_workspace_files_script();
            assert!(
                cmd.contains(expected_needle),
                "Expected shell {sh:?} command to contain {expected_needle}, got: {cmd}"
            );
        }
    }

    #[test]
    fn test_read_workspace_file_cmd_for_all_shells() {
        let test_path = "/path/with 'quotes' and $special/file.toml";

        // PowerShell variants use Get-Content -Raw -LiteralPath with doubled single quotes
        let pwsh_core = RemoteShell::PowerShellCore.read_file_command(test_path);
        assert_eq!(
            pwsh_core,
            "Get-Content -Raw -LiteralPath '/path/with ''quotes'' and $special/file.toml'"
        );

        let win_pwsh = RemoteShell::WindowsPowerShell.read_file_command(test_path);
        assert_eq!(
            win_pwsh,
            "Get-Content -Raw -LiteralPath '/path/with ''quotes'' and $special/file.toml'"
        );

        // Fish uses its own single-quote escaping (\' and \\)
        assert_eq!(
            RemoteShell::Fish.read_file_command(test_path),
            r"cat -- '/path/with \'quotes\' and $special/file.toml'"
        );

        // POSIX variants use cat with shell_words quoting
        let expected_posix = format!("cat -- {}", shell_words::quote(test_path));
        let posix_shells = [
            RemoteShell::Bash,
            RemoteShell::Zsh,
            RemoteShell::KnownPosix("ash".to_string()),
            RemoteShell::Unknown("ksh".to_string()),
        ];

        for sh in posix_shells {
            let cmd = sh.read_file_command(test_path);
            assert_eq!(cmd, expected_posix, "Failed for shell {sh:?}");
        }
    }

    #[test]
    fn test_check_path_kind_cmd_for_all_shells() {
        let path = "/srv/my'app";
        assert!(RemoteShell::Bash.check_path_kind_command(path).contains("if [ -d "));
        assert!(RemoteShell::Fish.check_path_kind_command(path).contains("if test -d "));
        assert!(
            RemoteShell::PowerShellCore
                .check_path_kind_command(path)
                .contains("Test-Path -LiteralPath '/srv/my''app' -PathType Container")
        );
    }

    #[test]
    fn test_is_handshake_echo_covers_all_dialects() {
        // POSIX prefixes
        assert!(RemoteShell::is_handshake_echo("stty cols 80 rows 24"));
        assert!(RemoteShell::is_handshake_echo("PS1='\\$ '"));
        assert!(RemoteShell::is_handshake_echo("PROMPT_COMMAND=\"prompt\""));
        assert!(RemoteShell::is_handshake_echo("echo \"__INTELLI_SHELL_INIT_START__\""));
        assert!(RemoteShell::is_handshake_echo("echo \"bash\""));

        // Fish prefixes
        assert!(RemoteShell::is_handshake_echo("function prompt; end;"));
        assert!(RemoteShell::is_handshake_echo("function fish_prompt; end;"));
        assert!(RemoteShell::is_handshake_echo("echo \"fish\""));

        // PowerShell prefixes
        assert!(RemoteShell::is_handshake_echo("Remove-Module PSReadLine"));
        assert!(RemoteShell::is_handshake_echo("Write-Output 'ready'"));
        assert!(RemoteShell::is_handshake_echo("Write-Output \"__START__\""));

        // Non-echo lines
        assert!(!RemoteShell::is_handshake_echo("regular command output"));
        assert!(!RemoteShell::is_handshake_echo("echo hello"));
        assert!(!RemoteShell::is_handshake_echo("echo output with echo in middle"));
        assert!(!RemoteShell::is_handshake_echo("Write-Output 'normal message'"));
        assert!(!RemoteShell::is_handshake_echo(""));
    }

    #[test]
    fn test_remote_shell_os_family() {
        assert_eq!(RemoteShell::WindowsPowerShell.os_family(), "Windows");

        assert_eq!(RemoteShell::PowerShellCore.os_family(), "Linux/Unix");
        assert_eq!(RemoteShell::Fish.os_family(), "Linux/Unix");
        assert_eq!(RemoteShell::Bash.os_family(), "Linux/Unix");
        assert_eq!(RemoteShell::Zsh.os_family(), "Linux/Unix");
        assert_eq!(RemoteShell::KnownPosix("ash".to_string()).os_family(), "Linux/Unix");
        assert_eq!(RemoteShell::Unknown("custom_sh".to_string()).os_family(), "Linux/Unix");
    }

    #[test]
    fn test_parse_probe_line_rejects_wrapped_echo_fragments() {
        // Real expanded probe outputs
        assert_eq!(
            RemoteShell::parse_probe_line("BASH:5.2.21(1)-release"),
            Some(Some(RemoteShell::Bash))
        );
        assert_eq!(RemoteShell::parse_probe_line("ZSH:5.9"), Some(Some(RemoteShell::Zsh)));
        assert_eq!(
            RemoteShell::parse_probe_line("FISH:3.7.0"),
            Some(Some(RemoteShell::Fish))
        );
        assert_eq!(
            RemoteShell::parse_probe_line("PS:System.Collections.Hashtable"),
            Some(Some(RemoteShell::PowerShellCore))
        );

        // Wrapped PTY echo fragments must NEVER falsely detect a shell
        for wrapped in [
            r#"BASH:$BASH_VERSION"; echo "ZSH:$ZSH_VERSION";"#,
            r#"ZSH:$ZSH_VERSION"; echo "FISH:$FISH_VERSION";"#,
            r#"FISH:$FISH_VERSION"; echo "PS:$PSVersionTable";"#,
            r#"PS:$PSVersionTable"; echo __POSIX_''OK__"#,
            "ZSH:$ZSH_VER",
            "FISH:$",
            r#"BASH:""#,
            r#"PS:foo;bar"#,
            "BASH:",
            "ZSH:",
            "FISH:",
            "PS:",
        ] {
            assert_eq!(
                RemoteShell::parse_probe_line(wrapped),
                Some(None),
                "Wrapped probe fragment must not detect shell: {wrapped}"
            );
        }
    }

    #[test]
    fn test_wrap_for_remote_exec_wraps_compound_shell_commands() {
        // Compound commands starting with a shell invocation must still be wrapped in the active shell
        assert_eq!(
            RemoteShell::Bash.wrap_for_remote_exec("bash -c 'echo a' | tr a b"),
            "bash -c 'bash -c '\\''echo a'\\'' | tr a b'"
        );
        assert_eq!(
            RemoteShell::Zsh.wrap_for_remote_exec("pwsh -Version"),
            "zsh -c 'pwsh -Version'"
        );
        assert!(
            RemoteShell::PowerShellCore
                .wrap_for_remote_exec("pwsh -Version")
                .starts_with("pwsh -NoProfile -NonInteractive -EncodedCommand ")
        );
        assert_eq!(
            RemoteShell::Fish.wrap_for_remote_exec("sh -c 'echo 1' && echo 2"),
            "fish -c 'sh -c '\\''echo 1'\\'' && echo 2'"
        );
    }

    #[test]
    fn test_is_handshake_echo_matches_split_init_sentinels() {
        let (s1, s2) = split_sentinel(INIT_SENTINEL_START);
        let (e1, e2) = split_sentinel(INIT_SENTINEL_END);

        for line in [
            format!("echo \"{s1}\"\"{s2}\""),
            format!("echo \"{e1}\"\"{e2}\""),
            format!("Write-Output ('{s1}' + '{s2}')"),
            format!("Write-Output ('{e1}' + '{e2}')"),
        ] {
            assert!(
                RemoteShell::is_handshake_echo(&line),
                "Expected split sentinel echo to be recognized: {line}"
            );
        }
    }
}
