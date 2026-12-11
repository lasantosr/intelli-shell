use std::path::Path;

use super::{SshConnectionSpec, paths::format_local_command_barrier};

fn append_control_path_arg(args: &mut Vec<String>, control_socket_path: &Path) {
    #[cfg(not(windows))]
    {
        args.push("-o".to_string());
        args.push(format!(
            "ControlPath=\"{}\"",
            control_socket_path.display().to_string().replace('%', "%%")
        ));
    }
    #[cfg(windows)]
    {
        let _ = (args, control_socket_path);
    }
}

fn append_common_connection_args(args: &mut Vec<String>, spec: &SshConnectionSpec) {
    if let Some(port) = spec.port {
        args.push("-p".to_string());
        args.push(port.to_string());
    }
    if let Some(identity) = &spec.identity {
        args.push("-i".to_string());
        args.push(identity.display().to_string());
    }
    if let Some(login_name) = &spec.login_name {
        args.push("-l".to_string());
        args.push(login_name.clone());
    }
}

pub(crate) fn build_interactive_ssh_args(
    spec: &SshConnectionSpec,
    control_socket_path: &Path,
    ready_flag_path: &Path,
    exec_command: Option<&str>,
) -> Vec<String> {
    let mut args = vec!["-t".to_string()];
    #[cfg(not(windows))]
    {
        args.push("-o".to_string());
        args.push("ControlMaster=yes".to_string());
    }
    append_control_path_arg(&mut args, control_socket_path);

    args.push("-o".to_string());
    args.push("PermitLocalCommand=yes".to_string());
    args.push("-o".to_string());
    args.push(format_local_command_barrier(ready_flag_path));

    append_common_connection_args(&mut args, spec);
    append_filtered_extra_args(
        &mut args,
        &spec.extra_args,
        is_stripped_interactive_bool_flag,
        is_stripped_interactive_arg_flag,
    );

    args.push("--".to_string());
    args.push(spec.destination.clone());

    if let Some(cmd_str) = exec_command {
        args.push(cmd_str.to_string());
    } else if let Some(shell) = &spec.shell {
        args.push(format!("exec {}", shell_words::quote(shell)));
    }

    args
}

fn is_stripped_interactive_bool_flag(c: char) -> bool {
    matches!(c, 'T' | 'N' | 'f' | 'n' | 'G')
}

fn is_stripped_interactive_arg_flag(c: char) -> bool {
    matches!(c, 'S' | 'O' | 'W')
}

fn is_stripped_multiplex_bool_flag(c: char) -> bool {
    matches!(c, 't' | 'T' | 'N' | 'f' | 'n' | 'M' | 'G')
}

fn is_stripped_multiplex_arg_flag(c: char) -> bool {
    matches!(c, 'L' | 'R' | 'D' | 'W' | 'S' | 'O' | 'w')
}

fn is_ssh_arg_flag(c: char) -> bool {
    matches!(
        c,
        'B' | 'b'
            | 'c'
            | 'D'
            | 'E'
            | 'e'
            | 'F'
            | 'I'
            | 'i'
            | 'J'
            | 'L'
            | 'l'
            | 'm'
            | 'O'
            | 'o'
            | 'P'
            | 'p'
            | 'Q'
            | 'R'
            | 'S'
            | 'W'
            | 'w'
    )
}

pub(crate) fn validate_extra_args(extra_args: &[String]) -> crate::errors::Result<()> {
    let mut iter = extra_args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--" {
            if let Some(unexpected) = iter.next() {
                return Err(crate::errors::AppError::UserFacing(
                    crate::errors::UserFacingError::RemoteSessionFailed(format!(
                        "Unexpected positional argument '{unexpected}' after '--' in extra SSH options"
                    )),
                ));
            }
            break;
        }
        if let Some(cluster) = arg.strip_prefix('-')
            && !cluster.is_empty()
            && !cluster.starts_with('-')
        {
            for (idx, ch) in cluster.char_indices() {
                if is_ssh_arg_flag(ch) {
                    let rest = &cluster[idx..];
                    if rest.len() == ch.len_utf8() {
                        let _ = iter.next();
                    }
                    break;
                }
            }
            continue;
        }
        return Err(crate::errors::AppError::UserFacing(
            crate::errors::UserFacingError::RemoteSessionFailed(format!(
                "Unexpected positional or unsupported argument '{arg}' in extra SSH options"
            )),
        ));
    }
    Ok(())
}

fn append_filtered_extra_args(
    args: &mut Vec<String>,
    extra_args: &[String],
    is_stripped_bool: fn(char) -> bool,
    is_stripped_arg: fn(char) -> bool,
) {
    let mut iter = extra_args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--" {
            continue;
        }
        if let Some(cluster) = arg.strip_prefix('-')
            && !cluster.is_empty()
            && !cluster.starts_with('-')
        {
            let mut kept = String::with_capacity(arg.len());
            kept.push('-');
            let mut needs_next_arg = false;

            for (idx, ch) in cluster.char_indices() {
                if is_stripped_bool(ch) {
                    continue;
                }
                if is_stripped_arg(ch) {
                    let rest = &cluster[idx + ch.len_utf8()..];
                    if rest.is_empty() {
                        let _ = iter.next();
                    }
                    break;
                }
                if is_ssh_arg_flag(ch) {
                    let rest = &cluster[idx..];
                    kept.push_str(rest);
                    if rest.len() == ch.len_utf8() {
                        needs_next_arg = true;
                    }
                    break;
                }
                kept.push(ch);
            }

            if kept.len() > 1 {
                args.push(kept);
                if needs_next_arg && let Some(val) = iter.next() {
                    args.push(val.clone());
                }
            }
            continue;
        }
        args.push(arg.clone());
    }
}

pub(crate) fn build_multiplexed_ssh_args(
    control_socket_path: &Path,
    spec: &SshConnectionSpec,
    command: &str,
) -> Vec<String> {
    let mut args = vec![
        "-T".to_string(),
        "-n".to_string(),
        "-o".to_string(),
        "ClearAllForwardings=yes".to_string(),
        "-o".to_string(),
        "ControlMaster=no".to_string(),
        "-o".to_string(),
        "PermitLocalCommand=no".to_string(),
    ];
    #[cfg(not(windows))]
    {
        args.push("-o".to_string());
        args.push("BatchMode=yes".to_string());
    }
    append_control_path_arg(&mut args, control_socket_path);
    append_common_connection_args(&mut args, spec);
    append_filtered_extra_args(
        &mut args,
        &spec.extra_args,
        is_stripped_multiplex_bool_flag,
        is_stripped_multiplex_arg_flag,
    );

    args.push("--".to_string());
    args.push(spec.destination.clone());
    args.push(command.to_string());

    args
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    #[test]
    fn test_build_interactive_ssh_args_default_flags() {
        let spec = SshConnectionSpec {
            destination: "user@host.example.com".to_string(),
            port: Some(2222),
            identity: Some(PathBuf::from("/keys/custom_id")),
            login_name: Some("testuser".to_string()),
            shell: Some("zsh".to_string()),
            extra_args: vec!["-o".to_string(), "ForwardAgent=yes".to_string()],
        };
        let control_socket = Path::new("/tmp/sock/s.sock");
        let ready_flag = Path::new("/tmp/sock/ready.flag");

        let args = build_interactive_ssh_args(&spec, control_socket, ready_flag, None);

        assert!(args.contains(&"-t".to_string()));
        assert!(args.contains(&"PermitLocalCommand=yes".to_string()));
        assert!(!args.iter().any(|a| a.contains("StrictHostKeyChecking")));
        assert!(args.contains(&"-p".to_string()));
        assert!(args.contains(&"2222".to_string()));
        assert!(args.contains(&"-i".to_string()));
        assert!(args.contains(&"/keys/custom_id".to_string()));
        assert!(args.contains(&"-l".to_string()));
        assert!(args.contains(&"testuser".to_string()));
        assert!(args.contains(&"ForwardAgent=yes".to_string()));
        assert!(args.contains(&"--".to_string()));
        assert!(args.contains(&"user@host.example.com".to_string()));
        assert_eq!(args.last().unwrap(), "exec zsh");
    }

    #[test]
    fn test_build_interactive_ssh_args_custom_exec_command_and_hostkey_override() {
        let spec = SshConnectionSpec {
            destination: "server.local".to_string(),
            port: None,
            identity: None,
            login_name: None,
            shell: Some("bash".to_string()),
            extra_args: vec!["-o".to_string(), "StrictHostKeyChecking=no".to_string()],
        };
        let control_socket = Path::new("/tmp/sock/s.sock");
        let ready_flag = Path::new("/tmp/sock/ready.flag");

        let args = build_interactive_ssh_args(&spec, control_socket, ready_flag, Some("uname -a"));

        assert!(args.contains(&"StrictHostKeyChecking=no".to_string()));
        assert_eq!(args.last().unwrap(), "uname -a");
    }

    #[test]
    #[cfg(not(windows))]
    fn test_build_interactive_ssh_args_escapes_percent_in_control_path() {
        let spec = SshConnectionSpec {
            destination: "example.com".to_string(),
            port: None,
            identity: None,
            login_name: None,
            shell: None,
            extra_args: vec![],
        };
        let control_socket = Path::new("/tmp/test%dir/s%1.sock");
        let ready_flag = Path::new("/tmp/test%dir/ready.flag");

        let args = build_interactive_ssh_args(&spec, control_socket, ready_flag, None);

        let control_path_arg = args
            .iter()
            .find(|arg| arg.starts_with("ControlPath="))
            .expect("ControlPath argument present on non-Windows");
        assert!(
            control_path_arg.contains("/tmp/test%%dir/s%%1.sock"),
            "Expected '%' escaped as '%%' in ControlPath, got: {control_path_arg}"
        );
    }

    #[test]
    fn test_build_interactive_ssh_args_strips_w_forwarding() {
        let control_socket = Path::new("/tmp/s.sock");
        let ready_flag = Path::new("/tmp/ready.flag");
        let spec = SshConnectionSpec {
            destination: "user@host".to_string(),
            port: None,
            identity: None,
            login_name: None,
            shell: None,
            extra_args: vec![
                "-W".to_string(),
                "internal.host:22".to_string(),
                "-Wother.host:22".to_string(),
                "-v".to_string(),
            ],
        };
        let args = build_interactive_ssh_args(&spec, control_socket, ready_flag, None);
        assert!(!args.contains(&"-W".to_string()));
        assert!(!args.contains(&"internal.host:22".to_string()));
        assert!(!args.contains(&"-Wother.host:22".to_string()));
        assert!(args.contains(&"-v".to_string()));
    }

    #[test]
    fn test_build_multiplexed_ssh_args_strips_forbidden_flags() {
        let control_socket = Path::new("/tmp/sock/s.sock");
        let spec = SshConnectionSpec {
            destination: "target.example.com".to_string(),
            port: Some(2202),
            identity: Some(PathBuf::from("/keys/id")),
            login_name: Some("deploy".to_string()),
            shell: None,
            extra_args: vec![
                "-t".to_string(),
                "-tt".to_string(),
                "-T".to_string(),
                "-N".to_string(),
                "-f".to_string(),
                "-n".to_string(),
                "-M".to_string(),
                "-G".to_string(),
                "-S".to_string(),
                "/tmp/other.sock".to_string(),
                "-S/tmp/attached.sock".to_string(),
                "-O".to_string(),
                "check".to_string(),
                "-Ostop".to_string(),
                "-w".to_string(),
                "0:0".to_string(),
                "-w1:1".to_string(),
                "-L8080:localhost:80".to_string(),
                "-R9090:localhost:90".to_string(),
                "-D1080".to_string(),
                "-o".to_string(),
                "ServerAliveInterval=60".to_string(),
                "-F".to_string(),
                "/etc/ssh/custom_config".to_string(),
                "-J".to_string(),
                "bastion.example.com".to_string(),
            ],
        };

        let args = build_multiplexed_ssh_args(control_socket, &spec, "systemctl status nginx");

        assert_eq!(args[0], "-T");
        assert_eq!(args[1], "-n");
        assert_eq!(args.iter().filter(|a| *a == "-n").count(), 1);
        #[cfg(not(windows))]
        assert!(args.contains(&"BatchMode=yes".to_string()));
        assert!(args.contains(&"ClearAllForwardings=yes".to_string()));
        assert!(args.contains(&"ControlMaster=no".to_string()));

        assert!(!args.contains(&"-tt".to_string()));
        assert!(!args.contains(&"-N".to_string()));
        assert!(!args.contains(&"-f".to_string()));
        assert!(!args.contains(&"-M".to_string()));
        assert!(!args.contains(&"-G".to_string()));
        assert!(!args.contains(&"-S".to_string()));
        assert!(!args.contains(&"/tmp/other.sock".to_string()));
        assert!(!args.iter().any(|a| a.starts_with("-S")));
        assert!(!args.contains(&"-O".to_string()));
        assert!(!args.contains(&"check".to_string()));
        assert!(!args.iter().any(|a| a.starts_with("-O")));
        assert!(!args.contains(&"-w".to_string()));
        assert!(!args.contains(&"0:0".to_string()));
        assert!(!args.iter().any(|a| a.starts_with("-w")));
        assert!(!args.iter().any(|a| a.starts_with("-L")));
        assert!(!args.iter().any(|a| a.starts_with("-R")));
        assert!(!args.iter().any(|a| a.starts_with("-D")));

        assert!(args.contains(&"ServerAliveInterval=60".to_string()));
        assert!(args.contains(&"-F".to_string()));
        assert!(args.contains(&"/etc/ssh/custom_config".to_string()));
        assert!(args.contains(&"-J".to_string()));
        assert!(args.contains(&"bastion.example.com".to_string()));
        assert!(args.contains(&"-p".to_string()));
        assert!(args.contains(&"2202".to_string()));
        assert!(args.contains(&"-i".to_string()));
        assert!(args.contains(&"/keys/id".to_string()));
        assert!(args.contains(&"-l".to_string()));
        assert!(args.contains(&"deploy".to_string()));

        let len = args.len();
        assert_eq!(args[len - 3], "--");
        assert_eq!(args[len - 2], "target.example.com");
        assert_eq!(args[len - 1], "systemctl status nginx");
    }

    #[test]
    fn test_append_common_connection_args() {
        let spec = SshConnectionSpec {
            destination: "host".to_string(),
            port: Some(2222),
            identity: Some(PathBuf::from("/path/to/key")),
            login_name: Some("alice".to_string()),
            shell: None,
            extra_args: Vec::new(),
        };
        let mut args = Vec::new();
        append_common_connection_args(&mut args, &spec);
        assert_eq!(args, vec!["-p", "2222", "-i", "/path/to/key", "-l", "alice"]);

        let empty_spec = SshConnectionSpec {
            destination: "host".to_string(),
            port: None,
            identity: None,
            login_name: None,
            shell: None,
            extra_args: Vec::new(),
        };
        let mut empty_args = Vec::new();
        append_common_connection_args(&mut empty_args, &empty_spec);
        assert!(empty_args.is_empty());
    }

    #[test]
    fn test_multiplexed_args_strips_two_token_forwarding_flags() {
        let spec = SshConnectionSpec {
            destination: "target.example.com".to_string(),
            port: None,
            identity: None,
            login_name: None,
            shell: None,
            extra_args: vec![
                "-L".to_string(),
                "8080:localhost:80".to_string(),
                "-R".to_string(),
                "9090:localhost:90".to_string(),
                "-D".to_string(),
                "1080".to_string(),
                "-W".to_string(),
                "host:22".to_string(),
                "-L1234:localhost:1234".to_string(),
                "-R5678:localhost:5678".to_string(),
                "-D9999".to_string(),
                "-Whost:2222".to_string(),
                "-v".to_string(),
            ],
        };
        let control_socket = PathBuf::from("/tmp/sock");
        let args = build_multiplexed_ssh_args(&control_socket, &spec, "pwd");

        // Forwarding flags and their operands must be stripped
        assert!(!args.contains(&"-L".to_string()));
        assert!(!args.contains(&"8080:localhost:80".to_string()));
        assert!(!args.contains(&"-R".to_string()));
        assert!(!args.contains(&"9090:localhost:90".to_string()));
        assert!(!args.contains(&"-D".to_string()));
        assert!(!args.contains(&"1080".to_string()));
        assert!(!args.contains(&"-W".to_string()));
        assert!(!args.contains(&"host:22".to_string()));
        assert!(!args.iter().any(|a| a.starts_with("-L")));
        assert!(!args.iter().any(|a| a.starts_with("-R")));
        assert!(!args.iter().any(|a| a.starts_with("-D")));
        assert!(!args.iter().any(|a| a.starts_with("-W")));

        // Retains legitimate extra arguments like -v
        assert!(args.contains(&"-v".to_string()));

        // Check positional trailing arguments
        let len = args.len();
        assert_eq!(args[len - 3], "--");
        assert_eq!(args[len - 2], "target.example.com");
        assert_eq!(args[len - 1], "pwd");
    }

    #[test]
    fn test_interactive_ssh_args_quotes_shell_fallback() {
        let spec = SshConnectionSpec {
            destination: "target.example.com".to_string(),
            port: None,
            identity: None,
            login_name: None,
            shell: Some("/custom path/to/my shell".to_string()),
            extra_args: Vec::new(),
        };
        let control_socket = PathBuf::from("/tmp/sock");
        let ready_flag = PathBuf::from("/tmp/flag");
        let args = build_interactive_ssh_args(&spec, &control_socket, &ready_flag, None);

        let last_arg = args.last().expect("must have last argument");
        assert_eq!(last_arg, "exec '/custom path/to/my shell'");
    }

    #[test]
    fn test_build_interactive_ssh_args_hostkey_override_case_insensitive() {
        let control_socket = Path::new("/tmp/sock/s.sock");
        let ready_flag = Path::new("/tmp/sock/ready.flag");

        for extra_args in [
            vec!["-o".to_string(), "stricthostkeychecking=no".to_string()],
            vec!["-ostricthostkeychecking=no".to_string()],
            vec!["-o".to_string(), "STRICTHOSTKEYCHECKING=yes".to_string()],
        ] {
            let spec = SshConnectionSpec {
                destination: "server.local".to_string(),
                port: None,
                identity: None,
                login_name: None,
                shell: None,
                extra_args,
            };
            let args = build_interactive_ssh_args(&spec, control_socket, ready_flag, None);
            assert!(
                !args.contains(&"StrictHostKeyChecking=accept-new".to_string()),
                "Should never inject StrictHostKeyChecking=accept-new: {args:?}"
            );
        }
    }

    #[test]
    fn test_build_multiplexed_ssh_args_combined_short_flags_and_permit_local_command() {
        let control_socket = Path::new("/tmp/sock/s.sock");
        let spec = SshConnectionSpec {
            destination: "target.example.com".to_string(),
            port: None,
            identity: None,
            login_name: None,
            shell: None,
            extra_args: vec![
                "-tv".to_string(),
                "-Nf".to_string(),
                "-Mn".to_string(),
                "-ttt".to_string(),
                "-vL8080:localhost:80".to_string(),
                "-to".to_string(),
                "ServerAliveInterval=30".to_string(),
                "-oForwardAgent=no".to_string(),
            ],
        };

        let args = build_multiplexed_ssh_args(control_socket, &spec, "pwd");

        assert!(args.contains(&"PermitLocalCommand=no".to_string()));
        assert!(args.contains(&"-v".to_string()));
        assert_eq!(args.iter().filter(|a| a.as_str() == "-v").count(), 2);
        assert!(args.contains(&"-o".to_string()));
        assert!(args.contains(&"ServerAliveInterval=30".to_string()));
        assert!(args.contains(&"-oForwardAgent=no".to_string()));

        assert!(!args.contains(&"-tv".to_string()));
        assert!(!args.contains(&"-Nf".to_string()));
        assert!(!args.contains(&"-Mn".to_string()));
        assert!(!args.contains(&"-ttt".to_string()));
        assert!(!args.iter().any(|a| a.contains("8080:localhost:80")));
    }

    #[test]
    #[cfg(not(windows))]
    fn test_control_path_with_spaces_accepted_by_openssh() {
        let spec = SshConnectionSpec {
            destination: "localhost".to_string(),
            port: None,
            identity: None,
            login_name: None,
            shell: None,
            extra_args: Vec::new(),
        };
        let control_socket = Path::new("/tmp/my dir/s.sock");
        let ready_flag = Path::new("/tmp/my dir/ready.flag");

        for args in [
            build_interactive_ssh_args(&spec, control_socket, ready_flag, None),
            build_multiplexed_ssh_args(control_socket, &spec, "true"),
        ] {
            let output = std::process::Command::new("ssh")
                .arg("-G")
                .args(&args)
                .output()
                .expect("ssh -G should execute");
            assert!(
                output.status.success(),
                "ssh -G failed ({}): stderr={}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                stdout.lines().any(|l| l == "controlpath /tmp/my dir/s.sock"),
                "Expected controlpath /tmp/my dir/s.sock in ssh -G output, got:\n{stdout}"
            );
        }
    }

    #[test]
    #[cfg(not(windows))]
    fn test_extra_args_strip_conflicting_interactive_flags_and_double_dash() {
        let control_socket = Path::new("/tmp/sock/s.sock");
        let ready_flag = Path::new("/tmp/sock/ready.flag");
        let spec = SshConnectionSpec {
            destination: "target.example.com".to_string(),
            port: None,
            identity: None,
            login_name: None,
            shell: None,
            extra_args: vec![
                "-S".to_string(),
                "/tmp/other.sock".to_string(),
                "-T".to_string(),
                "-N".to_string(),
                "-v".to_string(),
                "--".to_string(),
            ],
        };

        let interactive = build_interactive_ssh_args(&spec, control_socket, ready_flag, None);
        assert!(
            !interactive
                .iter()
                .any(|a| a == "-T" || a == "-N" || a == "-S" || a == "/tmp/other.sock"),
            "Conflicting interactive flags must be stripped: {interactive:?}"
        );
        assert!(interactive.contains(&"-v".to_string()));
        assert_eq!(interactive.iter().filter(|a| a.as_str() == "--").count(), 1);
        let output = std::process::Command::new("ssh")
            .arg("-G")
            .args(&interactive)
            .output()
            .expect("ssh -G should execute");
        assert!(
            output.status.success(),
            "stderr={}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.lines().any(|l| l == "controlpath /tmp/sock/s.sock"));
        assert!(stdout.lines().any(|l| l == "hostname target.example.com"));

        let multiplexed = build_multiplexed_ssh_args(control_socket, &spec, "true");
        assert_eq!(multiplexed.iter().filter(|a| a.as_str() == "--").count(), 1);
        let mux_out = std::process::Command::new("ssh")
            .arg("-G")
            .args(&multiplexed)
            .output()
            .expect("ssh -G should execute");
        assert!(
            mux_out.status.success(),
            "stderr={}",
            String::from_utf8_lossy(&mux_out.stderr)
        );
        let mux_stdout = String::from_utf8_lossy(&mux_out.stdout);
        assert!(mux_stdout.lines().any(|l| l == "hostname target.example.com"));
    }

    #[test]
    fn test_validate_extra_args_rejects_positional_and_allows_flags() {
        assert!(validate_extra_args(&[]).is_ok());
        assert!(validate_extra_args(&["-v".into(), "-o".into(), "ForwardAgent=yes".into(), "--".into()]).is_ok());
        assert!(validate_extra_args(&["-vp".into(), "2222".into()]).is_ok());
        assert!(validate_extra_args(&["-p2222".into()]).is_ok());

        assert!(validate_extra_args(&["stray-host".into()]).is_err());
        assert!(validate_extra_args(&["-v".into(), "stray-host".into()]).is_err());
        assert!(validate_extra_args(&["--".into(), "stray-host".into()]).is_err());
        assert!(validate_extra_args(&["--unknown-long-flag".into()]).is_err());
    }
}
