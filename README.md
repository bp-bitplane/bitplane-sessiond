# bitplane-sessiond

Long-lived per-host daemon that owns PTYs and keeps shells and agents alive across disconnects, with multi-client attach, scrollback and agent-session resume.

Docs: [bitplane.cloud/docs/sessiond](https://bitplane.cloud/docs/sessiond), including how to [run it as a service](https://bitplane.cloud/docs/sessiond/guides/run-as-a-service).

Built for six targets (Linux gnu and musl, macOS; x86_64 and aarch64): see [docs/build.md](docs/build.md).

Sessions start from the login-shell environment with the host's settings on top: see [`settings.toml`](https://bitplane.cloud/docs/sessiond/reference/settings). `[env]` is applied before your shell profile in regular terminals.
