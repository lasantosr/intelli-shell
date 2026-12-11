//! PowerShell dialect implementation (PowerShell Core and Windows PowerShell).

use super::valid_telemetry_elements;

pub(super) fn precheck_command(is_core: bool) -> Option<String> {
    if is_core {
        Some("Write-Output \"\"; Write-Output ('__PWSH_' + 'OK__')\n".to_string())
    } else {
        Some("Write-Output \"\"; Write-Output ('__POWERSHELL_' + 'OK__')\n".to_string())
    }
}

pub(super) fn handshake_setup_command(cols: u16, rows: u16) -> String {
    format!(
        "if (Get-Command stty -ErrorAction SilentlyContinue) {{ stty cols {cols} rows {rows} 2>&1 | Out-Null; stty \
         -echo 2>&1 | Out-Null }}; function PSConsoleHostReadLine {{ [Console]::ReadLine() }}; if (Get-Module \
         PSReadLine) {{ Remove-Module PSReadLine 2>&1 | Out-Null }}; function prompt {{ \"\" }}\n"
    )
}

pub(super) fn handshake_init_command(is_core: bool, start_sentinel: &str, end_sentinel: &str) -> String {
    let (s1, s2) = super::split_sentinel(start_sentinel);
    let (e1, e2) = super::split_sentinel(end_sentinel);
    let shell_cmd = if is_core {
        "if ($PSVersionTable.PSEdition -eq 'Core') { Write-Output 'pwsh' } else { Write-Output 'powershell' }"
    } else {
        "Write-Output 'powershell'"
    };
    format!(
        "Write-Output ('{s1}' + '{s2}'); whoami; hostname; (Get-Location).Path; {shell_cmd}; Write-Output $HOME; \
         Write-Output ('{e1}' + '{e2}')\n"
    )
}

pub(super) fn compile_pwsh_telemetry_snippets(active_elements: &[(&str, &str)], nonce: Option<&str>) -> String {
    let mut out = String::new();
    for (_key, cmd, ext_tag) in valid_telemetry_elements(active_elements, nonce) {
        let safe_cmd = format!("$(& {{ {cmd} }} 2>$null | Select-Object -First 1)");
        out.push_str(&format!(
            " $val = {safe_cmd}; if ($val) {{ $val = [string]$val -replace \
             \"\\x1b\\[[0-9;]*[a-zA-Z]|[\\r\\n\\x07\\x1b]\", \"\"; if ($val) {{ $out += \
             \"$([char]27)]{ext_tag}$val`a\" }} }};"
        ));
    }
    out
}

pub(super) fn setup_script_with_nonce(
    cols: u16,
    rows: u16,
    active_elements: &[(&str, &str)],
    nonce: Option<&str>,
) -> String {
    let (done_marker, cwd_marker, preexec_marker) = if let Some(n) = nonce {
        (
            format!("$c + ']1337;Intelli' + 'ShellDone={n};' + $e + $a"),
            format!("$c + ']1337;CurrentDir={n};' + $($PWD.Path) + $a"),
            format!("$([char]27)]133;C;{n}$([char]7)"),
        )
    } else {
        (
            "$c + ']133;D;' + $e + $a".to_string(),
            "$c + ']1337;CurrentDir=' + $($PWD.Path) + $a".to_string(),
            "$([char]27)]133;C$([char]7)".to_string(),
        )
    };

    let prompt_body = if active_elements.is_empty() {
        format!("{cwd_marker} + {done_marker}")
    } else {
        let ext_snippets = compile_pwsh_telemetry_snippets(active_elements, nonce);
        format!("$out = \"\";{ext_snippets} $out += {cwd_marker} + {done_marker}; $out")
    };
    format!(
        "if (Get-Command stty -ErrorAction SilentlyContinue) {{ stty cols {cols} rows {rows} 2>&1 | Out-Null; stty \
         -echo 2>&1 | Out-Null }}; $__has_stty = [bool](Get-Command stty -ErrorAction SilentlyContinue); \
         $global:__is_last_err = if ($Error.Count -gt 0) {{ $Error[0] }} else {{ $null }}; function \
         PSConsoleHostReadLine {{ $l = [Console]::ReadLine(); if ($null -ne $l) {{ \
         [Console]::Write(\"{preexec_marker}\") }}; $l }}; if (Get-Module PSReadLine) {{ Remove-Module PSReadLine \
         2>&1 | Out-Null }}; function prompt {{ $__ok = $?; $__prev_lec = $global:LASTEXITCODE; $__cur_err = if \
         ($Error.Count -gt 0) {{ $Error[0] }} else {{ $null }}; $__new_err = ($null -ne $__cur_err) -and (-not \
         [object]::ReferenceEquals($__cur_err, $global:__is_last_err)); $e = if ($__ok) {{ 0 }} elseif ($__new_err) \
         {{ 1 }} elseif ($null -ne $__prev_lec -and $__prev_lec -ne 0) {{ $__prev_lec }} else {{ 1 }}; if \
         ($__has_stty) {{ stty -echo 2>&1 | Out-Null }}; $c = [string][char]27; $a = [string][char]7; {prompt_body}; \
         $global:__is_last_err = if ($Error.Count -gt 0) {{ $Error[0] }} else {{ $null }}; $global:LASTEXITCODE = \
         $__prev_lec }}\n"
    )
}

pub(super) fn powershell_encode_command(cmd: &str) -> String {
    use base64::Engine;
    let utf16_bytes: Vec<u8> = cmd.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
    base64::engine::general_purpose::STANDARD.encode(&utf16_bytes)
}

/// Escapes a string as a PowerShell single-quoted literal, doubling ASCII `'` as well as
/// Unicode single-quote variants (`‘`, `’`, `‚`, `‛`) that PowerShell treats as string delimiters.
pub(super) fn pwsh_single_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        match ch {
            '\'' | '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}' => {
                out.push(ch);
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out.push('\'');
    out
}

pub(super) fn format_multiplex_command(cwd: &str, command: &str) -> String {
    let safe_cwd = pwsh_single_quote(cwd);
    format!("Set-Location -LiteralPath {safe_cwd}; if ($?) {{\n{command}\n}}")
}

pub(super) fn wrapper_exec(shell_path: &str, is_core: bool) -> Option<String> {
    // Only prepend POSIX `exec` when the path is unambiguously a Unix path (contains `/`,
    // no `\`, no `.exe`, and no Windows drive prefix). Bare names like `pwsh` must omit `exec`
    // because Windows OpenSSH hosts (cmd.exe / powershell.exe / pwsh.exe) do not have `exec`,
    // whereas running `pwsh ...` directly works on both Windows and Unix shells.
    let is_unix_path = is_core
        && shell_path.contains('/')
        && !shell_path.contains('\\')
        && !shell_path.to_ascii_lowercase().ends_with(".exe")
        && shell_path.as_bytes().get(1) != Some(&b':');

    let args = "-NoLogo -NoProfile -NoExit -Command \"function PSConsoleHostReadLine { [Console]::ReadLine() }; if \
                (Get-Module PSReadLine) { Remove-Module PSReadLine 2>&1 | Out-Null }\"";

    if is_unix_path {
        let quoted = shell_words::quote(shell_path);
        Some(format!("exec {quoted} {args}"))
    } else {
        let clean = shell_path.trim_matches('"');
        let cmd_path = if clean.contains(' ') {
            format!("\"{clean}\"")
        } else {
            clean.to_string()
        };
        Some(format!("{cmd_path} {args}"))
    }
}

pub(super) fn is_command_echo(line: &str) -> bool {
    is_handshake_echo(line)
}

pub(super) fn wrap_for_remote_exec(is_core: bool, cmd: &str) -> String {
    let bin = if is_core { "pwsh" } else { "powershell" };
    let wrapped_cmd = format!(
        "$global:LASTEXITCODE = 0\n{cmd}\nif (-not $?) {{ exit $(if ($LASTEXITCODE) {{ $LASTEXITCODE }} else {{ 1 }}) \
         }} elseif ($LASTEXITCODE) {{ exit $LASTEXITCODE }}"
    );
    let encoded = powershell_encode_command(&wrapped_cmd);
    format!("{bin} -NoProfile -NonInteractive -EncodedCommand {encoded}")
}

pub(super) fn find_workspace_files_script() -> &'static str {
    r#"$d = (Get-Location).Path; while ($d) { $target = Join-Path $d '.intellishell'; if (Test-Path -LiteralPath $target -PathType Container) { Get-ChildItem -LiteralPath $target -File -Recurse -ErrorAction Ignore | Where-Object { $_.Name -notlike '.*' } | ForEach-Object { [Console]::Out.Write($_.FullName + [char]0) }; break } elseif (Test-Path -LiteralPath $target -PathType Leaf) { [Console]::Out.Write($target + [char]0); break }; if (Test-Path -LiteralPath (Join-Path $d '.git') -PathType Container) { break }; $p = Split-Path -Parent $d; if ($p -eq $d -or -not $p) { break }; $d = $p }; $homeTarget = Join-Path $HOME '.intellishell'; if (Test-Path -LiteralPath $homeTarget -PathType Container) { Get-ChildItem -LiteralPath $homeTarget -File -Recurse -ErrorAction Ignore | Where-Object { $_.Name -notlike '.*' } | ForEach-Object { [Console]::Out.Write($_.FullName + [char]0) } } elseif (Test-Path -LiteralPath $homeTarget -PathType Leaf) { [Console]::Out.Write($homeTarget + [char]0) }; $sysTarget = if ($IsWindows -or $PSVersionTable.PSVersion.Major -lt 6) { 'C:\ProgramData\.intellishell' } else { '/etc/.intellishell' }; if (Test-Path -LiteralPath $sysTarget -PathType Container) { Get-ChildItem -LiteralPath $sysTarget -File -Recurse -ErrorAction Ignore | Where-Object { $_.Name -notlike '.*' } | ForEach-Object { [Console]::Out.Write($_.FullName + [char]0) } } elseif (Test-Path -LiteralPath $sysTarget -PathType Leaf) { [Console]::Out.Write($sysTarget + [char]0) }; $null = $true"#
}

pub(super) fn find_dir_intellishell_files_command(dir: &str) -> String {
    let safe_dir = pwsh_single_quote(dir);
    format!(
        "$t = Join-Path {safe_dir} '.intellishell'; if (Test-Path -LiteralPath $t -PathType Container) {{ \
         Get-ChildItem -LiteralPath $t -File -Recurse -ErrorAction Ignore | Where-Object {{ $_.Name -notlike '.*' }} \
         | ForEach-Object {{ [Console]::Out.Write($_.FullName + [char]0) }} }} elseif (Test-Path -LiteralPath $t \
         -PathType Leaf) {{ [Console]::Out.Write($t + [char]0) }}"
    )
}

pub(super) fn check_path_kind_command(path: &str) -> String {
    let safe_path = pwsh_single_quote(path);
    format!(
        "if (Test-Path -LiteralPath {safe_path} -PathType Container) {{ 'dir' }} elseif (Test-Path -LiteralPath \
         {safe_path}) {{ 'file' }} else {{ 'missing' }}"
    )
}

pub(super) fn read_file_command(path: &str) -> String {
    let safe_path = pwsh_single_quote(path);
    format!("Get-Content -Raw -LiteralPath {safe_path}")
}

pub(super) fn is_handshake_echo(line: &str) -> bool {
    let trimmed = line.trim();
    super::is_common_stty_echo(trimmed)
        || trimmed.starts_with("Remove-Module")
        || trimmed.starts_with("if (Get-Module")
        || trimmed.starts_with("function prompt")
        || trimmed.starts_with("function PSConsoleHostReadLine")
        || trimmed.starts_with("if (Get-Command stty")
        || trimmed.contains("if (Get-Command stty")
        || trimmed.contains("function PSConsoleHostReadLine")
        || trimmed.contains("Write-Output \"__START__\"")
        || trimmed.contains("Write-Output \"__END__\"")
        || trimmed.contains("Write-Output \"__PWSH_")
        || trimmed.contains("'__PWSH_'")
        || trimmed.contains("'__POWERSHELL_'")
        || (trimmed.contains("Write-Output")
            && (super::contains_init_sentinel(trimmed)
                || trimmed.contains("\"pwsh\"")
                || trimmed.contains("'pwsh'")
                || trimmed.contains("\"powershell\"")
                || trimmed.contains("'powershell'")
                || trimmed.contains("'ready'")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::shell::RemoteShell;

    #[test]
    fn test_powershell_setup_script_guards_stty() {
        let pwsh = RemoteShell::PowerShellCore;
        let setup = pwsh.setup_script(80, 24, &[], None);
        let handshake = pwsh.handshake_setup_command(80, 24);

        // Handshake setup must guard stty and disable PSReadLine
        assert!(handshake.contains("if (Get-Command stty -ErrorAction SilentlyContinue)"));
        assert!(handshake.contains("function PSConsoleHostReadLine { [Console]::ReadLine() }"));
        // REPL setup must guard stty, disable PSReadLine, and cache check
        assert!(setup.contains("if (Get-Command stty -ErrorAction SilentlyContinue)"));
        assert!(setup.contains("$__has_stty = [bool](Get-Command stty -ErrorAction SilentlyContinue)"));
        assert!(setup.contains("if ($__has_stty) { stty -echo 2>&1 | Out-Null }"));
        assert!(!setup.contains("if ($__has_stty) { stty -echo 2>&1 | Out-Null; $global:LASTEXITCODE = $__prev_lec }"));
        assert!(setup.contains("$global:LASTEXITCODE = $__prev_lec"));
        assert!(setup.contains("function PSConsoleHostReadLine { $l = [Console]::ReadLine();"));
        assert!(setup.contains("]133;C"));
    }

    #[test]
    fn test_powershell_commands_and_wrapping() {
        let pwsh = RemoteShell::PowerShellCore;
        let win_pwsh = RemoteShell::WindowsPowerShell;

        let enc = powershell_encode_command(
            "$global:LASTEXITCODE = 0\nGet-Process\nif (-not $?) { exit $(if ($LASTEXITCODE) { $LASTEXITCODE } else { \
             1 }) } elseif ($LASTEXITCODE) { exit $LASTEXITCODE }",
        );
        assert_eq!(
            pwsh.wrap_for_remote_exec("Get-Process"),
            format!("pwsh -NoProfile -NonInteractive -EncodedCommand {enc}")
        );
        assert_eq!(
            win_pwsh.wrap_for_remote_exec("Get-Process"),
            format!("powershell -NoProfile -NonInteractive -EncodedCommand {enc}")
        );

        assert_eq!(
            pwsh.format_multiplex_command("/tmp/work", "Get-ChildItem"),
            "Set-Location -LiteralPath '/tmp/work'; if ($?) {\nGet-ChildItem\n}"
        );
        assert_eq!(
            win_pwsh.format_multiplex_command(r"C:\My Dir's\Path", "Get-ChildItem"),
            "Set-Location -LiteralPath 'C:\\My Dir''s\\Path'; if ($?) {\nGet-ChildItem\n}"
        );

        // Wrapper exec
        let pwsh_linux = pwsh.wrapper_exec("/usr/bin/pwsh").unwrap();
        assert!(pwsh_linux.starts_with("exec /usr/bin/pwsh -NoLogo -NoProfile -NoExit -Command"));
        assert!(pwsh_linux.contains("function PSConsoleHostReadLine { [Console]::ReadLine() }"));

        let pwsh_linux_spaces = pwsh.wrapper_exec("/opt/my pwsh/pwsh").unwrap();
        assert!(pwsh_linux_spaces.starts_with("exec '/opt/my pwsh/pwsh' -NoLogo -NoProfile -NoExit -Command"));

        // Bare `pwsh` must NOT prepend `exec` so it works on both Windows OpenSSH and Unix hosts
        let pwsh_bare = pwsh.wrapper_exec("pwsh").unwrap();
        assert!(!pwsh_bare.starts_with("exec "));
        assert!(pwsh_bare.starts_with("pwsh -NoLogo -NoProfile -NoExit -Command"));

        let pwsh_win = pwsh.wrapper_exec("pwsh.exe").unwrap();
        assert!(!pwsh_win.starts_with("exec "));
        assert!(pwsh_win.starts_with("pwsh.exe -NoLogo -NoProfile -NoExit -Command"));
        assert!(pwsh_win.contains("function PSConsoleHostReadLine { [Console]::ReadLine() }"));

        let pwsh_win_fwd = pwsh.wrapper_exec("C:/Program Files/PowerShell/7/pwsh.exe").unwrap();
        assert!(!pwsh_win_fwd.starts_with("exec "));
        assert!(pwsh_win_fwd.starts_with("\"C:/Program Files/PowerShell/7/pwsh.exe\" -NoLogo"));

        // Command echo
        assert!(pwsh.is_command_echo("Write-Output \"__START__\""));
        assert!(!pwsh.is_command_echo("echo \"hello\""));
        assert!(!pwsh.is_command_echo("Write-Output \"hello\""));
        assert!(!pwsh.is_command_echo("some line with Write-Output in middle"));
        assert!(!pwsh.is_command_echo("Write-Output $__var"));
        assert!(!is_handshake_echo("Write-Output $__var"));
        assert!(!pwsh.is_command_echo("DirResult"));

        // Handshake echo
        assert!(is_handshake_echo(
            "function PSConsoleHostReadLine { [Console]::ReadLine() }"
        ));
        assert!(is_handshake_echo("Remove-Module PSReadLine"));
        assert!(is_handshake_echo("Write-Output \"__INTELLI_SHELL_INIT_START__\""));
    }

    #[test]
    fn test_powershell_setup_script_with_nonce_and_telemetry() {
        let pwsh = RemoteShell::PowerShellCore;
        let active = [("git_branch", "git rev-parse --abbrev-ref HEAD")];
        let setup = pwsh.setup_script(80, 24, &active, Some("pwsh_nonce"));
        assert!(setup.contains("$c = [string][char]27; $a = [string][char]7;"));
        assert!(!setup.contains("$c = [char]27;"));
        assert!(!setup.contains("$a = [char]7;"));
        assert!(setup.contains("1337;CurrentDir=pwsh_nonce;"));
        assert!(setup.contains("1337;Intelli' + 'ShellDone=pwsh_nonce;"));
        assert!(setup.contains("]133;C;pwsh_nonce"));
        assert!(setup.contains("Ext;pwsh_nonce;git_branch="));
        assert!(setup.contains(r#"\x1b\[[0-9;]*[a-zA-Z]|[\r\n\x07\x1b]"#));
        assert!(setup.contains("$__prev_lec = $global:LASTEXITCODE"));
        assert!(setup.contains("$global:LASTEXITCODE = $__prev_lec"));
        assert!(!setup.contains("$global:LASTEXITCODE = 0;"));
        let lec_pos = setup
            .rfind("$global:LASTEXITCODE = $__prev_lec")
            .expect("LASTEXITCODE restoration must be present");
        let telemetry_pos = setup
            .find("git rev-parse --abbrev-ref HEAD")
            .expect("telemetry snippet must be present");
        assert!(
            lec_pos > telemetry_pos,
            "$global:LASTEXITCODE must be restored after telemetry evaluation"
        );
    }

    #[test]
    fn test_powershell_precheck_echo_immunity() {
        let pwsh = RemoteShell::PowerShellCore;
        let win_pwsh = RemoteShell::WindowsPowerShell;

        let pwsh_pre = pwsh.precheck_command().unwrap();
        assert!(!pwsh_pre.contains("__PWSH_OK__"));
        assert!(pwsh_pre.contains("('__PWSH_' + 'OK__')"));
        assert!(pwsh.is_command_echo(pwsh_pre.trim()));

        let win_pre = win_pwsh.precheck_command().unwrap();
        assert!(!win_pre.contains("__POWERSHELL_OK__"));
        assert!(win_pre.contains("('__POWERSHELL_' + 'OK__')"));
        assert!(win_pwsh.is_command_echo(win_pre.trim()));
    }

    #[test]
    fn test_powershell_multiplex_command_allows_trailing_comment() {
        if std::process::Command::new("pwsh").arg("--version").output().is_err() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let cmd = super::format_multiplex_command(&tmp.path().to_string_lossy(), "Write-Output ok # trailing comment");
        let wrapped = super::wrap_for_remote_exec(true, &cmd);
        let out = std::process::Command::new("pwsh")
            .env("XDG_DATA_HOME", tmp.path())
            .env("XDG_CONFIG_HOME", tmp.path())
            .args(shell_words::split(&wrapped).unwrap().into_iter().skip(1))
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "pwsh failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "ok");
    }

    #[test]
    fn test_powershell_workspace_discovery_brackets_unreadable_and_unix_sys_path() {
        if std::process::Command::new("pwsh").arg("--version").output().is_err() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let bracket_dir = tmp.path().join("proj[1]");
        let is_dir = bracket_dir.join(".intellishell");
        let unreadable = is_dir.join("locked");
        std::fs::create_dir_all(&unreadable).unwrap();
        let visible_file = is_dir.join("cmds.sh");
        std::fs::write(&visible_file, "echo hi").unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o000)).unwrap();
        }

        let script = super::find_workspace_files_script();
        assert!(
            script.contains("/etc/.intellishell"),
            "PowerShell workspace discovery should check /etc/.intellishell on Unix pwsh"
        );

        let cmd = super::format_multiplex_command(&bracket_dir.to_string_lossy(), script);
        let wrapped = super::wrap_for_remote_exec(true, &cmd);
        let out = std::process::Command::new("pwsh")
            .env("HOME", tmp.path())
            .env("XDG_DATA_HOME", tmp.path())
            .env("XDG_CONFIG_HOME", tmp.path())
            .args(shell_words::split(&wrapped).unwrap().into_iter().skip(1))
            .output()
            .unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o755));
        }

        assert!(
            out.status.success(),
            "pwsh discovery failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains(&visible_file.to_string_lossy().to_string()),
            "Expected visible_file in discovery output for proj[1], got: {stdout:?}"
        );
        assert!(
            stdout.contains('\0'),
            "Expected NUL-delimited discovery output, got: {stdout:?}"
        );
    }

    #[test]
    fn test_pwsh_single_quote_escapes_unicode_quotes() {
        let payload = "a'; Write-Output PWNED; 'b‘c’d‚e‛f";
        let quoted = super::pwsh_single_quote(payload);
        assert_eq!(quoted, "'a''; Write-Output PWNED; ''b‘‘c’’d‚‚e‛‛f'");

        if std::process::Command::new("pwsh").arg("--version").output().is_err() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let cmd = super::check_path_kind_command(payload);
        let wrapped = super::wrap_for_remote_exec(true, &cmd);
        let out = std::process::Command::new("pwsh")
            .env("HOME", tmp.path())
            .env("XDG_DATA_HOME", tmp.path())
            .env("XDG_CONFIG_HOME", tmp.path())
            .args(shell_words::split(&wrapped).unwrap().into_iter().skip(1))
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success(),
            "pwsh failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            !stdout.contains("PWNED"),
            "Unicode quote injection executed: {stdout:?}"
        );
        assert_eq!(stdout.trim(), "missing");
    }
}
