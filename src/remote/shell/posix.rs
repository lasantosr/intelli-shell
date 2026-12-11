//! POSIX shell dialect implementations (Bash, Zsh, KnownPosix, Unknown).

use super::{RemoteShell, valid_telemetry_elements};

pub(super) fn precheck_command(shell: &RemoteShell) -> Option<String> {
    match shell {
        RemoteShell::Bash => Some(
            " setopt HIST_IGNORE_SPACE 2>/dev/null; [ -n \"$BASH_VERSION\" ] && { [ -o history ] 2>/dev/null && case \
             \"$(HISTTIMEFORMAT= history 1 2>/dev/null)\" in *__POSIX_*) history -d -1 2>/dev/null;; esac; \
             HISTCONTROL=\"${HISTCONTROL:+$HISTCONTROL:}ignorespace\"; set +o history 2>/dev/null; }; [ -n \
             \"$BASH_VERSION\" ] && [ $((1+1)) -eq 2 ] && { echo; echo __POSIX_''OK__; }\n"
                .to_string(),
        ),
        RemoteShell::Zsh => Some(
            " setopt HIST_IGNORE_SPACE 2>/dev/null; [ -n \"$ZSH_VERSION\" ] && [ $((1+1)) -eq 2 ] && { echo; echo \
             __POSIX_''OK__; }\n"
                .to_string(),
        ),
        RemoteShell::KnownPosix(_) => Some(
            " x=\"123\"; [ $((1+1)) -eq 2 ] && [ \"${#x}\" -eq 3 ] && { echo; echo __POSIX_''OK__; }\n".to_string(),
        ),
        RemoteShell::Unknown(_) => Some(
            " echo __PROBE_''START__; echo \"BASH:$BASH_VERSION\"; echo \"ZSH:$ZSH_VERSION\"; echo \
             \"FISH:$FISH_VERSION\"; echo \"PS:$PSVersionTable\"; echo __POSIX_''OK__\n"
                .to_string(),
        ),
        _ => None,
    }
}

pub(super) fn handshake_setup_command(shell: &RemoteShell, cols: u16, rows: u16) -> String {
    match shell {
        RemoteShell::Bash => {
            format!(
                " stty cols {cols} rows {rows} 2>/dev/null; stty -echo 2>/dev/null; PS1=\"\"; PS2=\"\"; \
                 HISTCONTROL=\"${{HISTCONTROL:+$HISTCONTROL:}}ignorespace\"; while [ -o history ] 2>/dev/null; do \
                 __hn=\"\"; __hc=\"\"; read -r __hn __hc <<< \"$(HISTTIMEFORMAT= history 1 2>/dev/null)\"; case \
                 \"$__hc\" in *__PROBE_*|*__POSIX_*|*stty\\ -echo*) history -d \"$__hn\" 2>/dev/null || history -d -1 \
                 2>/dev/null || break ;; *) break ;; esac; done; unset __hn __hc; set +o history 2>/dev/null; set +o \
                 emacs 2>/dev/null; set +o vi 2>/dev/null; bind 'set enable-bracketed-paste off' 2>/dev/null;\n"
            )
        }
        RemoteShell::Zsh => format!(
            " stty cols {cols} rows {rows} 2>/dev/null; stty -echo 2>/dev/null; PS1=\"\"; PS2=\"\"; PROMPT=\"\"; \
             RPROMPT=\"\"; setopt HIST_IGNORE_SPACE 2>/dev/null; \
             HISTORY_IGNORE=\"${{HISTORY_IGNORE:+($HISTORY_IGNORE)|}}(*__PROBE_*|*__POSIX_*|*stty \
             -echo*|*__INTELLI_SHELL_*)\"; unsetopt PROMPT_CR PROMPT_SP 2>/dev/null;\n"
        ),
        _ => format!(
            " stty cols {cols} rows {rows} 2>/dev/null; stty -echo 2>/dev/null; set +o emacs 2>/dev/null; set +o vi \
             2>/dev/null; PS1=\"\"; PS2=\"\"; PROMPT=\"\"; RPROMPT=\"\"; setopt HIST_IGNORE_SPACE 2>/dev/null; \
             unsetopt PROMPT_CR PROMPT_SP 2>/dev/null;\n"
        ),
    }
}

pub(super) fn handshake_init_command(shell: &RemoteShell, start_sentinel: &str, end_sentinel: &str) -> String {
    let (s1, s2) = super::split_sentinel(start_sentinel);
    let (e1, e2) = super::split_sentinel(end_sentinel);
    let user_cmd = "(whoami 2>/dev/null || id -un 2>/dev/null || printf '%s\\n' \"${USER:-unknown}\")";
    let host_cmd =
        "(hostname 2>/dev/null || uname -n 2>/dev/null || cat /etc/hostname 2>/dev/null || printf 'remote\\n')";
    let shell_cmd = match shell {
        RemoteShell::Bash => "echo \"bash\"".to_string(),
        RemoteShell::Zsh => "echo \"zsh\"".to_string(),
        RemoteShell::KnownPosix(name) => format!(
            "[ -n \"$BASH_VERSION\" ] && echo \"bash\" || {{ [ -n \"$ZSH_VERSION\" ] && echo \"zsh\"; }} || basename \
             -- \"$0\" 2>/dev/null || echo \"{name}\""
        ),
        RemoteShell::Unknown(_) | RemoteShell::Fish | RemoteShell::PowerShellCore | RemoteShell::WindowsPowerShell => {
            "[ -n \"$BASH_VERSION\" ] && echo \"bash\" || { [ -n \"$ZSH_VERSION\" ] && echo \"zsh\"; } || basename -- \
             \"$0\" 2>/dev/null || echo \"$0\""
                .to_string()
        }
    };
    format!(
        " echo \"{s1}\"\"{s2}\"; {user_cmd}; {host_cmd}; pwd; {shell_cmd} && printf '%s\\n' \"${{HOME:-}}\"; echo \
         \"{e1}\"\"{e2}\"\n"
    )
}

pub(super) fn compile_posix_telemetry_snippets(active_elements: &[(&str, &str)], nonce: Option<&str>) -> String {
    let mut out = String::new();
    for (_key, cmd, ext_tag) in valid_telemetry_elements(active_elements, nonce) {
        let safe_cmd = format!("( {cmd} ) 2>/dev/null | head -n 1 | tr -d '\\r\\n\\007\\033'");
        // Space after `$(` prevents POSIX shells like dash/ash from parsing `$((` as arithmetic expansion.
        out.push_str(&format!(
            " __val=$( {safe_cmd} ); [ -n \"$__val\" ] && printf \"\\033]{ext_tag}%s\\007\" \"$__val\";"
        ));
    }
    out
}

pub(super) fn setup_script_with_nonce(
    shell: &RemoteShell,
    cols: u16,
    rows: u16,
    active_elements: &[(&str, &str)],
    nonce: Option<&str>,
) -> String {
    let (done_suffix, cwd_tag) = if let Some(n) = nonce {
        (
            format!("\\033]1337;IntelliShellDone={n};%d\\007"),
            format!("1337;CurrentDir={n};"),
        )
    } else {
        ("\\033]133;D;%d\\007".to_string(), "1337;CurrentDir=".to_string())
    };
    let done_args = "\"$PWD\" \"$__e\"";

    match shell {
        RemoteShell::Bash => {
            let ext_snippets = compile_posix_telemetry_snippets(active_elements, nonce);
            let prompt_cmd = format!(
                "__intelli_shell_pre_prompt() {{ __intelli_shell_status=$?; return $__intelli_shell_status; }}; \
                 __intelli_shell_prompt() {{ local __e=${{__intelli_shell_status:-$?}}; unset __intelli_shell_status; \
                 stty -echo 2>/dev/null;{ext_snippets} printf \"\\033]{cwd_tag}%s\\007{done_suffix}\" {done_args}; \
                 PS1=\"\"; (exit $__e) 2>/dev/null; }}; if [[ \"$(declare -p PROMPT_COMMAND 2>/dev/null)\" == \
                 \"declare -a\"* ]]; then PROMPT_COMMAND=(__intelli_shell_pre_prompt \"${{PROMPT_COMMAND[@]}}\" \
                 __intelli_shell_prompt); else \
                 PROMPT_COMMAND=\"__intelli_shell_pre_prompt\"${{PROMPT_COMMAND:+$'\\n'\"$PROMPT_COMMAND\"}}$'\\n'\"\
                 __intelli_shell_prompt\"; fi"
            );
            format!(
                " stty cols {cols} rows {rows} 2>/dev/null; stty -echo 2>/dev/null; PS1=\"\"; PS2=\"\"; RPROMPT=\"\"; \
                 set +o emacs 2>/dev/null; set +o vi 2>/dev/null; bind 'set enable-bracketed-paste off' 2>/dev/null; \
                 trap - DEBUG 2>/dev/null; {prompt_cmd}; HISTCONTROL=\"${{HISTCONTROL:+$HISTCONTROL:}}ignorespace\"; \
                 set -o history 2>/dev/null;\n"
            )
        }
        RemoteShell::Zsh => {
            let ext_snippets = compile_posix_telemetry_snippets(active_elements, nonce);
            let precmd_def = format!(
                "__intelli_shell_pre_prompt() {{ __intelli_shell_status=$?; return $__intelli_shell_status; }}; \
                 __intelli_shell_prompt() {{ local __e=${{__intelli_shell_status:-$?}}; unset __intelli_shell_status; \
                 stty -echo 2>/dev/null;{ext_snippets} printf \"\\033]{cwd_tag}%s\\007{done_suffix}\" {done_args}; \
                 PS1=\"\"; PROMPT=\"\"; (exit $__e) 2>/dev/null; }}; precmd_functions=(__intelli_shell_pre_prompt \
                 ${{precmd_functions[@]:-}} __intelli_shell_prompt);"
            );
            format!(
                " stty cols {cols} rows {rows} 2>/dev/null; stty -echo 2>/dev/null; PS1=\"\"; PS2=\"\"; PROMPT=\"\"; \
                 RPROMPT=\"\"; setopt PROMPT_SUBST 2>/dev/null; unsetopt zle 2>/dev/null; unsetopt PROMPT_CR \
                 PROMPT_SP 2>/dev/null; setopt NO_echo 2>/dev/null; {precmd_def} setopt HIST_IGNORE_SPACE \
                 2>/dev/null;\n"
            )
        }
        RemoteShell::KnownPosix(_)
        | RemoteShell::Unknown(_)
        | RemoteShell::Fish
        | RemoteShell::PowerShellCore
        | RemoteShell::WindowsPowerShell => {
            let ext_snippets = compile_posix_telemetry_snippets(active_elements, nonce);
            let ps1_fn = format!(
                "__intelli_shell_ps1() {{ __e=$?; stty -echo 2>/dev/null;{ext_snippets} printf \
                 \"\\033]{cwd_tag}%s\\007{done_suffix}\" {done_args}; return $__e; }};"
            );
            format!(
                " stty cols {cols} rows {rows} 2>/dev/null; stty -echo 2>/dev/null; set +o emacs 2>/dev/null; set +o \
                 vi 2>/dev/null; {ps1_fn} PS1='$(__intelli_shell_ps1)'; PS2=\"\"; RPROMPT=\"\";\n"
            )
        }
    }
}

pub(super) fn wrapper_exec(shell: &RemoteShell, shell_path: &str) -> Option<String> {
    match shell {
        RemoteShell::Bash => Some(format!("exec {}", shell_words::quote(shell_path))),
        RemoteShell::KnownPosix(sh_name) if sh_name == "busybox" => {
            Some(format!("exec {} sh", shell_words::quote(shell_path)))
        }
        RemoteShell::Zsh | RemoteShell::KnownPosix(_) | RemoteShell::Unknown(_) => {
            Some(format!("exec {}", shell_words::quote(shell_path)))
        }
        _ => None,
    }
}

pub(super) fn is_command_echo(shell: &RemoteShell, line: &str) -> bool {
    if is_handshake_echo(line) {
        return true;
    }
    match shell {
        RemoteShell::Unknown(_) => super::fish::is_handshake_echo(line) || super::powershell::is_handshake_echo(line),
        _ => false,
    }
}

pub(super) fn format_multiplex_command(cwd: &str, command: &str) -> String {
    let safe_cwd = shell_words::quote(cwd);
    format!("cd -- {safe_cwd} && {{\n{command}\n}}")
}

pub(super) fn wrap_for_remote_exec(shell: &RemoteShell, cmd: &str) -> String {
    let bin = match shell {
        RemoteShell::Bash => "bash".to_string(),
        RemoteShell::Zsh => "zsh".to_string(),
        RemoteShell::KnownPosix(sh_name) => {
            if sh_name == "busybox" {
                "busybox sh".to_string()
            } else {
                shell_words::quote(sh_name).into_owned()
            }
        }
        RemoteShell::Unknown(_) | RemoteShell::Fish | RemoteShell::PowerShellCore | RemoteShell::WindowsPowerShell => {
            "sh".to_string()
        }
    };
    if !cmd.contains('\\') {
        format!("{bin} -c {}", shell_words::quote(cmd))
    } else {
        super::wrap_via_printf_pipe(&bin, cmd)
    }
}

pub(super) fn find_workspace_files_script() -> &'static str {
    r#"d="$PWD"
while [ -n "$d" ]; do
  if [ -d "$d/.intellishell" ]; then
    find -H "$d/.intellishell" -type f ! -name '.*' -print0 2>/dev/null || true
    break
  elif [ -f "$d/.intellishell" ]; then
    printf '%s\0' "$d/.intellishell"
    break
  fi
  if [ -d "$d/.git" ]; then
    break
  fi
  p="$(dirname "$d")"
  [ "$p" = "$d" ] && break
  d="$p"
done
if [ -d "$HOME/.intellishell" ]; then
  find -H "$HOME/.intellishell" -type f ! -name '.*' -print0 2>/dev/null || true
elif [ -f "$HOME/.intellishell" ]; then
  printf '%s\0' "$HOME/.intellishell"
fi
if [ -d "/etc/.intellishell" ]; then
  find -H "/etc/.intellishell" -type f ! -name '.*' -print0 2>/dev/null || true
elif [ -f "/etc/.intellishell" ]; then
  printf '%s\0' "/etc/.intellishell"
fi"#
}

pub(super) fn find_dir_intellishell_files_command(dir: &str) -> String {
    let target = if dir == "/" {
        "/.intellishell".to_string()
    } else {
        format!("{}/.intellishell", dir.trim_end_matches('/'))
    };
    let q = shell_words::quote(&target);
    format!(
        "if [ -d {q} ]; then find -H {q} -type f ! -name '.*' -print0 2>/dev/null || true; elif [ -f {q} ]; then \
         printf '%s\\0' {q}; fi"
    )
}

pub(super) fn check_path_kind_command(path: &str) -> String {
    let q = shell_words::quote(path);
    format!("if [ -d {q} ]; then printf 'dir\\n'; elif [ -e {q} ]; then printf 'file\\n'; else printf 'missing\\n'; fi")
}

pub(super) fn read_file_command(path: &str) -> String {
    format!("cat -- {}", shell_words::quote(path))
}

pub(super) fn is_handshake_echo(line: &str) -> bool {
    let trimmed = line.trim();
    super::is_common_stty_echo(trimmed)
        || super::is_echo_of_init_sentinel(trimmed)
        || trimmed.starts_with("PS1=")
        || trimmed.starts_with("PS2=")
        || trimmed.starts_with("PROMPT=")
        || trimmed.starts_with("RPROMPT=")
        || trimmed.starts_with("PROMPT_COMMAND=")
        || trimmed.starts_with("setopt HIST_IGNORE_SPACE")
        || trimmed.starts_with("x=\"123\"")
        || trimmed.starts_with("[ -n \"$BASH_VERSION\"")
        || trimmed.starts_with("[ -n \"$ZSH_VERSION\"")
        || trimmed.contains("echo __PROBE_")
        || trimmed.contains("echo __POSIX_")
        || trimmed.contains("echo \"BASH:")
        || trimmed.contains("echo \"ZSH:")
        || trimmed.contains("echo \"FISH:")
        || trimmed.contains("echo \"PS:")
        || trimmed.contains("BASH:$BASH_VERSION")
        || trimmed.contains("ZSH:$ZSH_VERSION")
        || trimmed.contains("FISH:$FISH_VERSION")
        || trimmed.contains("PS:$PSVersionTable")
        || trimmed.contains("__PROBE_''START__")
        || trimmed.contains("__POSIX_''OK__")
        || trimmed.contains("echo \"bash\"")
        || trimmed.contains("echo \"zsh\"")
        || trimmed.contains("echo \"$0\"")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_bash_setup_script_preserves_prompt_command() {
        let bash = RemoteShell::Bash;
        let handshake_setup = bash.handshake_setup_command(80, 24);
        let setup = bash.setup_script(80, 24, &[], None);

        // Must not unset PROMPT_COMMAND during handshake or setup
        assert!(!handshake_setup.contains("unset PROMPT_COMMAND"));
        assert!(!handshake_setup.contains("PROMPT_COMMAND=\"\""));
        assert!(!setup.contains("unset PROMPT_COMMAND"));

        // Must support both array PROMPT_COMMAND (Bash 5.1+) and newline-separated scalar PROMPT_COMMAND,
        // capturing $? before user hooks and emitting IntelliShellDone after user hooks.
        assert!(
            setup.contains(
                "__intelli_shell_pre_prompt() { __intelli_shell_status=$?; return $__intelli_shell_status; }"
            )
        );
        assert!(setup.contains("local __e=${__intelli_shell_status:-$?}; unset __intelli_shell_status;"));
        assert!(
            setup.contains(
                "PROMPT_COMMAND=(__intelli_shell_pre_prompt \"${PROMPT_COMMAND[@]}\" __intelli_shell_prompt)"
            )
        );
        assert!(setup.contains(
            "PROMPT_COMMAND=\"__intelli_shell_pre_prompt\"${PROMPT_COMMAND:+$'\\n'\"$PROMPT_COMMAND\"}$'\\n'\"\
             __intelli_shell_prompt\""
        ));
        assert!(!setup.contains("${PROMPT_COMMAND:+$'\\n'$PROMPT_COMMAND}\""));
    }

    #[test]
    fn test_zsh_setup_script_preserves_savehist() {
        let zsh = RemoteShell::Zsh;
        let setup = zsh.setup_script(80, 24, &[], None);

        // Must not contain SAVEHIST=0 or unbacked fc -p
        assert!(!setup.contains("SAVEHIST=0"));
        assert!(!setup.contains("fc -p"));
        // Must preserve space-prefixed ignore
        assert!(setup.contains("setopt HIST_IGNORE_SPACE"));
        // Must configure precmd hook with direct printf (no subshell forking)
        assert!(
            setup.contains(
                "__intelli_shell_pre_prompt() { __intelli_shell_status=$?; return $__intelli_shell_status; }"
            )
        );
        assert!(setup.contains(
            "__intelli_shell_prompt() { local __e=${__intelli_shell_status:-$?}; unset __intelli_shell_status; stty \
             -echo 2>/dev/null; printf"
        ));
        assert!(!setup.contains("\"${precmd_functions[@]}\""));
        assert!(setup.contains(
            "precmd_functions=(__intelli_shell_pre_prompt ${precmd_functions[@]:-} __intelli_shell_prompt);"
        ));
    }

    #[test]
    fn test_zsh_setup_script_preserves_existing_precmd() {
        let zsh = RemoteShell::Zsh;
        let setup = zsh.setup_script(80, 24, &[], None);
        assert!(!setup.contains("\"${precmd_functions[@]}\""));
        assert!(setup.contains(
            "precmd_functions=(__intelli_shell_pre_prompt ${precmd_functions[@]:-} __intelli_shell_prompt);"
        ));
    }

    #[test]
    fn test_posix_single_quote_telemetry_resilience() {
        let active = [("awk_metric", "awk '{print $1}' /proc/loadavg")];

        // KnownPosix should safely encapsulate snippets in shell functions rather than breaking PS1='$(...)'
        let posix = RemoteShell::KnownPosix("ash".to_string());
        let posix_setup = posix.setup_script(80, 24, &active, None);

        assert!(posix_setup.contains("__intelli_shell_ps1()"));
        assert!(posix_setup.contains("PS1='$(__intelli_shell_ps1)'"));
        assert!(posix_setup.contains("awk '{print $1}' /proc/loadavg"));
        assert!(!posix_setup.contains("$(("));

        // Bash and Zsh
        let bash_setup = RemoteShell::Bash.setup_script(80, 24, &active, None);
        assert!(bash_setup.contains("awk '{print $1}' /proc/loadavg"));
        assert!(!bash_setup.contains("$(("));
        let zsh_setup = RemoteShell::Zsh.setup_script(80, 24, &active, None);
        assert!(zsh_setup.contains("awk '{print $1}' /proc/loadavg"));
        assert!(!zsh_setup.contains("$(("));
    }

    #[test]
    fn test_posix_telemetry_runs_cleanly_in_dash_without_arithmetic_expansion_error() {
        let active = [
            ("git_branch", "echo main"),
            ("dirty", "test -n \"$(echo x)\" && echo '*'"),
        ];
        let posix = RemoteShell::KnownPosix("dash".to_string());
        let setup = posix.setup_script(80, 24, &active, Some("nonce1"));
        assert!(!setup.contains("$(("));

        let script = format!("{setup}\n__intelli_shell_ps1\n");
        let out = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(&script)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "/bin/sh failed with status={} stderr={}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("1337;Ext;nonce1;git_branch=main"), "stdout={stdout:?}");
        assert!(stdout.contains("1337;Ext;nonce1;dirty=*"), "stdout={stdout:?}");
        assert!(stdout.contains("1337;IntelliShellDone=nonce1;0"), "stdout={stdout:?}");
    }

    #[test]
    fn test_bash_setup_script_preserves_existing_histignore_and_histcontrol() {
        let bash = RemoteShell::Bash;
        let setup = bash.setup_script(80, 24, &[], None);
        assert!(setup.contains(r#"HISTCONTROL="${HISTCONTROL:+$HISTCONTROL:}ignorespace""#));
        assert!(setup.contains("set -o history"));

        let precheck = bash.precheck_command().unwrap();
        assert!(precheck.contains(r#"HISTCONTROL="${HISTCONTROL:+$HISTCONTROL:}ignorespace""#));
    }

    #[test]
    fn test_setup_script_disables_echo_immediately_after_handshake() {
        let shells = [
            RemoteShell::Bash,
            RemoteShell::Zsh,
            RemoteShell::KnownPosix("ash".to_string()),
        ];
        for shell in &shells {
            let handshake = shell.handshake_setup_command(80, 24);
            assert!(
                handshake.contains("stty -echo"),
                "Handshake for {shell:?} must disable echo"
            );
            let setup = shell.setup_script(80, 24, &[], None);
            assert!(
                setup.contains("stty -echo"),
                "Setup script for {shell:?} must disable echo"
            );
        }
    }

    #[test]
    fn test_setup_script_recovers_history_when_no_history_false() {
        let bash = RemoteShell::Bash;
        let setup = bash.setup_script(80, 24, &[], None);
        assert!(setup.contains("set -o history 2>/dev/null;"));
    }

    #[test]
    fn test_setup_script_suppresses_history_when_no_history_true() {
        let bash = RemoteShell::Bash;
        let precheck = bash.precheck_command().unwrap();
        // During precheck verification, history is suppressed to avoid pollution
        assert!(precheck.contains("set +o history 2>/dev/null"));
    }

    #[test]
    fn test_posix_fallback_handles_nested_subshells() {
        let posix_shells = [
            RemoteShell::Bash,
            RemoteShell::Zsh,
            RemoteShell::KnownPosix("ash".to_string()),
            RemoteShell::Unknown("custom_sh".to_string()),
        ];
        for shell in &posix_shells {
            let init_cmd = shell.handshake_init_command("__START__", "__END__");
            assert!(
                init_cmd.contains("(whoami 2>/dev/null || id -un 2>/dev/null || printf '%s\\n' \"${USER:-unknown}\")")
            );
            assert!(init_cmd.contains(
                "(hostname 2>/dev/null || uname -n 2>/dev/null || cat /etc/hostname 2>/dev/null || printf 'remote\\n')"
            ));
        }

        assert_eq!(RemoteShell::Bash.wrap_for_remote_exec("echo 1"), "bash -c 'echo 1'");
        assert_eq!(RemoteShell::Zsh.wrap_for_remote_exec("echo 1"), "zsh -c 'echo 1'");
        assert_eq!(
            RemoteShell::KnownPosix("ash".to_string()).wrap_for_remote_exec("echo 1"),
            "ash -c 'echo 1'"
        );
        assert_eq!(
            RemoteShell::KnownPosix("busybox".to_string()).wrap_for_remote_exec("echo 1"),
            "busybox sh -c 'echo 1'"
        );
        assert_eq!(
            RemoteShell::Unknown("custom".to_string()).wrap_for_remote_exec("echo 1"),
            "sh -c 'echo 1'"
        );
    }

    #[test]
    fn test_posix_command_echo_filtering() {
        let bash = RemoteShell::Bash;
        assert!(bash.is_command_echo("stty cols 80 rows 24"));
        assert!(bash.is_command_echo("PS1=\"\""));
        assert!(bash.is_command_echo("PROMPT_COMMAND=\"__intelli_shell_prompt\""));
        assert!(bash.is_command_echo("setopt HIST_IGNORE_SPACE 2>/dev/null"));
        assert!(bash.is_command_echo("echo \"__INTELLI_SHELL_INIT_START__\""));
        assert!(bash.is_command_echo("echo \"bash\""));
        assert!(bash.is_command_echo("echo __POSIX_''OK__"));

        // Non-echo lines
        assert!(!bash.is_command_echo("echo hello"));
        assert!(!bash.is_command_echo("this output has echo in middle"));
        assert!(!bash.is_command_echo("regular terminal output"));
        assert!(!bash.is_command_echo(""));

        // Unknown shell fallback
        let unknown = RemoteShell::Unknown("custom_sh".to_string());
        assert!(unknown.is_command_echo("stty cols 80"));
        assert!(unknown.is_command_echo("Write-Output \"__PWSH_OK__\""));
        assert!(unknown.is_command_echo("function fish_prompt; end;"));
        assert!(!unknown.is_command_echo("echo hello"));
        assert!(!unknown.is_command_echo("Write-Output 'normal message'"));
    }

    #[test]
    fn test_posix_exit_status_busybox_wrapper_and_handshake_hygiene() {
        // KnownPosix __intelli_shell_ps1 must restore $__e
        let ash = RemoteShell::KnownPosix("ash".to_string());
        let ash_setup = ash.setup_script(80, 24, &[("git_branch", "git branch")], None);
        assert!(ash_setup.contains("return $__e; };"));
        assert!(ash_setup.contains(r"tr -d '\r\n\007\033'"));

        // BusyBox wrapper_exec must invoke `exec busybox sh`
        let busybox = RemoteShell::KnownPosix("busybox".to_string());
        assert_eq!(busybox.wrapper_exec("busybox"), Some("exec busybox sh".to_string()));

        // Bash handshake setup must clean up probe history and disable readline/bracketed paste
        let bash_hs = RemoteShell::Bash.handshake_setup_command(80, 24);
        assert!(bash_hs.contains("history -d -1"));
        assert!(bash_hs.contains("*__PROBE_*|*__POSIX_*|*stty\\ -echo*"));
        assert!(bash_hs.contains("set +o history"));
        assert!(bash_hs.contains("bind 'set enable-bracketed-paste off'"));

        // Zsh handshake setup must suppress history and PROMPT_SP (without toggling zle mid-stream)
        let zsh_hs = RemoteShell::Zsh.handshake_setup_command(80, 24);
        assert!(zsh_hs.contains("setopt HIST_IGNORE_SPACE"));
        assert!(zsh_hs.contains("HISTORY_IGNORE="));
        assert!(zsh_hs.contains("*__PROBE_*"));
        assert!(zsh_hs.contains("unsetopt PROMPT_CR PROMPT_SP"));
    }

    #[test]
    fn test_unknown_handshake_init_command_uses_single_braces() {
        let unknown = RemoteShell::Unknown("custom_sh".to_string());
        let init_cmd = unknown.handshake_init_command("__START__", "__END__");
        assert!(!init_cmd.contains("{{"));
        assert!(!init_cmd.contains("}}"));
        assert!(init_cmd.contains("{ [ -n \"$ZSH_VERSION\" ] && echo \"zsh\"; }"));

        let known_posix = RemoteShell::KnownPosix("ash".to_string());
        let known_init = known_posix.handshake_init_command("__START__", "__END__");
        assert!(!known_init.contains("{{"));
        assert!(!known_init.contains("}}"));
        assert!(known_init.contains("{ [ -n \"$ZSH_VERSION\" ] && echo \"zsh\"; }"));
    }

    #[test]
    fn test_posix_multiplex_and_read_file_precedence_and_dash_paths() {
        let cmd = super::format_multiplex_command("/nonexistent_intelli_shell_dir", "echo A; echo B");
        let out = std::process::Command::new("/bin/sh")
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

        let dir = tempfile::tempdir().unwrap();
        let dash_dir = dir.path().join("-L");
        let dash_file = dir.path().join("-n");
        std::fs::create_dir(&dash_dir).unwrap();
        std::fs::write(&dash_file, "dash_file_ok").unwrap();

        let cd_cmd = super::format_multiplex_command("-L", "pwd");
        let cd_out = std::process::Command::new("/bin/sh")
            .current_dir(dir.path())
            .arg("-c")
            .arg(&cd_cmd)
            .output()
            .unwrap();
        assert!(
            cd_out.status.success(),
            "cd -- '-L' should succeed, stderr={}",
            String::from_utf8_lossy(&cd_out.stderr)
        );

        let cat_cmd = super::read_file_command("-n");
        let cat_out = std::process::Command::new("/bin/sh")
            .current_dir(dir.path())
            .arg("-c")
            .arg(&cat_cmd)
            .output()
            .unwrap();
        assert!(cat_out.status.success());
        assert_eq!(String::from_utf8_lossy(&cat_out.stdout), "dash_file_ok");
    }

    #[test]
    fn test_bash_precheck_preserves_last_real_history_entry_with_histcontrol_ignorespace() {
        let Ok(precheck) = RemoteShell::Bash.precheck_command().ok_or(()) else {
            return;
        };
        if std::process::Command::new("bash").arg("--version").output().is_err() {
            return;
        }
        for histcontrol in ["ignoreboth", ""] {
            let mut child = std::process::Command::new("bash")
                .args(["--norc", "--noprofile", "-i"])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            {
                use std::io::Write;
                let stdin = child.stdin.as_mut().unwrap();
                writeln!(stdin, "HISTCONTROL={histcontrol}").unwrap();
                writeln!(stdin, "set -o history").unwrap();
                writeln!(stdin, "history -s 'echo user_real_cmd'").unwrap();
                stdin.write_all(precheck.as_bytes()).unwrap();
                writeln!(stdin, "set -o history").unwrap();
                writeln!(stdin, "echo '---HIST---'").unwrap();
                writeln!(stdin, "history").unwrap();
                writeln!(stdin, "exit").unwrap();
            }
            let out = child.wait_with_output().unwrap();
            let stdout = String::from_utf8_lossy(&out.stdout);
            let hist_section = stdout.split("---HIST---").nth(1).unwrap_or("");
            assert!(
                hist_section.contains("echo user_real_cmd"),
                "HISTCONTROL={histcontrol:?}: precheck deleted user's last history entry:\n{hist_section}"
            );
            assert!(
                !hist_section.contains("__POSIX_"),
                "HISTCONTROL={histcontrol:?}: precheck command leaked into history:\n{hist_section}"
            );
        }
    }

    #[test]
    #[cfg(unix)]
    fn test_posix_workspace_discovery_skips_unreadable_subdirs() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let home_is = tmp.path().join(".intellishell");
        let locked = home_is.join("locked");
        std::fs::create_dir_all(&locked).unwrap();
        let visible = home_is.join("cmds.sh");
        std::fs::write(&visible, "echo ok").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();

        let script = super::find_workspace_files_script().replace("/etc/.intellishell", &home_is.to_string_lossy());
        let out = std::process::Command::new("/bin/sh")
            .env("HOME", tmp.path())
            .current_dir(tmp.path())
            .arg("-c")
            .arg(&script)
            .output()
            .unwrap();

        let _ = std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755));

        assert!(
            out.status.success(),
            "Workspace discovery failed on unreadable subdir (status={}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains(&visible.to_string_lossy().to_string()));
    }

    #[test]
    fn test_posix_wrap_for_remote_exec_handles_quotes_and_backslashes_under_fish_and_sh() {
        if std::process::Command::new("fish").arg("--version").output().is_err() {
            return;
        }
        let bash = RemoteShell::Bash;

        let dir_quote = tempfile::tempdir().unwrap();
        let subdir_quote = dir_quote.path().join("it's dir");
        std::fs::create_dir_all(&subdir_quote).unwrap();

        let dir_backslash = tempfile::tempdir().unwrap();
        let subdir_backslash = dir_backslash.path().join(r"a\b");
        std::fs::create_dir_all(&subdir_backslash).unwrap();

        let dir_trailing_bs = tempfile::tempdir().unwrap();
        let subdir_trailing_bs = dir_trailing_bs.path().join("trail\\");
        std::fs::create_dir_all(&subdir_trailing_bs).unwrap();

        for (target_dir, expected) in [
            (&subdir_quote, "QUOTE_OK"),
            (&subdir_backslash, "BS_OK"),
            (&subdir_trailing_bs, "TRAIL_BS_OK"),
        ] {
            let cwd_str = target_dir.to_string_lossy();
            let inner = bash.format_multiplex_command(&cwd_str, &format!("echo {expected}"));
            let wrapped = bash.wrap_for_remote_exec(&inner);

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
}
