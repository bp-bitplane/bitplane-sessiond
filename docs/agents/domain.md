# Domain Docs

How the engineering skills should consume this repo's domain documentation when exploring the codebase.

The domain is documented on [bitplane.cloud](https://bitplane.cloud/docs/sessiond), whose source is [bitplane-docs](https://github.com/bp-bitplane/bitplane-docs).

## Before exploring, read these

Each is given as a path in a sibling checkout, relative to this repo's root, and as a URL. Read the checkout when it exists: it can be ahead of the site.

- **sessiond's glossary**, `../bitplane-docs/docs/sessiond/glossary.md` or [online](https://bitplane.cloud/docs/sessiond/glossary): the terms that belong to the daemon.
- **The protocol's glossary**, `../bitplane-protocol/GLOSSARY.md` or [online](https://protocol.bitplane.cloud/reference/glossary): the terms every bitplane tool shares, such as host, session and agent.
- **sessiond's docs**, `../bitplane-docs/docs/sessiond/` or [online](https://bitplane.cloud/docs/sessiond): concepts, guides and reference.

## Use the glossary's vocabulary

When your output names a domain concept (in an issue title, a refactor proposal, a hypothesis, a test name), use the term as defined in the two glossaries. Don't drift to synonyms the glossary explicitly avoids.

If the concept you need isn't in the glossary yet, that's a signal — either you're inventing language the project doesn't use (reconsider) or there's a real gap (note it for `/domain-modeling`). New terms land as a PR to the repo whose glossary owns them, `bitplane-docs` or `bitplane-protocol`, not in a file here.

## Decisions

The reasons behind past decisions are kept outside this repo. The docs and the code say how things work today; don't look for ADRs here or add them.
