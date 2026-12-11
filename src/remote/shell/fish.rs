//! Fish shell dialect implementation.

use super::valid_telemetry_elements;

pub(super) fn precheck_command() -> Option<String> {
    Some(" test -n \"$FISH_VERSION\" && begin; echo \"\"; echo __FISH_''OK__; end\n".to_string())
}

pub(super) fn handshake_setup_command(cols: u16, rows: u16) -> String {
    format!(
        " stty cols {cols} rows {rows} 2>/dev/null; stty -echo 2>/dev/null; function fish_prompt; end; function \
         fish_mode_prompt; end; function fish_right_prompt; end; function fish_title; end;\n"
    )
}

pub(super) fn handshake_init_command(start_sentinel: &str, end_sentinel: &str) -> String {
    let (s1, s2) = super::split_sentinel(start_sentinel);
    let (e1, e2) = super::split_sentinel(end_sentinel);
    format!(
        " echo \"{s1}\"\"{s2}\"; whoami 2>/dev/null; or id -un 2>/dev/null; or echo \"$USER\"; hostname 2>/dev/null; \
         or uname -n 2>/dev/null; or cat /etc/hostname 2>/dev/null; or echo \"remote\"; pwd; echo \"fish\"; echo \
         \"$HOME\"; echo \"{e1}\"\"{e2}\"\n"
    )
}

pub(super) fn compile_fish_telemetry_snippets(active_elements: &[(&str, &str)], nonce: Option<&str>) -> String {
    let mut out = String::new();
    for (_key, cmd, ext_tag) in valid_telemetry_elements(active_elements, nonce) {
        let safe_cmd = format!("begin; {cmd}; end 2>/dev/null | head -n 1 | tr -d '\\r\\n\\007\\033'");
        out.push_str(&format!(
            " set -l __val ({safe_cmd}); test -n \"$__val\"; and printf \"\\033]{ext_tag}%s\\007\" \"$__val\";"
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
    let ext_snippets = compile_fish_telemetry_snippets(active_elements, nonce);
    let fish_pre = if let Some(n) = nonce {
        format!("printf '\\033]133;C;{n}\\007'")
    } else {
        "printf '\\033]133;C\\007'".to_string()
    };
    let fish_done = if let Some(n) = nonce {
        format!("printf '\\033]1337;CurrentDir={n};%s\\007\\033]1337;IntelliShellDone={n};%s\\007' \"$PWD\" \"$__e\"")
    } else {
        "printf '\\033]1337;CurrentDir=%s\\007\\033]133;D;%s\\007' \"$PWD\" \"$__e\"".to_string()
    };
    format!(
        " stty cols {cols} rows {rows} 2>/dev/null; stty -echo 2>/dev/null; set -g __intelli_done_emitted 0; set -g \
         __intelli_preexec 1; set -g __intelli_last_size \"$COLUMNS\"x\"$LINES\"; function __intelli_set_status; \
         return $argv[1]; end; function fish_mode_prompt; end; function fish_right_prompt; end; function fish_title; \
         end; function __intelli_shell_pre --on-event fish_preexec; set -g __intelli_done_emitted 0; set -g \
         __intelli_preexec 1; {fish_pre}; end; function __intelli_shell_post --on-event fish_postexec; set -l __e \
         $status; stty -echo 2>/dev/null;{ext_snippets} {fish_done}; set -g __intelli_done_emitted 1; set -g \
         __intelli_preexec 0; __intelli_set_status $__e; end; function fish_prompt; set -l __e $status; stty -echo \
         2>/dev/null; set -l __sz \"$COLUMNS\"x\"$LINES\"; if test \"$__intelli_done_emitted\" = 0; and test \
         \"$__intelli_preexec\" = 1 -o \"$__sz\" = \"$__intelli_last_size\"; set -g __intelli_done_emitted 1; \
         begin;{ext_snippets} {fish_done}; end >&2; end; set -g __intelli_last_size \"$__sz\"; set -g \
         __intelli_preexec 0; set -g __intelli_done_emitted 0; __intelli_set_status $__e; end;\n"
    )
}

pub(super) fn wrapper_exec(shell_path: &str) -> Option<String> {
    Some(format!("exec {}", shell_words::quote(shell_path)))
}

pub(super) fn is_command_echo(line: &str) -> bool {
    is_handshake_echo(line)
}

/// Quotes an argument using Fish single-quote rules (`\` -> `\\`, `'` -> `\'`).
fn fish_quote(s: &str) -> String {
    if !s.is_empty()
        && s.bytes().all(
            |b| matches!(b, b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_' | b'-' | b'.' | b'/' | b':' | b',' | b'+'),
        )
    {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str(r"\\"),
            '\'' => out.push_str(r"\'"),
            _ => out.push(ch),
        }
    }
    out.push('\'');
    out
}

pub(super) fn format_multiplex_command(cwd: &str, command: &str) -> String {
    let safe_cwd = fish_quote(cwd);
    format!("cd -- {safe_cwd}; and begin\n{command}\nend")
}

pub(super) fn wrap_for_remote_exec(cmd: &str) -> String {
    if !cmd.contains('\\') {
        return format!("fish -c {}", shell_words::quote(cmd));
    }
    // Commands containing `\` diverge between POSIX single-quoting (where `\` is literal) and Fish
    // single-quoting (where `\'` and `\\` are escapes). Emitting octal escapes via `printf` into
    // `fish` avoids single-quote/backslash ambiguity regardless of whether the remote login shell
    // is POSIX (`sh`/`bash`/`zsh`) or `fish` itself.
    super::wrap_via_printf_pipe("fish", cmd)
}

pub(super) fn find_workspace_files_script() -> &'static str {
    r#"set d "$PWD"; while test -n "$d"; if test -d "$d/.intellishell"; find -H "$d/.intellishell" -type f ! -name '.*' -print0 2>/dev/null; true; break; else if test -f "$d/.intellishell"; printf '%s\0' "$d/.intellishell"; break; end; if test -d "$d/.git"; break; end; set p (dirname "$d"); test "$p" = "$d"; and break; set d "$p"; end; if test -d "$HOME/.intellishell"; find -H "$HOME/.intellishell" -type f ! -name '.*' -print0 2>/dev/null; true; else if test -f "$HOME/.intellishell"; printf '%s\0' "$HOME/.intellishell"; end; if test -d "/etc/.intellishell"; find -H "/etc/.intellishell" -type f ! -name '.*' -print0 2>/dev/null; true; else if test -f "/etc/.intellishell"; printf '%s\0' "/etc/.intellishell"; end"#
}

pub(super) fn find_dir_intellishell_files_command(dir: &str) -> String {
    let target = if dir == "/" {
        "/.intellishell".to_string()
    } else {
        format!("{}/.intellishell", dir.trim_end_matches('/'))
    };
    let q = fish_quote(&target);
    format!(
        "if test -d {q}; find -H {q} -type f ! -name '.*' -print0 2>/dev/null; true; else if test -f {q}; printf \
         '%s\\0' {q}; end"
    )
}

pub(super) fn check_path_kind_command(path: &str) -> String {
    let q = fish_quote(path);
    format!("if test -d {q}; printf 'dir\\n'; else if test -e {q}; printf 'file\\n'; else; printf 'missing\\n'; end")
}

pub(super) fn read_file_command(path: &str) -> String {
    format!("cat -- {}", fish_quote(path))
}

pub(super) fn is_handshake_echo(line: &str) -> bool {
    let trimmed = line.trim();
    super::is_common_stty_echo(trimmed)
        || super::is_echo_of_init_sentinel(trimmed)
        || trimmed.starts_with("function prompt")
        || trimmed.starts_with("function fish_prompt")
        || trimmed.starts_with("function fish_mode_prompt")
        || trimmed.starts_with("function fish_right_prompt")
        || trimmed.starts_with("function fish_title")
        || trimmed.starts_with("test -n \"$FISH_VERSION\"")
        || trimmed.contains("function fish_prompt")
        || trimmed.contains("test -n \"$FISH_VERSION\"")
        || trimmed.contains("echo __FISH_")
        || trimmed.contains("echo \"fish\"")
}

#[cfg(test)]
mod tests {
    use crate::remote::shell::RemoteShell;

    #[test]
    fn test_fish_setup_script_prompt_hook_and_echo_healing() {
        let fish = RemoteShell::Fish;
        let setup = fish.setup_script(80, 24, &[], None);

        // Must configure state tracking for interactive typing deduplication and resize guarding
        assert!(setup.contains("set -g __intelli_done_emitted 0"));
        assert!(setup.contains("set -g __intelli_preexec 1"));
        assert!(setup.contains("set -g __intelli_last_size \"$COLUMNS\"x\"$LINES\""));
        assert!(setup.contains(
            "__intelli_shell_pre --on-event fish_preexec; set -g __intelli_done_emitted 0; set -g __intelli_preexec \
             1; printf '\\033]133;C\\007'; end;"
        ));
        assert!(setup.contains(
            "function __intelli_shell_post --on-event fish_postexec; set -l __e $status; stty -echo 2>/dev/null; \
             printf '\\033]1337;CurrentDir=%s\\007\\033]133;D;%s\\007' \"$PWD\" \"$__e\";"
        ));
        // Must configure fish_prompt to heal echo, guard SIGWINCH repaints, and handle fallback completion
        assert!(setup.contains(
            "function fish_prompt; set -l __e $status; stty -echo 2>/dev/null; set -l __sz \"$COLUMNS\"x\"$LINES\"; \
             if test \"$__intelli_done_emitted\" = 0; and test \"$__intelli_preexec\" = 1 -o \"$__sz\" = \
             \"$__intelli_last_size\";"
        ));
        assert!(
            setup.contains(
                "begin; printf '\\033]1337;CurrentDir=%s\\007\\033]133;D;%s\\007' \"$PWD\" \"$__e\"; end >&2;"
            )
        );
        assert!(setup.contains("function __intelli_set_status; return $argv[1]; end;"));
        assert!(
            setup.contains(
                "set -g __intelli_done_emitted 1; set -g __intelli_preexec 0; __intelli_set_status $__e; end;"
            )
        );
        assert!(setup.contains(
            "; end >&2; end; set -g __intelli_last_size \"$__sz\"; set -g __intelli_preexec 0; set -g \
             __intelli_done_emitted 0; __intelli_set_status $__e; end;\n"
        ));
        // Must suppress default mode, right, and title prompts
        assert!(setup.contains("function fish_mode_prompt; end;"));
        assert!(setup.contains("function fish_right_prompt; end;"));
        assert!(setup.contains("function fish_title; end;"));
    }

    #[test]
    fn test_fish_commands_and_wrapping() {
        let fish = RemoteShell::Fish;
        assert_eq!(fish.wrap_for_remote_exec("echo 1"), "fish -c 'echo 1'");
        assert_eq!(
            fish.wrap_for_remote_exec("fish -c 'echo 1' | cat"),
            "fish -c 'fish -c '\\''echo 1'\\'' | cat'"
        );
        assert_eq!(
            fish.format_multiplex_command("/var/data", "ls"),
            "cd -- /var/data; and begin\nls\nend"
        );
        assert_eq!(
            fish.format_multiplex_command("/var/my data", "ls"),
            "cd -- '/var/my data'; and begin\nls\nend"
        );
        assert_eq!(
            fish.format_multiplex_command(r"/tmp/a\b", "ls"),
            "cd -- '/tmp/a\\\\b'; and begin\nls\nend"
        );
        assert_eq!(
            fish.format_multiplex_command("/tmp/it's", "ls"),
            "cd -- '/tmp/it\\'s'; and begin\nls\nend"
        );
        assert_eq!(
            fish.format_multiplex_command(r"/tmp/trail\", "ls"),
            "cd -- '/tmp/trail\\\\'; and begin\nls\nend"
        );
        assert_eq!(super::read_file_command(r"/tmp/a\b'c\"), r"cat -- '/tmp/a\\b\'c\\'");
        assert_eq!(fish.wrapper_exec("/usr/bin/fish").unwrap(), "exec /usr/bin/fish");
        assert!(
            fish.handshake_setup_command(80, 24)
                .contains("function fish_prompt; end;")
        );
        let init = fish.handshake_init_command("__START__", "__END__");
        assert!(init.contains("whoami 2>/dev/null; or id -un 2>/dev/null; or echo \"$USER\""));
        assert!(init.contains(
            "hostname 2>/dev/null; or uname -n 2>/dev/null; or cat /etc/hostname 2>/dev/null; or echo \"remote\""
        ));
        assert!(fish.is_command_echo("echo \"fish\""));
        assert!(fish.is_command_echo("function fish_prompt; end;"));
        assert!(!fish.is_command_echo("echo \"hello\""));
        assert!(!fish.is_command_echo("some string with echo in middle"));
        assert!(!fish.is_command_echo("regular output"));
    }

    #[test]
    fn test_fish_setup_script_with_nonce_and_telemetry() {
        let fish = RemoteShell::Fish;
        let active = [("git_branch", "git rev-parse --abbrev-ref HEAD")];
        let setup = fish.setup_script(80, 24, &active, Some("nonce42"));
        assert!(setup.contains("Ext;nonce42;git_branch="));
        assert!(setup.contains("git rev-parse --abbrev-ref HEAD"));
        assert!(setup.contains("printf '\\033]133;C;nonce42\\007'"));
        assert!(setup.contains("IntelliShellDone=nonce42;"));
        assert!(setup.contains("CurrentDir=nonce42;"));
        assert!(setup.contains(r"tr -d '\r\n\007\033'"));
    }

    #[test]
    fn test_fish_wrap_for_remote_exec_handles_quotes_and_backslashes_under_fish_and_sh() {
        if std::process::Command::new("fish").arg("--version").output().is_err() {
            return;
        }
        let fish = RemoteShell::Fish;

        let dir_quote = tempfile::tempdir().unwrap();
        let subdir_quote = dir_quote.path().join("it's dir");
        std::fs::create_dir_all(&subdir_quote).unwrap();

        let dir_backslash = tempfile::tempdir().unwrap();
        let subdir_backslash = dir_backslash.path().join(r"a\b");
        std::fs::create_dir_all(&subdir_backslash).unwrap();

        for (target_dir, expected) in [(&subdir_quote, "QUOTE_OK"), (&subdir_backslash, "BS_OK")] {
            let cwd_str = target_dir.to_string_lossy();
            let inner = fish.format_multiplex_command(&cwd_str, &format!("echo {expected}"));
            let wrapped = fish.wrap_for_remote_exec(&inner);

            for outer_shell in ["fish", "/bin/sh"] {
                let out = std::process::Command::new(outer_shell)
                    .env("HOME", dir_quote.path())
                    .arg("-c")
                    .arg(&wrapped)
                    .output()
                    .unwrap();
                assert!(
                    out.status.success(),
                    "outer={outer_shell} wrapped={wrapped:?} status={} stderr={}",
                    out.status,
                    String::from_utf8_lossy(&out.stderr)
                );
                assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), expected);
            }
        }
    }

    #[test]
    fn test_fish_multiplex_and_read_file_precedence_and_dash_paths() {
        if std::process::Command::new("fish").arg("--version").output().is_err() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let cmd = super::format_multiplex_command("/nonexistent_intelli_shell_dir", "echo A; echo B");
        let out = std::process::Command::new("fish")
            .env("HOME", dir.path())
            .arg("-c")
            .arg(&cmd)
            .output()
            .unwrap();
        assert!(!out.status.success());
        assert!(
            String::from_utf8_lossy(&out.stdout).trim().is_empty(),
            "Subsequent statements must not execute when cd fails, got: {:?}",
            String::from_utf8_lossy(&out.stdout)
        );

        let dash_dir = dir.path().join("-P");
        let dash_file = dir.path().join("-n");
        std::fs::create_dir(&dash_dir).unwrap();
        std::fs::write(&dash_file, "fish_dash_ok").unwrap();

        let cd_cmd = super::format_multiplex_command("-P", "pwd");
        let cd_out = std::process::Command::new("fish")
            .env("HOME", dir.path())
            .current_dir(dir.path())
            .arg("-c")
            .arg(&cd_cmd)
            .output()
            .unwrap();
        assert!(
            cd_out.status.success(),
            "cd -- '-P' should succeed, stderr={}",
            String::from_utf8_lossy(&cd_out.stderr)
        );

        let cat_cmd = super::read_file_command("-n");
        let cat_out = std::process::Command::new("fish")
            .env("HOME", dir.path())
            .current_dir(dir.path())
            .arg("-c")
            .arg(&cat_cmd)
            .output()
            .unwrap();
        assert!(cat_out.status.success());
        assert_eq!(String::from_utf8_lossy(&cat_out.stdout), "fish_dash_ok");
    }

    #[test]
    #[cfg(unix)]
    fn test_fish_workspace_discovery_skips_unreadable_subdirs() {
        use std::os::unix::fs::PermissionsExt;

        if std::process::Command::new("fish").arg("--version").output().is_err() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let home_is = tmp.path().join(".intellishell");
        let locked = home_is.join("locked");
        std::fs::create_dir_all(&locked).unwrap();
        let visible = home_is.join("cmds.sh");
        std::fs::write(&visible, "echo ok").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();

        let script = super::find_workspace_files_script().replace("/etc/.intellishell", &home_is.to_string_lossy());
        let out = std::process::Command::new("fish")
            .env("HOME", tmp.path())
            .current_dir(tmp.path())
            .arg("-c")
            .arg(&script)
            .output()
            .unwrap();

        let _ = std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755));

        assert!(
            out.status.success(),
            "Fish workspace discovery failed on unreadable subdir (status={}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains(&visible.to_string_lossy().to_string()));
    }
}
