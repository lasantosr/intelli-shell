# `trust allow`

The `allow` subcommand trusts dynamic completions for a workspace folder (non-recursive) or for the current normalized
completions content hash of a specific `.intellishell` file or directory.

## Usage

```sh
intelli-shell trust allow [OPTIONS] [PATH]
```

## Arguments

- **`PATH`** Target workspace directory or `.intellishell` path.

  Supports local paths as well as remote workspace URIs (for example, `ssh://[user@]host[:port]/...`). If omitted, it
  defaults to the current working directory (or the active remote directory when run inside a remote session).

## Options

- `--file`

  Trusts only the current normalized completions content hash instead of the whole folder. If the completions change later,
  interactive commands will prompt again and show a diff, while non-interactive commands will skip the newly untrusted
  completions until you approve them. Note: using `--file` with a remote `ssh://` URI is only supported inside a
  matching active remote session.

## Examples

### Trust all completions in the current directory

This records a folder-level trust decision in SQLite for the current working directory.

```sh
intelli-shell trust allow
```

### Trust all completions in a specific repository

This records a folder-level trust decision for the specified directory.

```sh
intelli-shell trust allow ~/repos/my-project
```

### Trust only the current `.intellishell` completions content

Use `--file` when you want to approve only the current set of dynamic completions and be prompted again if they change.

```sh
intelli-shell trust allow --file
intelli-shell trust allow --file ~/repos/my-project
```

### Trust a remote workspace folder

```sh
intelli-shell trust allow ssh://alice@prod/opt/my-service
```
