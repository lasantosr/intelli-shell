# `trust reset`

The `reset` subcommand deletes stored SQLite trust or denial entries, returning the target path (or all paths) to the
unknown state.

## Usage

```sh
intelli-shell trust reset [OPTIONS] [PATH]
```

## Arguments

- **`PATH`** Target workspace directory or `.intellishell` path.

  Supports local paths as well as remote workspace URIs (for example, `ssh://[user@]host[:port]/...`). If omitted (and
  `--all` is not passed), it defaults to the current working directory. This argument cannot be combined with `--all`.

## Options

- `--all`

  Deletes all stored SQLite workspace trust entries.

## Examples

### Reset trust state for the current directory

This removes any stored SQLite trust or denial decision for the current working directory.

```sh
intelli-shell trust reset
```

### Reset trust state for a specific directory

This removes the stored decision for the specified repository directory.

```sh
intelli-shell trust reset ~/repos/my-project
```

### Reset all stored workspace trust entries

This clears every workspace trust and denial record stored in SQLite.

```sh
intelli-shell trust reset --all
```
