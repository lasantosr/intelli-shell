# Troubleshooting

This section addresses common issues you might encounter while using IntelliShell. If you can't find a solution here,
feel free to open an issue on the [GitHub repository](https://github.com/lasantosr/intelli-shell/issues).

## Hotkey and Integration Problems

If hotkeys like <kbd>Ctrl</kbd>+<kbd>Space</kbd> or <kbd>Ctrl</kbd>+<kbd>B</kbd> have no effect, follow these steps:

1. **Restart Your Terminal**: The installation script modifies your shell's profile (e.g., `~/.bashrc`, `~/.zshrc`).
   You must open a new terminal session for these changes to take effect.

2. **Verify Shell Profile**: Ensure the IntelliShell init is evaluated in your shell's profile file. The installer
   should add it automatically, but it's good to check.

3. **Check for Keybinding Issues**: If the steps above are correct, the key combination itself is likely the problem.

   - **Conflicts**: Another application might be intercepting the keys. For example, some desktop environments use
     <kbd>Ctrl</kbd>+<kbd>Space</kbd> to switch keyboard layouts or open a system search.

   - **IDE & Integrated Terminals**: If you use IntelliShell inside an IDE (like VS Code or IntelliJ), the IDE often
     captures shortcuts before they reach the terminal.
     - **VS Code Example**: To force VS Code to forward <kbd>Ctrl</kbd>+<kbd>Space</kbd> to the integrated terminal
         instead of triggering its own suggestions, add this to your `settings.json`:

         ```json
         "terminal.integrated.commandsToSkipShell": [
             "-workbench.action.terminal.triggerSuggest"
         ]
         ```
  
   - **Terminal Limitations**: Some terminal emulators do not forward all key combinations to the shell. For instance,
     <kbd>Ctrl</kbd>+<kbd>Enter</kbd> (the default "execute" hotkey) and <kbd>Ctrl</kbd>+<kbd>I</kbd> are not supported
     by many terminals.

   - **Solution**: If you cannot configure your environment or IDE to forward the keys, simply change the conflicting
     hotkey in IntelliShell. You can update the `[hotkeys]` section in your `config.toml`
     (see [**Shell Hotkeys**](./configuration/hotkeys.md)), or set an override environment variable in your shell
     profile _before_ the IntelliShell `init` line.
     For in-app TUI shortcuts, see [Keybindings Configuration](./configuration/keybindings.md).

## Installation and Command Issues

### "command not found: intelli-shell"

If your shell cannot find the `intelli-shell` executable after installation:

1. **Restart Your Terminal**: Just like with hotkeys, your shell needs to reload its `PATH` environment variable.

2. **Verify `PATH`**: The installer attempts to add the binary's location to your `PATH`. If this failed, you may need
   to add it manually to your shell's profile file.

### "Permission Denied" errors on Linux/macOS

If you installed manually or are having permission issues, ensure the `intelli-shell` binary is executable.

```sh
# Find the binary and make it executable
chmod +x "$(which intelli-shell)"
```

## General Usage

### How do I edit or delete a bookmarked command?

From the search UI (<kbd>Ctrl</kbd>+<kbd>Space</kbd>), highlight the command you wish to modify.

- **Edit**: Press <kbd>Ctrl</kbd>+<kbd>U</kbd> or <kbd>F2</kbd>
- **Delete**: Press <kbd>Ctrl</kbd>+<kbd>D</kbd>

> ⚠️ **Note**: If you can't edit or delete some commands, they might come from the workspace-specific `.intellishell`
> files. You can enable user-only search to exclude them or add them to your own user library before updating the alias
> or description.

### Where is my data stored?

By default, IntelliShell stores its database and configuration in platform-specific user directories.

- **Configuration File**:
  - _Linux_: `~/.config/intelli-shell/config.toml`
  - _macOS_: `~/Library/Application Support/org.IntelliShell.Intelli-Shell/config.toml`
  - _Windows_: `%APPDATA%\IntelliShell\Intelli-Shell\config\config.toml`

- **Data Files (Database, Logs)**:
  - _Linux_: `~/.local/share/intelli-shell`
  - _macOS_: `~/Library/Application Support/org.IntelliShell.Intelli-Shell`
  - _Windows_: `%APPDATA%\IntelliShell\Intelli-Shell\data`

> 💡 **Tip**: You can quickly find the location of your configuration and log files by running:
>
> ```sh
> # Show path to config.toml
> intelli-shell config --path
>
> # Show path to intelli-shell.log
> intelli-shell logs --path
> ```

### How can I sync commands between machines?

Use the `export` and `import` commands. You can write your library to a file, back it up to a private GitHub Gist, or
even serve it from a local HTTP endpoint. See the [Syncing and Sharing](./guide/syncing_and_sharing.md) guide for
examples.

### Imported commands are not appearing

- **Check the Format**: Ensure the file you are importing from follows the correct format. Descriptions should be
  comment lines (`#`) directly preceding the command. Blank lines can act as separators.
- **Use Dry Run**: Use the `--dry-run` flag with the `import` command to preview how IntelliShell will parse the file
  without actually saving anything. This helps diagnose formatting issues.

  ```sh
  intelli-shell import --dry-run /path/to/commands.txt
  ```

### Variable suggestions are not synced

The `import` and `export` commands are designed to manage **commands**, their aliases, and descriptions only. They do
**not** sync the history of values you've used for variables.

If you need to back up and restore your entire IntelliShell state, including variable suggestions, you must manually
copy the database file (`storage.db3`) located in your IntelliShell data directory.

## Remote Sessions

### A remote command never finishes and the session stays stuck

Remote sessions detect when a command has finished through a prompt hook that IntelliShell installs in the remote shell.
If a command (or a script you source, such as a prompt or environment manager) **replaces** that hook instead of
extending it, IntelliShell never learns the command ended and the session hangs, including for every later command.
Reconnect to recover.

Append to the hook instead of overwriting it:

| Shell           | Avoid                      | Use instead                                                  |
| :-------------- | :------------------------- | :----------------------------------------------------------- |
| bash            | `PROMPT_COMMAND='my_cmd'`  | `PROMPT_COMMAND="$PROMPT_COMMAND; my_cmd"`                   |
| zsh             | `precmd_functions=(my_fn)` | `precmd_functions+=(my_fn)` (or `add-zsh-hook precmd my_fn`) |
| dash / ash / sh | `PS1='...'`                | Avoid changing `PS1`; these shells use it as the hook        |

Overriding `PS1` in bash and zsh is safe. Interactive sessions have no command timeout, so long-running programs such
as `htop` keep working.

## Advanced Troubleshooting

### Enabling Logs

If you encounter a persistent bug, enabling logs can help diagnose the problem. You can do this in two ways:

1. **Configuration File**: In your `config.toml`, set `enabled = true` under the `[logs]` section. You can also adjust
   the log level here.

2. **Environment Variable**: For a quick debug session, set the `INTELLI_LOG` variable. This overrides the config file.
   For example: `INTELLI_LOG=debug intelli-shell search`.

Logs will be written to a file inside the application's data directory.

#### Viewing Logs

Once logging is enabled, you can easily view the logs from the last run using the `logs` command:

```sh
# Display the full log content
intelli-shell logs
```

### Resetting to defaults

If your configuration or database becomes corrupted, you can perform a full reset by deleting the application's data
and configuration directories listed in the "Where is my data stored?" section above.
