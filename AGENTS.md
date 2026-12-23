# bitplane-sessiond

Long-lived per-host daemon that owns PTYs and keeps shells and agents alive across disconnects, with multi-client attach, scrollback and agent-session resume.

## Agent skills

### Issue tracker

GitHub issues across the `bp-bitplane` repos, collected on org Project #1; cross-cutting work goes in `bitplane-protocol`. See `docs/agents/issue-tracker.md`.

### Domain docs

The docs and glossary are in `bitplane-docs`; ADRs are in `docs/adr/`. See `docs/agents/domain.md`. ADRs share one numbering across the stack's repos.

### User docs

Concepts, guides and reference live under `docs/sessiond/` in [bitplane-docs](https://github.com/bp-bitplane/bitplane-docs). Each reference page carries a status admonition under its `# ` heading: `:::implemented`, `:::in-progress` (body names what is missing) or `:::not-implemented`.

A change in behaviour includes a `bitplane-docs` PR that updates its page and the page's admonition.

## Building against a local protocol checkout

`bitplane-protocol` is a git dependency pinned by `rev`. To build against the plane's sibling checkout instead, create the gitignored `.cargo/config.toml`:

```toml
[patch."https://github.com/bp-bitplane/bitplane-protocol"]
bitplane-protocol = { path = "../bitplane-protocol/crates/bitplane-protocol" }
```

The patch rewrites `Cargo.lock`; never commit that version. Push the protocol change, bump `rev`, and let CI's `--locked` build check the lock.

## Building

The daemon links libghostty-vt, built from source with Zig 0.15.2. Run cargo through `scripts/build-env.sh` (`scripts/build-env.sh cargo test`): it vendors ghostty and, on macOS, puts the SDK shim on `PATH`. See `docs/build.md`.
