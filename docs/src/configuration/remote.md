# Remote Settings

The `[remote]` section in your `config.toml` file customizes interactive remote REPL sessions (such as those launched
via `intelli-shell ssh <destination>`). These settings allow you to tailor the prompt layout and styling, persistent
command history, and inline autosuggestions across your remote environments.

## Remote Prompt

The `[remote.prompt]` section controls the structure of your remote prompt line, its visual indicators, built-in dynamic
variables, and custom telemetry hooks.

### Prompt Templates & Indicators

Configure the overall prompt layout and the editing indicator symbol:

- **`left`**: Template string for the main prompt displayed on the left.
- **`right`**: Optional template string rendered flush against the right margin of your terminal.
- **`indicator`**: The symbol shown when typing a command (e.g. `"> "`).

```toml
{{#include ../../../default_config.toml:remote_prompt}}
```

### Built-in Elements & Styling

IntelliShell provides several built-in prompt tokens that can be placed in `left` or `right` templates using
`{token_name}`. Each element can be configured individually under `[remote.prompt.elements.<name>]`:

- **`prefix`**: A string prepended to the element's value (e.g. `[` or `(`). Automatically omitted if the element is
  empty.
- **`suffix`**: A string appended to the element's value (e.g. `]` or `)`). Automatically omitted if the element is
  empty.
- **`color`**: Optional text color and style attribute (e.g. `"bold yellow"`, `"dim"`, `"bold green"`). When omitted,
  elements automatically inherit the active color palette from your `[theme]`.

```toml
{{#include ../../../default_config.toml:remote_prompt_elements}}
```

### Dynamic Custom Telemetry

You can define your own custom status indicators under `[remote.prompt.elements.<name>]` that run commands directly on
the remote host in the background without interrupting your typing.

Specify a universal `command` fallback to run across all shells, or define shell-specific overrides (`bash`, `zsh`,
`fish`, `pwsh`) when command syntax or capabilities vary across remote environments. If a command exits with an error or
produces no output, its rendering is cleanly suppressed.

Define each custom element with a fallback `command` and optional shell-specific overrides:

```toml
[remote.prompt.elements.git_branch]
command = "git rev-parse --abbrev-ref HEAD"
prefix = " ("
suffix = ")"
color = "yellow"

[remote.prompt.elements.git_dirty]
command = "test -n \"$(git status --porcelain)\" && echo '*'"
pwsh = "if (git status --porcelain) { '*' }"
color = "bold red"
```

Once defined, include `{git_branch}` or `{git_dirty}` in your `left` or `right` prompt templates.

> 💡 **Tip**: Placing leading whitespace inside `prefix` (such as `prefix = " ("`) ensures that when the element
> produces empty output (for example, in a directory that is not a git repository), the prefix is suppressed along with
> the element so you don't end up with redundant spaces in your prompt line.

## Remote Command History

The `[remote.history]` section configures how executed commands are recorded and recalled across remote sessions:

- **`enabled`**: Automatically saves remote commands to your local database per remote target (`true` by default). Set
  to `false` to keep history purely in-memory.
- **`max_entries`**: Maximum number of commands saved per host (defaults to `1000`).
- **`search`**: Interactive <kbd>Ctrl+R</kbd> history search mode:
  - **`"list"`** (default): Displays a navigable list of matching history entries under the prompt.
  - **`"inline"`**: Uses a single-line inline reverse-search prompt.

```toml
{{#include ../../../default_config.toml:remote_history}}
```

- **Target Isolation**: Each destination maintains its own isolated command history.
- **Deduplication**: Re-running a command refreshes its recency without cluttering history with duplicates.
- **Privacy On-the-Fly**: Pass the `--no-history` flag when starting a session to bypass saving command history for that
  session without changing your configuration file.

## Inline Autosuggestions

The `[remote.hinter]` section configures Fish/Zsh-style ghost text suggestions displayed ahead of your cursor as you
type in remote sessions:

- **`mode`**: The suggestion strategy:
  - **`"default"`**: Suggests the most recent matching command from the remote host's history.
  - **`"cwd"`**: Prioritizes commands previously executed in the active remote directory, falling back to general host
    history.
  - **`"none"`**: Disables inline autosuggestions.
- **`min_chars`**: Minimum number of characters typed before autosuggestions trigger (defaults to `1`).

```toml
{{#include ../../../default_config.toml:remote_hinter}}
```

You can accept a suggestion in full by pressing <kbd>&rarr;</kbd> or <kbd>Ctrl+F</kbd>, or accept it word-by-word using
<kbd>Alt+F</kbd> or <kbd>Ctrl+&rarr;</kbd>.

---

Now that you have configured your remote sessions, you can enhance your productivity even further by leveraging
artificial intelligence. Let's explore how to set up [**AI Integration**](./ai.md).
