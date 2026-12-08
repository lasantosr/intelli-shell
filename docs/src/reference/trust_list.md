# `trust list`

The `list` subcommand (aliased as `ls`) displays active `trusted_paths` rules from `config.toml` alongside all SQLite
workspace trust entries, including parsed completions for `--file` entries.

## Usage

```sh
intelli-shell trust list
```

## Examples

### List all workspace trust rules and decisions

This prints both your `config.toml` `trusted_paths` rules and all stored SQLite workspace trust entries.

```sh
intelli-shell trust list
```
