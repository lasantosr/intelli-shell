//! Execution process for interactive remote SSH REPL sessions (`intelli-shell ssh`).
//!
//! Acts as a thin CLI adapter: validates arguments, connects the [`RemoteSession`],
//! and hands off execution to [`RemoteRepl`].

use std::sync::Arc;

use tokio_util::sync::CancellationToken;
use tracing::instrument;

use crate::{
    app::AppLocalCommandDispatcher,
    cli::SshProcess,
    config::Config,
    errors::{AppError, Result},
    format_error,
    process::{Process, ProcessOutput},
    remote::{RemoteRepl, SshConnectionSpec, connect_ssh_session},
    service::IntelliShellService,
};

impl TryFrom<&SshProcess> for SshConnectionSpec {
    type Error = AppError;

    fn try_from(process: &SshProcess) -> std::result::Result<Self, Self::Error> {
        let raw = Self {
            destination: process.destination.clone(),
            port: process.port,
            identity: process.identity.clone(),
            login_name: process.login_name.clone(),
            extra_args: process.ssh_args.clone(),
            shell: process.shell.clone(),
        };
        let (_dest, spec) = raw.normalize()?;
        Ok(spec)
    }
}

impl TryFrom<SshProcess> for SshConnectionSpec {
    type Error = AppError;

    fn try_from(process: SshProcess) -> std::result::Result<Self, Self::Error> {
        Self::try_from(&process)
    }
}

impl Process for SshProcess {
    #[instrument(skip_all)]
    async fn execute(
        self,
        config: Config,
        service: IntelliShellService,
        cancellation_token: CancellationToken,
    ) -> Result<ProcessOutput> {
        let spec = SshConnectionSpec::try_from(&self)?;

        // Dropping the connect future on Ctrl+C runs the transport `Drop`, cleaning up the SSH child and control dir
        let session = tokio::select! {
            res = connect_ssh_session(&spec, &config) => res?,
            _ = tokio::signal::ctrl_c() => {
                return Ok(ProcessOutput::fail().stderr(format_error!(config.theme, "Connection cancelled by user")));
            }
        };

        let dispatcher = Arc::new(AppLocalCommandDispatcher::new(config.clone(), service));
        RemoteRepl::new(session, config, self.no_history)
            .with_dispatcher(dispatcher)
            .run(cancellation_token)
            .await?;
        Ok(ProcessOutput::success())
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use crate::cli::{Cli, CliProcess};

    #[test]
    fn test_ssh_process_no_history_flag_parsing() {
        let default_args = shell_words::split("intelli-shell ssh user@host").unwrap();
        let parsed_default = Cli::try_parse_from(&default_args).expect("Valid ssh command");
        match parsed_default.process {
            CliProcess::Ssh(proc) => {
                assert_eq!(proc.destination, "user@host");
                assert!(!proc.no_history);
            }
            other => panic!("Expected Ssh process, got {other:?}"),
        }

        let no_hist_args = shell_words::split("intelli-shell ssh --no-history user@host").unwrap();
        let parsed_no_hist = Cli::try_parse_from(&no_hist_args).expect("Valid ssh command with --no-history");
        match parsed_no_hist.process {
            CliProcess::Ssh(proc) => {
                assert_eq!(proc.destination, "user@host");
                assert!(proc.no_history);
            }
            other => panic!("Expected Ssh process, got {other:?}"),
        }
    }

    #[test]
    fn test_ssh_process_try_into_ssh_connection_spec() {
        use std::path::PathBuf;

        use crate::remote::transport::SshConnectionSpec;

        let proc = crate::cli::SshProcess {
            destination: "user@host".to_string(),
            port: Some(2202),
            identity: Some(PathBuf::from("/keys/id")),
            login_name: Some("user".to_string()),
            shell: Some("bash".to_string()),
            no_history: true,
            ssh_args: vec!["-v".to_string()],
        };

        let spec = SshConnectionSpec::try_from(&proc).unwrap();
        assert_eq!(spec.destination, "host");
        assert_eq!(spec.port, Some(2202));
        assert_eq!(spec.identity, Some(PathBuf::from("/keys/id")));
        assert_eq!(spec.login_name, Some("user".to_string()));
        assert_eq!(spec.shell, Some("bash".to_string()));
        assert_eq!(spec.extra_args, vec!["-v"]);

        // Normalizes user@host:2222
        let proc_inline = crate::cli::SshProcess {
            destination: "user@host:2222".to_string(),
            port: None,
            identity: None,
            login_name: None,
            shell: None,
            no_history: false,
            ssh_args: Vec::new(),
        };
        let spec_inline = SshConnectionSpec::try_from(proc_inline).unwrap();
        assert_eq!(spec_inline.destination, "user@host");
        assert_eq!(spec_inline.port, Some(2222));

        // Rejects invalid flags like -oProxyCommand=sh
        let proc_invalid = crate::cli::SshProcess {
            destination: "-oProxyCommand=sh".to_string(),
            port: None,
            identity: None,
            login_name: None,
            shell: None,
            no_history: false,
            ssh_args: Vec::new(),
        };
        assert!(SshConnectionSpec::try_from(&proc_invalid).is_err());
    }
}
