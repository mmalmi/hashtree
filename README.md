# hashtree

Content-addressed storage for files, apps, and Git, implemented in Rust and
TypeScript. Data is chunked and encrypted by default, fetched from Blossom
servers or peers, and published under immutable hashes or mutable Nostr names.

[Hashtree source](https://git.iris.to/#/npub1xdhnr9mrv47kkrn95k6cwecearydeh8e895990n3acntwvmgk2dsdeeycm/hashtree) · [GitHub](https://github.com/mmalmi/hashtree)

Shared protocol specification: [GitHub](https://github.com/mmalmi/hashtree-spec) · [git.iris.to](https://git.iris.to/#/npub1xdhnr9mrv47kkrn95k6cwecearydeh8e895990n3acntwvmgk2dsdeeycm/hashtree-spec)

## Quick start (humans and agents)

Publish, clone, and collaborate on files and Git repositories without a hosting
account. Humans and agents generate their own Nostr keys; no email, phone
number, or provider signup is required.

Install **`hashtree-cli`** — it includes both **`htree`** (identity, content,
daemon, NIP-34 pull requests and issues) and **`git-remote-htree`** (the Git
remote helper for `htree://` URLs):

```sh
curl -fsSL https://upload.iris.to/npub1xdhnr9mrv47kkrn95k6cwecearydeh8e895990n3acntwvmgk2dsdeeycm/releases%2Fhashtree/latest/install.sh | sh
# or: cargo install hashtree-cli
```

Basic workflow:

```sh
htree user                                          # Create/show local npub identity
git clone htree://<npub>/<repo>                     # Clone any public htree repo
git remote add htree htree://self/<repo>            # Publish under your own key
git push htree master

htree pr list --json                                # List NIP-34 pull requests
htree pr view <id|nevent> --json                    # Inspect PR clone URL, branch, comments
htree pr create origin --title "..." --branch ...   # Open a NIP-34 PR from your pushed fork
htree issue list --json                             # Browse/manage NIP-34 issues
```

For full NIP-34 forge actions beyond `htree pr` (marking PRs `applied`/`closed`,
kind `1617` patches, labels, CI, or `nostr://` Grasp repos), install
[`ngit`](https://ngit.dev/install) and run `ngit --help` (target an `htree://`
repo with `--repo nostr://<npub>/<repo>`).

- **One-file / one-URL agent guide:** [docs/agents.md](docs/agents.md) · <https://hashtree.cc/agents.md>
- **Portable agent plugin (Codex, Claude Code, Grok, Hermes):** [plugins/hashtree-git/README.md](plugins/hashtree-git/README.md)

## TypeScript / JavaScript

```bash
npm install @hashtree/core
```

```typescript
import { HashTree, MemoryStore } from '@hashtree/core';

const tree = new HashTree({ store: new MemoryStore() });
const { cid } = await tree.putFile(new TextEncoder().encode('Hello, hashtree!'));
const bytes = await tree.readFile(cid);
if (bytes) console.log(new TextDecoder().decode(bytes));
```

`MemoryStore` is temporary. Keep the complete CID, including its encryption key.

[Quickstart](ts/GETTING_STARTED.md) · [SDK packages](ts/README.md) · [API reference](ts/API.md)

## Rust library and CLI

```bash
cargo add hashtree-core                       # Library for a Rust project
cargo install hashtree-cli                     # CLI and Git helper
```

[Library guide](rust/crates/hashtree-core/README.md) · [API reference](https://docs.rs/hashtree-core/latest/hashtree_core/) · [CLI and installation](rust/README.md)

## Documentation

- [Architecture, protocols, and related projects](docs/README.md)
- Rust [development](rust/README.md#development) and [releases](rust/README.md#releases)
- [npm publishing](ts/PUBLISHING.md)

## Built on Hashtree

- [Haps](https://haps.hashtree.cc) — a package manager with Nostr publisher
  identities, content-addressed packages, and social-graph discovery.

## License

MIT
