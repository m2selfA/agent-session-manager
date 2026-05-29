# agent-session-manager

A Rust TUI for viewing and cleaning agent sessions on local and remote machines.

The tool is built for routine maintenance: find historical sessions from Codex, Claude, Gemini, OpenCode, OpenClaw, and Hermes; inspect their messages; and permanently remove session files or SQLite records that are no longer needed.

## Features

- Scan, view, search, and delete local sessions.
- Manage remote sessions through the local `ssh` and `sftp` commands.
- Detect remote host OS automatically through `sftp pwd`.
- Support file-backed sessions and SQLite-backed sessions.
- Delete one session or a marked batch of sessions permanently.
- Manage remote targets inside the TUI.

## Supported Providers

| Provider | Default locations |
| --- | --- |
| Codex | `~/.codex/sessions`, `~/.codex/archived_sessions` |
| Claude | `~/.claude/projects` |
| Gemini | `~/.gemini/tmp` |
| OpenCode | `~/.local/share/opencode/storage`, `~/.local/share/opencode/opencode.db` |
| OpenClaw | `~/.openclaw/agents` |
| Hermes | `~/.hermes/sessions`, `~/.hermes/state.db` |

Remote targets use the detected remote home directory with the same provider-relative paths. Windows remotes use Windows path semantics, with paths converted to SFTP-compatible form for SFTP operations.

## Requirements

- Rust toolchain
- Local `ssh` and `sftp` commands
- Non-interactive SSH authentication for remote targets, such as an SSH config alias, key, or agent

The application does not store SSH passwords and does not handle interactive password prompts.

## Quick Start

```powershell
cargo run
```

Build the binary:

```powershell
cargo build
```

Run verification:

```powershell
cargo fmt --check
cargo test
cargo clippy --all-targets -- -D warnings
```

## TUI Keys

| Key | Action |
| --- | --- |
| `j` / `Down` / `Ctrl+n` | Move to the next session |
| `k` / `Up` / `Ctrl+p` | Move to the previous session |
| `/` | Search |
| `Enter` | Reload messages for the current session |
| `r` | Refresh all targets |
| `p` | Cycle provider filter |
| `T` | Cycle target filter |
| `Space` | Mark or unmark a session for deletion |
| `d` | Open permanent deletion confirmation |
| `t` | Open remote target management |
| `q` / `Ctrl+c` | Quit |

Deletion confirmation:

| Key | Action |
| --- | --- |
| `y` | Permanently delete selected sessions |
| `n` / `Esc` | Cancel |

Remote target management:

| Key | Action |
| --- | --- |
| `n` | Add a target |
| `e` / `Enter` | Edit a target |
| `d` | Delete a target config |
| `q` / `Esc` | Return to session management |

## Remote Targets

Press `t` to open target management. When adding or editing a target, fill in:

- `Name`: local display name
- `SSH`: SSH target, either `user@host` or an SSH config alias

After saving, the application uses `sftp pwd` to detect the remote home directory and operating system:

- `/home/alice` is treated as Unix.
- `/C:/Users/alice` is treated as Windows.

Remote targets enable all providers by default.

## Configuration

The config file is saved to:

- Preferred: `dirs::config_dir()/agent-session-manager/config.toml`
- Fallback: `~/.agent-session-manager/config.toml`

Example:

```toml
[[remotes]]
name = "workstation"
sshTarget = "workstation"
enabledProviders = ["codex", "claude", "gemini", "open-code", "open-claw", "hermes"]

[[remotes]]
name = "server"
sshTarget = "alice@example.com"
enabledProviders = ["codex", "claude"]
```

The current TUI writes `name`, `sshTarget`, and the default provider list. The `pathOverrides` field is present in the config model, but scanning currently uses the default provider paths.

## Delete Semantics

Deletion is permanent.

File-backed sessions are deleted only after the source path is validated under the matching provider root. SQLite-backed sessions delete the matching database records. Remote SQLite deletion downloads a temporary database copy, applies the change locally in a transaction, uploads a temporary remote file, and replaces the original database only if the remote fingerprint has not changed.

If the remote database changes during the operation, deletion is aborted to avoid overwriting new remote writes.

## Limitations

- Session resume or launch is not implemented; the TUI only views and cleans sessions.
- SSH passwords are not stored, and interactive SSH password input is not supported.
- Remote SQLite cleanup assumes the target application is not writing to the database at the same time; concurrent changes cause the operation to fail.
- `pathOverrides` is currently reserved in the config model and is not yet wired into scanning.
