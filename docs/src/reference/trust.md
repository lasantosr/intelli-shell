# Workspace Trust

The `trust` subcommand manages persistent workspace trust decisions for dynamic completions defined in repository-local
`.intellishell` files and directories.

Because dynamic completions execute shell commands when triggered, IntelliShell requires explicit approval before running
completions from a repository-local workspace. While interactive commands prompt you to review and approve untrusted
completions, the `trust` command lets you pre-approve, deny, reset, or inspect those decisions directly from the CLI.

For more details on how workspace trust works—including interactive prompts and `config.toml` auto-trust rules—see the
[Workspace Library](../guide/workspace_library.md) guide and the
[Workspace Trust configuration](../configuration/general.md#workspace-trust).

## Available Subcommands

The `trust` functionality is split into four subcommands:

- **[allow](./trust_allow.md)**: Trusts completions for a workspace folder or a specific `.intellishell` file content hash
- **[deny](./trust_deny.md)**: Persists a folder-level denial so completions from that directory are skipped
- **[reset](./trust_reset.md)**: Deletes stored SQLite trust or denial entries, returning paths to the unknown state
- **[list](./trust_list.md)**: Displays active `trusted_paths` rules from `config.toml` and all stored SQLite trust entries
