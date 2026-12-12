---
status: accepted
date: 2026-11-09
amended: 2026-12-12
---

# The agent link follows `SessionStart` and is never cleared by `SessionEnd`

An agent terminal's **agent link** (agent session + cwd) is persisted state (ADR 0027) and is what resume, `session.restart` and restore launch with `--resume` (ADR 0029). It has its own rules, separate from live agent state (ADR 0030), because the events that end live state also fire when nobody meant to leave the conversation.

**`SessionEnd` never touches the link.** Claude Code runs `SessionEnd` whenever its PTY hangs up, whatever the cause: a daemon stopping, a quit, a reboot (cc#43 saw it on every quit path). Its reasons (`clear`, `resume`, `logout`, `prompt_input_exit`, `other`) do not tell those apart from the user typing `/exit`. `SessionEnd` only ends the live agent.

**The link changes only on a new `SessionStart`** of the `claude` that is the session's PTY child, **and only once that agent session has a conversation.** Claude Code writes the conversation only after the first message, so `--resume` of an agent session that never got one fails with "No conversation found" (sessiond#62). A `SessionStart` with source `resume` names a conversation that exists and sets the link at once. Any other source makes the link pending: it is set on that agent session's first `UserPromptSubmit` or `Stop`, and a newer `SessionStart` replaces it. Until then the previous link stands, and a never-used terminal has none, so it relaunches as a fresh `claude`. So `/clear`, `/branch` and `--fork-session` move the link to the new agent session once it is used, and an in-session `/resume` moves it at once (the old Agent gets `agent.removed` either way). `compact` reports the same id, so it changes nothing. A nested `claude -p` never moves it: it is launched without the session's `--settings`, so it gets no hooks (ADR 0029). Neither does `/fork`'s background copy, whose hooks come from another process (ADR 0029).

**Without hooks the link follows the registry.** When the hooks don't load and the agent is tracked by poll (ADR 0030), no `SessionStart` ever arrives. Then the link moves whenever the registry lists a new `sessionId` for the terminal's `claude` and later shows it `busy` or `waiting`, the poll's sign of a turn: when the agent is first used, and after a `/clear` or `/branch`. Restore, `session.restart` after `/exit` and resume then work as with hooks.

**Only `session.close` clears the link.** `claude` exiting, for `/exit`, a crash or `/bg`, leaves the session `exited` with its link kept, so the exited tab can resume the conversation and `session.restart` relaunches it with `--resume`. Restore brings an exited agent terminal back exited (ADR 0027), so keeping the link never undoes an `/exit`.

**Shutdown** persists links before it stops hook ingestion and only then hangs up the PTYs (ADR 0027). A crash or reboot cannot change a link either: the hooks have no daemon to reach, and the persisted file is what the next instance restores.

## Considered Options

- **Clearing the link on `SessionEnd`, guarded by a quit marker or a "client still alive" check** (cc's `REMOVE_LINK`). Rejected: that is the bug in [Agent sessions aren't resumed after quitting from the Dock or app menu](https://github.com/bp-bitplane/bitplane-cc/issues/43). Every quit path that skipped the marker lost every link, and any guard that depends on who is still alive races the shutdown.
- **Clearing on `SessionEnd` reasons other than `other`.** Rejected: `prompt_input_exit` and `other` both cover a user leaving, and `clear` / `resume` are followed by a `SessionStart` that moves the link anyway.
- **Clearing the link when `claude` exits.** Rejected: the exited tab is where the user resumes from, a crash looks the same as `/exit`, and a daemon hanging up the PTY ends `claude` too. The earlier reason to clear it, a restore relaunching a conversation the user had left, is gone now that an exited agent terminal is restored exited.
- **Taking the link from the registry while hooks run.** Rejected: the registry reports `sessionId` only when set, says nothing once the process is gone, and would tie restore to a poll. Without hooks it is the only source, and a link that lags a poll beats none.
- **Checking before each resume whether the conversation exists, and launching fresh when it doesn't.** Rejected: it puts a read of Claude Code's storage on every relaunch path, and keeps a link that points at nothing.
- **No link for an agent tracked by poll.** Rejected: restore and `session.restart` would start a fresh `claude` and lose the conversation, just because a setting blocks hooks.

## Consequences

- Without hooks the link lags the registry by up to a poll (~3 s), so a `/clear` just before a crash can resume the conversation before it.
- A `/clear` or `/branch` followed by a restart before any prompt resumes the conversation before it, which is the last one that has a conversation.
- Without hooks a turn shorter than a poll can be missed, so the link waits for a turn the registry is seen in.
- A link outlives its conversation's process: resuming it while that agent session is still live is refused with `AGENT_LIVE`.
- Whether `/bg` keeps the agent session id or fires `SessionEnd` is not documented by Claude Code; the rule above does not depend on either.
- The regression lives in the agent tests against a real daemon: `daemon.shutdown`, SIGTERM and SIGKILL with `claude` running keep the link and relaunch it on restore, and `/exit` followed by a restore brings the session back exited with its link.
- Decision: [Agent adapter interface and wiring](https://github.com/bp-bitplane/bitplane-sessiond/issues/5), items 3, 8 and 9, reworked by [Claude terminals](https://github.com/bp-bitplane/bitplane-sessiond/issues/50).
