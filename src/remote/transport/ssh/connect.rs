//! SSH session spawning and connection helpers.

use std::{io::IsTerminal, sync::Arc};

use tracing::instrument;

use super::{SshCliTransport, SshConnectionSpec, SshExecutor};
use crate::{
    config::Config,
    remote::{
        session::{Connecting, Ready, RemoteContext, RemoteSession},
        shell::RemoteShell,
        terminal::{CrosstermTerminal, HeadlessTerminal, LocalTerminal},
    },
};

async fn prepare_ssh_transport(
    spec: &SshConnectionSpec,
    initial_size: (u16, u16),
) -> crate::errors::Result<(SshCliTransport, RemoteContext)> {
    let (destination, spec) = spec.normalize()?;

    let exec_cmd = spec.shell.as_deref().and_then(|shell| {
        let remote_shell = RemoteShell::parse(shell).ok()?;
        remote_shell.wrapper_exec(shell)
    });

    let transport = SshCliTransport::spawn(&spec, initial_size, exec_cmd.as_deref()).await?;

    let initial_shell = spec.shell.as_deref().and_then(|s| RemoteShell::parse(s).ok());
    let executor: Arc<SshExecutor> = Arc::new(transport.executor());

    let mut context = RemoteContext::new(destination, executor);
    context.set_remote_shell(initial_shell);

    Ok((transport, context))
}

/// Spawns a new SSH transport process in the [`Connecting`] state using the provided local terminal.
#[instrument(skip_all)]
pub async fn spawn_ssh_session(
    spec: &SshConnectionSpec,
    terminal: Box<dyn LocalTerminal>,
) -> crate::errors::Result<RemoteSession<Connecting>> {
    let initial_size = terminal.size().unwrap_or((80, 24));
    let (transport, context) = prepare_ssh_transport(spec, initial_size).await?;
    Ok(RemoteSession::from_transport(Box::new(transport), context).with_terminal(terminal))
}

/// Spawns an SSH transport and completes the environment handshake and setup,
/// automatically selecting an interactive or headless terminal based on stdin/stdout.
#[instrument(skip_all)]
pub async fn connect_ssh_session(
    spec: &SshConnectionSpec,
    config: &Config,
) -> crate::errors::Result<RemoteSession<Ready>> {
    let terminal: Box<dyn LocalTerminal> = if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
        Box::new(CrosstermTerminal::new())
    } else {
        Box::new(HeadlessTerminal::new())
    };
    connect_ssh_session_with_terminal(spec, config, terminal).await
}

/// Spawns an SSH transport and completes the environment handshake and setup using the provided local terminal.
#[instrument(skip_all)]
pub async fn connect_ssh_session_with_terminal(
    spec: &SshConnectionSpec,
    config: &Config,
    terminal: Box<dyn LocalTerminal>,
) -> crate::errors::Result<RemoteSession<Ready>> {
    let initial_size = terminal.size().unwrap_or((80, 24));
    let (transport, context) = prepare_ssh_transport(spec, initial_size).await?;
    RemoteSession::connect_with_transport(Box::new(transport), context, terminal, config).await
}
