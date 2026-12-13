# Settings

Each host has one settings file, shared by every daemon version on it:

```
$XDG_CONFIG_HOME/bitplane/sessiond/settings.toml   # else ~/.config/bitplane/sessiond/settings.toml
```

The daemon finds it from its own environment and reads it **once, at startup**. A saved change takes effect at the next daemon restart; sessions restored by that restart come back under the new settings. Clients read and edit the file with `settings.get` and `settings.set`, which keep its comments and formatting. cc creates it with `version = 1` on the first save.

```toml
version = 1

[env]                       # every session, and everything the daemon runs: bp, git, the claude registry poll
PATH = "/opt/bin:${PATH}"
LESS = false                # unsets LESS

[agent.claude.env]          # Claude terminals, the registry poll and the availability check only
CLAUDE_CONFIG_DIR = "${HOME}/.claude-work"

[agent.claude]
command = "${HOME}/.local/bin/claude"   # else the first claude on the Claude-terminal PATH

[terminal]
shell = "/opt/homebrew/bin/fish"   # the capture and regular terminals; else $SHELL, the account database, /bin/sh

[capture]
enabled = true              # false: skip the login shell and start from the daemon's own environment
timeout_secs = 10           # 1..=120
```

## Startup

1. The shell: `[terminal] shell`, expanded against the daemon's own environment, must be an absolute path to an executable. Otherwise `$SHELL`, the account database's login shell, then `/bin/sh`. It runs the capture, every session and module gets it as `SHELL`, and regular terminals start it, unless `session.open.env` sets `SHELL`.
2. The login-shell capture: the shell runs as `-l -i`, unless `[capture] enabled = false`. A capture that fails or times out leaves the daemon's own environment as the base layer and is reported in `hello` and `settings.get`.
3. `[env]` over the capture: what every module probes and runs with.
4. `[agent.claude.env]` over that, for Claude terminals. Then `[agent.claude] command`, expanded against the capture and `[env]`, or the first `claude` on that final `PATH`. A relative `command` warns and falls back to the lookup; a missing or non-executable one makes Claude terminals unavailable, naming the path.

## Layers

- Regular terminal: capture < `[env]` < `session.open.env` < the daemon's own variables.
- Claude terminal: capture < `[env]` < `[agent.claude.env]` < `session.open.env` < the daemon's own variables.

**`[env]` is applied before your shell profile.** A regular terminal is a login shell, so its profile runs after `[env]`: an unconditional assignment there wins, and macOS `path_helper` moves custom `PATH` entries after the system directories. A Claude terminal runs no shell and gets exactly the resolved environment.

## Values

- `${VAR}` reads the layer below, also within one table: with `A = "x"` and `B = "${A}"` in `[env]`, `B` gets the capture's `A`. An undefined `${VAR}` expands to an empty string with a warning; a malformed `${…}` drops its entry with a warning.
- `$$` is a literal `$`; any other `$` stays as written. There is no `${VAR:-default}` and no bare `$VAR`. `session.open.env` values are never expanded.
- `VAR = false` unsets `VAR`; `VAR = "false"` sets the text. Any other non-string value is ignored with a warning.
- These variables are the daemon's and are ignored with a warning: `BITPLANE_SESSION_ID`, `BITPLANE_PLANE_ID`, `BITPLANE_PLANE_DIR`, `BITPLANE_HOOK_SOCKET`, `BITPLANE_HOOK_TOKEN`, `TERM`, `COLORTERM`, `TERM_PROGRAM`, `TERM_PROGRAM_VERSION`, `PWD`, `SHELL` (set it with `[terminal] shell`) and Claude Code's parent-session variables (`CLAUDECODE`, `CLAUDE_CODE_SESSION_ID`, …). None of them is inherited from the capture either. bp's own variables (`BITPLANE_DIR`, `BITPLANE_CONFIG`, …) are settable and inherited.

## Problems

- Unknown keys, values of the wrong type and out-of-range values warn; the default applies and the rest of the file still does.
- A file that can't be read (permission denied, say), isn't valid TOML, or whose `version` is newer than the daemon reads, loads nothing: the daemon starts without settings, reports why, and `settings.set` refuses to write it until it is fixed by hand.
