# `ssh`

The `ssh` command starts a dedicated remote shell REPL session proxied to a remote host over SSH.

In this mode, `intelli-shell` acts as a stateful Read-Eval-Print Loop (REPL), forwarding commands (`ls`, `cd`, `export`,
etc.) to a persistent interactive remote shell while updating the prompt context (`user@host:pwd`).

While in the REPL session, local `intelli-shell` subcommands (such as interactive search, bookmarking, completions
management, config, or changelog) and hotkeys are intercepted and executed locally with remote context awareness.
Standard shell commands run directly on the remote host. Dynamic variable completion providers (`{{variable}}`) run on
the remote host over a multiplexed SSH connection.

## Usage

```sh
intelli-shell ssh [OPTIONS] <DESTINATION> [-- <SSH_ARGS>...]
```

## Arguments

- **`DESTINATION`** The target SSH destination string (`[user@]hostname[:port]`).

- **`SSH_ARGS`** Optional extra arguments passed directly to the underlying `ssh` executable.

## Options

- `-p, --port <PORT>`
  
  Specifies the remote SSH port to connect to.

- `-i, --identity <IDENTITY>`
  
  Path to the identity (private key) file for authentication.

- `-l, --login-name <LOGIN_NAME>`
  
  Specifies the user name to log in as on the remote machine.

- `-s, --shell <SHELL>`
  
  Overrides the remote shell executable (e.g. `ash`, `bash`, `zsh`, `fish`, `pwsh`, `powershell`, `/bin/sh`). If
  omitted, SSH uses the user's default login shell.

- `--no-history`
  
  Disables persistent SQLite history for this session, keeping command history in-memory only.

## Examples

```sh
# Connect using default login shell
intelli-shell ssh user@example.com

# Connect specifying custom SSH port and private key
intelli-shell ssh -p 2222 -i ~/.ssh/id_ed25519 user@example.com

# Specify login user and remote shell
intelli-shell ssh example.com -l admin -s ash

# Pass extra flags directly to SSH
intelli-shell ssh user@example.com -- -v -o StrictHostKeyChecking=accept-new
```

## Variable Values & History Isolation

All variable values and command usage recorded during a remote REPL session are automatically scoped to the target
SSH destination:

- **Isolation**: Local variable values and usage history do not leak into remote REPL sessions.
- **Per-Host History**: Each remote host maintains its own isolated set of stored variable values and usage rankings.
