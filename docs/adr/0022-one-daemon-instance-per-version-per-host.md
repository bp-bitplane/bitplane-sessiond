---
status: accepted
date: 2026-10-18
amended: 2026-12-13
---

# One daemon instance per version per host, with a locked pidfile and a peer-uid check

A host runs one **daemon instance** of `bitplane-sessiond serve` per version (ADR 0020). Each instance owns its own socket, pidfile and state directory, all keyed by its version, at the paths ADR 0020 names. During an update the new instance stops the old one and adopts its state (amended by ADR 0035; the old one no longer drains).

**The pidfile's `flock` is the instance's claim.** An instance takes an exclusive lock on its pidfile before binding the socket and holds it for its lifetime. A starter that cannot take the lock retries it for about 3 s, then exits, so two racing starters never both bind. The wait lets a daemon restart's new instance start while the old one is still exiting (amended 2026-12, sessiond#55; it first failed at once). A free lock is the only proof that an instance is gone: only then may a starter remove a stale socket, and only then may another version's instance adopt that version's `sessions.json`.

**Shutdown stops the dialling first.** `daemon.shutdown` closes the listener and unlinks the socket before it replies, so a client that redials after the reply starts a new instance instead of landing in the dying one's backlog.

**Every connection is checked.** The socket sits in a `0700` directory, and on accept the daemon compares the peer's uid (`SO_PEERCRED` on Linux, `getpeereid` on macOS) with its own and closes the connection on a mismatch, before reading a byte. Every connection that passes is fully trusted, as ADR 0020 makes the host the isolation boundary.

**Start.** When `LISTEN_FDS` is set the daemon takes its socket from systemd or launchd. Otherwise a client starts it on demand: dial the version's socket; on no answer run `serve` detached (`setsid`, stdio to `sessiond.log` in the state directory) and poll with backoff for about 5 s. The client never removes the socket, since a racing starter's daemon may have just bound it. `serve` removes a stale one once it holds the lock. The daemon then captures the login-shell environment once, however it was started. cc does this with the daemon it ships as a Tauri sidecar. In M1 the systemd and launchd units are documented templates, not an installer.

## Considered Options

- **One daemon serving every protocol version.** Rejected: it would need hot upgrade with fd handover to replace itself, which M1 does not build. Separate instances make an update an ordinary handover (`daemon.shutdown { restore: true }`, then adoption).
- **Failing at once when the lock is held.** The original rule. Rejected in M1.1: a restart's starter dials as soon as the old daemon answers `daemon.shutdown`, before it has exited and released the lock, and failed for the whole start timeout.
- **No pidfile; let the failing `bind` decide.** Rejected: a starter that finds a stale socket has to unlink it first, and two starters that both unlink and bind both succeed on different inodes.
- **The `0700` directory alone, without a peer check.** Rejected: socket activation and a misconfigured directory can both widen access, and the check costs one syscall per connection.

## Consequences

- Amended by gateway ADR 0039: `stdio` bridges to the newest running instance that accepts its `hello`, starts a daemon only with `setsid` (never a service manager), and gains `--no-start`; `restart [--update]` and `version` print one JSON line for the gateway to log.
- An instance never touches another version's socket or state while that version's lock is held.
- On PID 1 in a container the daemon has to reap every child and handle `SIGTERM` itself; starting it there without systemd stays in the fog (ADR 0020).
- Research: [What the session daemon must do, and what to build on](https://github.com/bp-bitplane/bitplane-sessiond/issues/1); host and paths: ADR 0020 in `bitplane-protocol`.
