# bitplane-sessiond

Long-lived per-host daemon that owns PTYs and keeps shells and agents alive across disconnects, with multi-client attach, scrollback and agent-session resume.

Built for six targets (Linux gnu and musl, macOS; x86_64 and aarch64): see [docs/build.md](docs/build.md).

Sessions start from the login-shell environment with the host's settings on top: see [docs/settings.md](docs/settings.md) for `settings.toml`. `[env]` is applied before your shell profile in regular terminals.
