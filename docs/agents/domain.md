# Domain Docs

How the engineering skills should consume this repo's domain documentation when exploring the codebase.

The domain is documented on [bitplane.cloud](https://bitplane.cloud/docs/sessiond), whose source is [bitplane-docs](https://github.com/bp-bitplane/bitplane-docs). This repo keeps only its ADRs, in `docs/adr/`.

## Before exploring, read these

- **[sessiond's glossary](https://bitplane.cloud/docs/sessiond/glossary)**: the terms that belong to the daemon.
- **[The protocol's glossary](https://protocol.bitplane.cloud/reference/glossary)**: the terms every bitplane tool shares, such as host, session and agent.
- **[sessiond's docs](https://bitplane.cloud/docs/sessiond)**: concepts, guides and reference.
- **`docs/adr/`**: read ADRs that touch the area you're about to work in.

## Use the glossary's vocabulary

When your output names a domain concept (in an issue title, a refactor proposal, a hypothesis, a test name), use the term as defined in the two glossaries. Don't drift to synonyms the glossary explicitly avoids.

If the concept you need isn't in the glossary yet, that's a signal — either you're inventing language the project doesn't use (reconsider) or there's a real gap (note it for `/domain-modeling`). New terms land as a PR to the repo whose glossary owns them, `bitplane-docs` or `bitplane-protocol`, not in a file here.

## Flag ADR conflicts

If your output contradicts an existing ADR, surface it explicitly rather than silently overriding:

> _Contradicts ADR-0007 (event-sourced orders) — but worth reopening because…_
