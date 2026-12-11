use std::{
    env,
    io::{self, IsTerminal, Write},
    panic::AssertUnwindSafe,
    process,
};

use clap::CommandFactory;
use color_eyre::{Result, eyre::Context};
use intelli_shell::{
    app::App,
    cli::{Cli, CliProcess, Shell},
    config::Config,
    errors::{self, AppError},
    logging,
    process::{self as is_process, OutputInfo, ProcessOutput, write_file_output},
    service::IntelliShellService,
    storage::SqliteStorage,
    utils::{execute_shell_command_inherit, should_use_color},
};
use tokio_util::sync::CancellationToken;

// --- Init Script Constants ---
const BASH_INIT: &str = include_str!("./_shell/intelli-shell.bash");
const ZSH_INIT: &str = include_str!("./_shell/intelli-shell.zsh");
const FISH_INIT: &str = include_str!("./_shell/intelli-shell.fish");
const NUSHELL_INIT: &str = include_str!("./_shell/intelli-shell.nu");
const POWERSHELL_INIT: &str = include_str!("./_shell/intelli-shell.ps1");

#[tokio::main]
async fn main() -> Result<()> {
    // Read and initialize config
    let (config, stats) = Config::init(env::var("INTELLI_CONFIG").ok().map(Into::into))?;

    // Prepare logging
    let (logs_path, logs_filter) = logging::resolve_path_and_filter(&config);

    // Initialize error handling
    errors::init(
        logs_filter.is_some().then(|| logs_path.clone()),
        AssertUnwindSafe(async move {
            // Parse cli arguments
            let args = Cli::parse_extended();

            // Create a cancellation token
            let cancellation_token = CancellationToken::new();
            let is_ssh_repl = {
                #[cfg(feature = "remote")]
                {
                    matches!(args.process, CliProcess::Ssh(_))
                }
                #[cfg(not(feature = "remote"))]
                {
                    false
                }
            };
            if !is_ssh_repl {
                let ctrl_c_token = cancellation_token.clone();

                // Link the cancellation token with the ctrl+c signal
                tokio::spawn(async move {
                    tokio::signal::ctrl_c().await.ok();
                    ctrl_c_token.cancel();
                });
            }

            // Check for static processes before initialization, to avoid unnecessary overhead
            match args.process {
                CliProcess::Init(init) => {
                    let mut output = String::new();

                    let include_integration = init.integration || !init.completions;
                    let include_completions = init.completions || !init.integration;

                    if include_completions {
                        let mut cmd = Cli::command();
                        let cmd_bin_name = cmd.get_name().to_string();
                        let mut completions = Vec::new();

                        match init.shell {
                            Shell::Bash => clap_complete::generate(
                                clap_complete::Shell::Bash,
                                &mut cmd,
                                cmd_bin_name,
                                &mut completions,
                            ),
                            Shell::Zsh => clap_complete::generate(
                                clap_complete::Shell::Zsh,
                                &mut cmd,
                                cmd_bin_name,
                                &mut completions,
                            ),
                            Shell::Fish => clap_complete::generate(
                                clap_complete::Shell::Fish,
                                &mut cmd,
                                cmd_bin_name,
                                &mut completions,
                            ),
                            Shell::Powershell => clap_complete::generate(
                                clap_complete::Shell::PowerShell,
                                &mut cmd,
                                cmd_bin_name,
                                &mut completions,
                            ),
                            Shell::Nushell => clap_complete::generate(
                                clap_complete_nushell::Nushell,
                                &mut cmd,
                                cmd_bin_name,
                                &mut completions,
                            ),
                        }

                        output.push_str(&String::from_utf8_lossy(&completions));
                    }

                    if include_integration {
                        if include_completions {
                            output.push('\n');
                        }
                        let search_hk = escape_hotkey_for_shell(
                            &config.hotkeys.search.format_key_for_shell(init.shell),
                            init.shell,
                        );
                        let bookmark_hk = escape_hotkey_for_shell(
                            &config.hotkeys.bookmark.format_key_for_shell(init.shell),
                            init.shell,
                        );
                        let var_hk = escape_hotkey_for_shell(
                            &config.hotkeys.variable.format_key_for_shell(init.shell),
                            init.shell,
                        );
                        let fix_hk =
                            escape_hotkey_for_shell(&config.hotkeys.fix.format_key_for_shell(init.shell), init.shell);

                        let script = match init.shell {
                            Shell::Bash => BASH_INIT,
                            Shell::Zsh => ZSH_INIT,
                            Shell::Fish => FISH_INIT,
                            Shell::Nushell => NUSHELL_INIT,
                            Shell::Powershell => POWERSHELL_INIT,
                        };
                        let rendered_script = script
                            .replace("{{SEARCH_HOTKEY}}", &search_hk)
                            .replace("{{BOOKMARK_HOTKEY}}", &bookmark_hk)
                            .replace("{{VARIABLE_HOTKEY}}", &var_hk)
                            .replace("{{FIX_HOTKEY}}", &fix_hk);
                        output.push_str(&rendered_script);
                    }

                    let output_info = OutputInfo {
                        stdout: Some(output),
                        ..Default::default()
                    };
                    return handle_output(
                        ProcessOutput::Output(output_info),
                        args.file_output,
                        args.skip_execution,
                        cancellation_token,
                    )
                    .await;
                }
                CliProcess::Config(conf) => {
                    let output = is_process::execute_config(&conf, &config).await?;
                    return handle_output(output, args.file_output, args.skip_execution, cancellation_token).await;
                }
                CliProcess::Logs(logs) => {
                    let output = is_process::execute_logs(&logs, &config, Some(&logs_path)).await?;
                    return handle_output(output, args.file_output, args.skip_execution, cancellation_token).await;
                }
                _ => (),
            }

            // Initialize logging
            logging::init(logs_path, logs_filter)?;

            // Initial logs
            tracing::info!("intelli-shell v{}", env!("CARGO_PKG_VERSION"));
            match (stats.config_loaded, stats.default_config_path) {
                (true, true) => tracing::info!("Loaded config from default path: {}", stats.config_path.display()),
                (true, false) => tracing::info!("Loaded config from custom path: {}", stats.config_path.display()),
                (false, true) => tracing::info!("No config found at default path: {}", stats.config_path.display()),
                (false, false) => tracing::warn!("No config found at custom path: {}", stats.config_path.display()),
            }
            if stats.default_data_dir {
                tracing::info!("Using default data dir: {}", config.data_dir.display());
            } else {
                tracing::info!("Using custom data dir: {}", config.data_dir.display());
            }

            // Initialize the storage and the service
            let storage = SqliteStorage::new(&config.data_dir)
                .await
                .map_err(AppError::into_report)?;
            let service = IntelliShellService::new(
                storage,
                config.tuning,
                config.ai.clone(),
                &config.data_dir,
                config.check_updates,
            );

            // Run the app
            let app_cancellation_token = cancellation_token.clone();
            let output = App::new(app_cancellation_token)?
                .run(config, service, args.process, args.extra_line)
                .await?;

            // Process the output
            handle_output(output, args.file_output, args.skip_execution, cancellation_token).await
        }),
    )
    .await
}

/// Handles the process output according to the specified options
async fn handle_output(
    output: ProcessOutput,
    file_output_path: Option<String>,
    skip_execution: bool,
    cancellation_token: CancellationToken,
) -> Result<()> {
    // --- Shell Integration ---
    if let Some(path_str) = &file_output_path {
        write_file_output(&output, path_str, skip_execution).await?;
    }

    // Handle the output based on its variant
    match output {
        // The process wants to execute a command
        ProcessOutput::Execute { cmd } => {
            // If shell integration is NOT active OR the shell is not capable of executing the command itself
            if !skip_execution {
                // Execute it here
                let status =
                    execute_shell_command_inherit(&cmd, file_output_path.is_none(), cancellation_token).await?;
                // And check if the command failed
                if !status.success() {
                    let code = status.code().unwrap_or(1);
                    tracing::info!("[exit code] {code}");
                    process::exit(code);
                }
            }
        }
        // The process has output to show
        ProcessOutput::Output(info) => {
            // Determine color usage for stdout and stderr based on env vars and TTY
            let use_color_stderr = should_use_color(io::stderr().is_terminal());
            let use_color_stdout = should_use_color(io::stdout().is_terminal());

            // Print stderr if it exists
            if let Some(stderr) = info.stderr {
                let stderr_nocolor = strip_ansi_escapes::strip_str(&stderr);
                tracing::info!("[stderr] {stderr_nocolor}");
                let write_result = if use_color_stderr {
                    writeln!(io::stderr(), "{stderr}")
                } else {
                    writeln!(io::stderr(), "{stderr_nocolor}")
                };
                // Handle broken pipe
                if let Err(err) = write_result {
                    if err.kind() != io::ErrorKind::BrokenPipe {
                        return Err(err).wrap_err("Failed writing to stderr");
                    }
                    tracing::error!("Failed writing to stderr: Broken pipe");
                }
            }

            // Only print to stdout if NOT using file output
            if file_output_path.is_none()
                && let Some(stdout) = info.stdout
            {
                let stdout_nocolor = strip_ansi_escapes::strip_str(&stdout);
                tracing::info!("[stdout] {stdout_nocolor}");
                let write_result = if use_color_stdout {
                    writeln!(io::stdout(), "{stdout}")
                } else {
                    writeln!(io::stdout(), "{stdout_nocolor}")
                };
                // Handle broken pipe
                if let Err(err) = write_result {
                    if err.kind() != io::ErrorKind::BrokenPipe {
                        return Err(err).wrap_err("Failed writing to stdout");
                    }
                    tracing::error!("Failed writing to stdout: Broken pipe");
                }
            }

            // Exit with a non-zero status code when the process failed
            if info.failed {
                tracing::info!("[exit code] 1");
                process::exit(1);
            }
        }
    }

    Ok(())
}

/// Escapes a formatted hotkey string so that it can be safely injected into the respective shell's
/// init script template without breaking string literal quoting.
fn escape_hotkey_for_shell(hotkey: &str, shell: Shell) -> String {
    let mut escaped = String::with_capacity(hotkey.len());
    for ch in hotkey.chars() {
        match (shell, ch) {
            (Shell::Powershell, '\'') => escaped.push_str("''"),
            (Shell::Fish, '\\') => escaped.push_str("\\\\"),
            (Shell::Fish, '\'') => escaped.push_str("\\'"),
            (Shell::Nushell, '\\') => escaped.push_str("\\\\"),
            (Shell::Nushell, '"') => escaped.push_str("\\\""),
            (Shell::Bash | Shell::Zsh, '"') => escaped.push_str("\\\""),
            (_, c) => escaped.push(c),
        }
    }
    escaped
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_escape_hotkey_for_shell() {
        assert_eq!(escape_hotkey_for_shell("Ctrl+'", Shell::Powershell), "Ctrl+''");
        assert_eq!(
            escape_hotkey_for_shell("Ctrl+Spacebar", Shell::Powershell),
            "Ctrl+Spacebar"
        );
        assert_eq!(escape_hotkey_for_shell("ctrl-'", Shell::Fish), "ctrl-\\'");
        assert_eq!(
            escape_hotkey_for_shell("control char_\"", Shell::Nushell),
            "control char_\\\""
        );
        assert_eq!(escape_hotkey_for_shell("\\C-\"", Shell::Bash), "\\C-\\\"");
        assert_eq!(escape_hotkey_for_shell("^\"", Shell::Zsh), "^\\\"");
    }
}
