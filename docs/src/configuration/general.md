# General Settings

This section covers the general configuration options that control the core behavior and appearance of IntelliShell,
such as the user interface mode and the location where application data is stored. These settings are located at the
top level of your `config.toml` file.

## Data Directory

The `data_dir` setting specifies the directory where IntelliShell stores its data, including the command database
(`storage.db3`), logs, and other state files.

If you leave this setting as an empty string (`""`), IntelliShell will use the default system-specific data directory:

- **Linux**: `~/.local/share/intelli-shell` (or `$XDG_DATA_HOME/intelli-shell` if set)
- **macOS**: `~/Library/Application Support/org.IntelliShell.Intelli-Shell`
- **Windows**: `%APPDATA%\IntelliShell\Intelli-Shell\data`

You can specify a custom path to store your data in a different location, such as a synced cloud folder.

```toml
{{#include ../../../default_config.toml:data_dir}}
```

### Overriding with `INTELLI_STORAGE`

For more direct control, especially in containerized or portable environments, you can use the `INTELLI_STORAGE`
environment variable. If set, this variable must contain the **full path** to your database file, not just a
directory.

This variable takes precedence over the `data_dir` setting just for the database, and IntelliShell will use the
specified file for all database operations.

```sh
# Example for Linux/macOS
export INTELLI_STORAGE="/path/to/my/custom.db3"
```

## Update Checks

This setting controls whether IntelliShell automatically checks for new versions upon startup. When enabled, it helps
ensure you are always using the latest version with the newest features and bug fixes.

- **`check_updates = true`** (Default): The application will check for updates at startup. If a new version is
  available, a notification will be shown in the TUI.
- **`check_updates = false`**: Disables the automatic update check.

```toml
{{#include ../../../default_config.toml:check_updates}}
```

## UI Rendering Mode

The `inline` setting controls how the interactive Terminal User Interface (TUI) is displayed. You can choose between
a compact, inline view or an immersive, full-screen experience.

- **`inline = true`** (Default): The TUI renders directly below your current shell prompt. This mode is less
    intrusive and allows you to see your previous commands while you search.

- **`inline = false`**: The TUI takes over the entire terminal window, providing a more focused, full-screen
    experience.

```toml
{{#include ../../../default_config.toml:inline}}
```

## Workspace Trust

The `trusted_paths` setting defines an ordered list of glob patterns for workspace paths whose dynamic completions are
automatically trusted without prompting.

- Rules are evaluated top-to-bottom and the **last matching rule wins**.
- Prefix a pattern with `!` to negate auto-trust so matching paths fall back to SQLite trust records or the
  interactive prompt (useful for excluding subdirectories inside a broader `**` rule).
- Workspace paths are canonicalized before matching.
- Remote workspaces can be matched with URI patterns (for example, `ssh://alice@prod/opt/**`). Plain path rules apply
  only to local paths, and scheme-prefixed URI rules apply only to remote workspaces.

```toml
{{#include ../../../default_config.toml:trusted_paths}}
```

## TUI Settings

The `[tui]` section configures the underlying interactive Terminal User Interface (TUI) options.

- **`keyboard_enhancement`**: If set to `true`, the application requests the terminal for advanced keyboard events (like
  detecting key releases or complex combinations like `Ctrl+Enter`) if the emulator supports the Kitty Protocol.
  - This defaults to `false` on macOS because the Kitty protocol bypasses macOS's Option-key composition, which breaks
    `AltGr`/`Option` dead keys.
  - On other platforms, it defaults to `true`.

```toml
{{#include ../../../default_config.toml:tui}}
```

## Gist Integration

The `[gist]` section allows you to configure default settings for importing from and exporting to GitHub Gists.
This is useful if you frequently use the same Gist to back up or share your commands.

- **`id`**: The ID of your default GitHub Gist. You can find this in the Gist's URL.
- **`token`**: A GitHub Personal Access Token with `gist` scope. This is required for creating or updating private
    Gists.

```toml
{{#include ../../../default_config.toml:gist}}
```

## Search

The `[search]` section lets you fine-tune the default behavior of the interactive search.

- **`delay`**: The time in milliseconds that IntelliShell waits after you stop typing before it starts searching
- **`mode`**: The default search algorithm, can be `auto`, `fuzzy`, `regex`, `exact`, or `relaxed`
- **`user_only`**: If set to `true`, searches will exclude commands from `tldr` and `.intellishell` file
- **`exec_on_alias_match`**: If set to `true`, an exact alias match will execute the command immediately, rather than
  populating the input line for you to run manually

These settings can be toggled on-the-fly within the search UI using the default keybindings `ctrl+s` and `ctrl+o`.

```toml
{{#include ../../../default_config.toml:search}}
```

## Logging

The `[logs]` section configures the application's logging behavior, which is useful for debugging or monitoring.
Note that if the `INTELLI_LOG` environment variable is set, it will override the settings in this file.

- **`enabled`**: Set to `true` to enable writing logs to a file in the application's data directory
- **`filter`**: Controls the verbosity of the logs using `tracing-subscriber` syntax

```toml
{{#include ../../../default_config.toml:logs}}
```

## Destructive Commands

The `[destructive]` section configures how IntelliShell detects potentially dangerous or destructive commands to provide
visual warning feedback (such as highlighting them in warning colors) before execution.

IntelliShell uses a dual-layer approach for detecting destructive commands:

1. **Tag-Based Detection (Always-On):** Any command containing the hashtag `#destructive` is always identified as
   destructive. This represents explicit user intent and has near-zero performance cost.
2. **Config-Based Regex Detection:** If the command does not have the `#destructive` tag, its trimmed shell segments are
   matched against the regular expressions configured under `patterns`.

> ⚠️ **Warning**: Regular expression patterns operate on the command text structure. Be careful when writing regex
> patterns, as overly broad rules might lead to false positive highlights on harmless commands.

- **`patterns`**: A list of regular expressions (strings) used to match against the trimmed command. For example,
  `["^rm -rf", "^dd if="]`.

```toml
{{#include ../../../default_config.toml:destructive}}
```

---

Now that you've configured the application's basic behavior, you can tailor how you interact with it. Let's move on to
customizing the [**Shell Hotkeys**](./hotkeys.md).
