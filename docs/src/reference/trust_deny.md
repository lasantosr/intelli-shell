# `trust deny`

The `deny` subcommand persists a folder-level denial in SQLite so dynamic completions from that directory are silently
skipped.

> ⚠️ **Note**: If a `trusted_paths` rule in `config.toml` still auto-trusts the directory, a warning is printed advising
> you to add a `!<path>` negation rule.

## Usage

```sh
intelli-shell trust deny [PATH]
```

## Arguments

- **`PATH`** Target workspace directory or `.intellishell` path.

  Supports local paths as well as remote workspace URIs (for example, `ssh://[user@]host[:port]/...`). If omitted, it
  defaults to the current working directory.

## Examples

### Deny completions in the current directory

This records a folder-level denial for the current working directory.

```sh
intelli-shell trust deny
```

### Deny completions in a specific repository

This records a folder-level denial for the specified directory.

```sh
intelli-shell trust deny ~/repos/untrusted-project
```
