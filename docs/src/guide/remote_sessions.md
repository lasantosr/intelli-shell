# Remote Sessions

Managing commands across multiple remote execution environments such as remote servers, cloud instances, and
containers can quickly become frustrating. In an ideal world, every machine would have your carefully tuned shell
configuration, your favorite aliases, and your complete command library.

In reality, terminal access spans a wide spectrum:

- **Home hobby servers & homelabs**: Whether you're tinkering on a Raspberry Pi, a local media server, or a home lab
  virtual machine, installing and constantly synchronizing custom dotfiles across every single device is tedious and
  time-consuming.
- **Production & enterprise environments**: On locked-down production hosts, staging servers, and cloud instances,
  installing third-party utilities or modifying system shell configuration files is often strictly forbidden by
  security and compliance policies.
- **Minimal containers & appliances**: Lightweight container environments like Alpine Linux or BusyBox running `ash`
  often lack advanced readline support, autocomplete scripts, or rich history features.

IntelliShell solves this challenge with **remote REPL sessions**. Instead of requiring software or configuration on the
remote host, IntelliShell runs entirely on your local workstation as an intelligent Read-Eval-Print Loop (REPL). It
manages the interactive session, intercepts your shortcuts, and executes commands against the remote environment while
keeping your terminal feeling completely native. You get your full command library, interactive search UI, and dynamic
completions—with **zero footprint** on the remote target.

## Why Use Remote Sessions?

Starting an IntelliShell remote session brings your complete local workflow to any target environment:

- **From Homelabs to Production (Zero Footprint)**: Because the IntelliShell REPL runs entirely on your local machine,
  nothing is installed, modified, or left behind on the remote target. You can seamlessly jump between a hobby server in
  your living room and a hardened production node in a data center without installing agents or altering shell
  configurations.

- **Centralized Command Library**: All your bookmarks, aliases, templates, and hashtag categories stay organized on your
  local workstation. The moment you enter a remote session, your entire command collection is immediately accessible.

- **Live Remote Dynamic Autocomplete**: Template variables such as `{{container}}`, `{{pod}}`, or `{{logfile}}` execute
  their background completion providers directly on the target machine in real time. You get context-aware suggestions
  tailored to the active environment.

- **Remote Workspace Libraries & Trust**: `.intellishell` files on the remote host are discovered and loaded just like
  local workspaces. Remote home and system-wide locations are implicitly trusted; other remote directories prompt
  interactively when new or modified dynamic completions are encountered, and can be pre-trusted via remote URI rules
  (such as `ssh://...`) in [`trusted_paths`](../configuration/general.md#workspace-trust) or `intelli-shell trust`.

- **Automatic Target Isolation**: Saved variable values and command usage rankings are tracked separately for each
  remote destination. Values entered on a local testing server won't clutter your suggestions when working on a
  production host.

- **Ergonomics in Minimal Shells**: When working in bare-bones environments (such as an Alpine container running `ash`),
  IntelliShell provides full search ergonomics, variable prompts, and command history locally, executing the expanded
  commands on the remote shell without requiring any remote shell setup.

## Interactive Experience Inside the REPL

Once connected, IntelliShell provides an interactive Read-Eval-Print Loop (REPL) that feels like a native local shell
while forwarding execution to the remote host:

- **Local Search Overlay**: Press <kbd>Ctrl</kbd>+<kbd>Space</kbd> at any point inside the REPL to open your interactive
  command library. Search by description or hashtag, select a template, and fill in variables just as you would locally.

- **Full Interactive Tool Pass-Through**: Full-screen terminal applications like `vim`, `nano`, `htop`, `top`, `less`,
  or `tmux` pass through cleanly. IntelliShell steps out of the way into raw pass-through mode until the application
  exits.

- **Target-Scoped SQLite History**: Commands executed inside the REPL are automatically saved to a local SQLite
  database, scoped specifically to the target host. Pressing the Up Arrow or searching with
  <kbd>Ctrl</kbd>+<kbd>R</kbd> instantly brings back previous commands from earlier sessions on that host, without
  mixing history between different servers or touching remote shell history files.

- **Dynamic Window Resizing**: Terminal resize events are automatically propagated to the remote pseudo-terminal,
  ensuring full-screen programs adapt smoothly when you resize your window.

- **Safe Signal Handling**: Pressing <kbd>Ctrl</kbd>+<kbd>C</kbd> safely interrupts a running remote command or script
  without disconnecting your remote REPL session.

> 💡 **Tip**: Press <kbd>Ctrl</kbd>+<kbd>D</kbd> or type `exit` at an empty prompt to end the remote session and return
> to your local shell.

## Supported Remote Shells

IntelliShell uses standard shell integration prompt hooks under the hood to track working directories and
command execution state:

- **Tier 1 (Advanced Shells)**: `bash` (v4+), `zsh`, `fish`, `pwsh` (PowerShell Core 7+), and `powershell` (Windows
  PowerShell 5.1).
- **Tier 2 (POSIX Shells)**: `/bin/sh`, `dash`, `ash` (Alpine Linux / BusyBox), `ksh`, `mksh`, `yash`, and virtually
  any standard POSIX-compliant shell.
- **Unsupported Shells**: Specialized or non-POSIX shells without standard shell integration hooks (such as `nu`, `csh`,
  `tcsh`, or `elvish`) are rejected with a clear, informative compatibility message upon connection.

## Supported Transports

The remote REPL architecture is decoupled from the underlying communication mechanism.

### OpenSSH (`intelli-shell ssh`)

OpenSSH is the first and currently supported transport. It establishes an authenticated, multiplexed session to the
target host, allowing the REPL to execute commands and query dynamic completions concurrently.

To start an interactive remote session, run `intelli-shell ssh` followed by your destination:

```sh
# Connect using your default remote login shell
intelli-shell ssh user@remote-host.example.com

# Connect with a custom port, identity key, and explicit remote shell
intelli-shell ssh -p 2222 -i ~/.ssh/id_ed25519 -s ash user@alpine-server

# Pass additional options directly to the underlying OpenSSH client
intelli-shell ssh user@remote-host -- -v -o StrictHostKeyChecking=accept-new
```

> 💡 **Tip: Set up an `issh` alias**: For daily ergonomics, many users define a shell alias in their `.bashrc`,
> `.zshrc`, or shell profile:
>
> ```sh
> alias issh="intelli-shell ssh"
> ```
>
> With this in place, connecting to any remote host is as quick as typing `issh user@remote-host`.

Once connected, IntelliShell displays your customized remote prompt:

```text
[bash] user@remote-host:/var/log$
```

From here, you can type remote commands as normal, recall command templates with <kbd>Ctrl</kbd>+<kbd>Space</kbd>,
and let IntelliShell streamline your remote operations. For detailed connection flags and CLI options, see
the [`ssh` Command Reference](../reference/ssh.md).

### Future Transports & Contributing

While SSH is our primary connection method today, IntelliShell's remote session engine is designed to be
transport-agnostic. Direct connection drivers for other execution environments without requiring an intermediate
SSH server are welcome:

- **Docker & Podman**: Direct attach via container execution (`docker exec -it` / `podman exec -it`).
- **Kubernetes**: Direct interactive pod execution (`kubectl exec -i -t`).
- **WSL**: Windows Subsystem for Linux session bridging (`wsl.exe`).
- **LXC / LXD**: Direct container interaction (`incus exec` / `lxc exec`).

We actively welcome community contributions to implement new connection transports! If you're interested in adding
direct support for Docker, Kubernetes, WSL, or other targets, check out the project repository and open a pull request
or discussion.

---

Now that you know how to leverage your command library on remote systems, learn how to share and standardize workflows
across your entire organization in [**For Teams & Organizations**](./teams.md).
