# hashtree

Content-addressed storage for files, apps, and Git, implemented in Rust and
TypeScript. Data is chunked and encrypted by default, fetched from Blossom
servers or peers, and published under immutable hashes or mutable Nostr names.

[Hashtree source](https://git.iris.to/#/npub1xdhnr9mrv47kkrn95k6cwecearydeh8e895990n3acntwvmgk2dsdeeycm/hashtree) · [GitHub](https://github.com/mmalmi/hashtree) · [Protocol spec](https://git.iris.to/#/npub1xdhnr9mrv47kkrn95k6cwecearydeh8e895990n3acntwvmgk2dsdeeycm/hashtree-spec)

## Quick start (humans and agents)

Publish, clone, and collaborate on files and Git repositories without a hosting
account, DNS, or signup. Point coding agents directly at this README (or install
the [agent plugin](plugins/hashtree-git/README.md)).

### 1. Install `hashtree-cli` (and optionally `ngit`)

Install **`hashtree-cli`** — it bundles both **`htree`** (identity, content,
daemon, `htree pr`, `htree issue`) and **`git-remote-htree`** (the Git remote
helper for `htree://` URLs). Prefer `hashtree-cli` over standalone
`git-remote-htree` so PR and issue commands work out of the box.

```sh
curl -fsSL https://upload.iris.to/npub1xdhnr9mrv47kkrn95k6cwecearydeh8e895990n3acntwvmgk2dsdeeycm/releases%2Fhashtree/latest/install.sh -o /tmp/install-hashtree.sh
# Inspect, then run (installs into ~/.local/bin; add to PATH in non-interactive shells):
sh /tmp/install-hashtree.sh
# Or from source: cargo install hashtree-cli
```

Install **[`ngit`](https://ngit.dev/install)** (`cargo install ngit` or its
installer) and run `ngit --help` when you also need labels, kind `1617`
patches, CI, or `nostr://` (Grasp) repositories.

### 2. Identity

Humans normally use `~/.hashtree`. Give each coding agent persistent private
directories outside every repo, never commit or share its `keys` file, and
always share full `npub…` URLs (never `htree://self/…`):

```sh
export HTREE_CONFIG_DIR="$HOME/.local/share/hashtree-agent/config"
export HTREE_DATA_DIR="$HOME/.local/share/hashtree-agent/data"
umask 077 && mkdir -p "$HTREE_CONFIG_DIR" "$HTREE_DATA_DIR"
htree user list --json  # Read-only, including on first use
htree user              # Show the default first, generating a key if absent
```

To import an existing key, run `htree user add work` and enter the nsec
at the hidden prompt. A password manager can pipe it to
`htree user add work --stdin`. Keep secrets out of command arguments.
Adding a key preserves the others. The first signing key is the default
unless a saved key is named `self` or `default`, in that order.

Keys stay file-based by default with no automatic OS keychain prompts. Pass
`--keychain` on `htree user add` to store a key in the OS keychain (service
`nostr`, shared with `ngit`) or `--from-keychain <npub>` to link an existing
one. For CI or one-shot runs, use `--nsec-file <path>` (or `HTREE_NSEC_FILE`).
Run `htree user signer-socket` to expose saved file-backed keys over a
user-only NIP-5F Unix socket (`~/.local/share/nostr/signer.sock`) for `ngit`.

Use `--as <alias-or-npub>` for one command. Preview the signer first.

```sh
htree user --as work
htree --as work add public --publish site
htree issue create origin --title "Update the docs" --as work
```

Set a project's public key once in the local Git config. Git keeps
it out of commits. Linked worktrees share this setting.

```sh
git config --local htree.publisher <npub>
htree user --as project
```

Inside that repository, `add --publish`, `publish`, `release publish` and
`push` use this key. An unavailable key or conflicting `--as` stops
publication. Use `htree://project/<repo>` for Git pushes. Tracked
`.hashtree/project.toml` can describe a project but cannot select a signer.

PRs, issues and personal commands keep the user default. Use `--as project`
to sign one as the project. The repository owner and author can differ.

The same option works for releases, Blossom uploads and server lists,
profiles, follows, mutes, published indexes, torrent announcements and
storage leases. Use only one signer source per command. Follow and mute
commands publish the full local list for the selected key. A second key
starts with separate empty lists. Check `htree following --as work` or
`htree muted --as work` before replacing a list used on other clients.

### 3. Basic `htree` and Git workflow

```sh
# Files & trees (optional daemon: `htree start`)
htree add <path> [--publish <name>]         # Store locally (CHK-encrypted) / publish mutable ref
htree push <cid|nhash>                      # Push blobs to configured Blossom servers
htree get <cid|nhash|htree-url>             # Download content (or `htree cat ...`)

# Git via git-remote-htree
git clone htree://<npub>/<repo>             # Clone any public repository
git remote add htree htree://self/<repo>
git push htree master                       # Public by default
```

Git can push to a Blossom cache without an owner list. One write server
must accept the complete repository and serve its root. Caches can evict
blocks, so keep another copy. Public mirrors can also enable
[full readback](rust/crates/git-remote-htree/README.md#usage).

Visibility fragments on remote URLs: no fragment = **public**;
`#link-visible` = encrypted (first push prints a secret `#k=…` URL — set the
remote to it, push again, and keep `#k=…` private); `#private` = author-only.
Never pull/rebase from `htree://self/*` (it is a publish target), and never
force-push over a relay timeout.

### 4. Pull requests and issues (NIP-34)

```sh
# Open a PR from your own pushed fork (pass --clone-url if fork name differs from target repo)
git remote add fork htree://self/<fork-repo> && git push -u fork <branch>
SELF_NPUB=$(htree user | awk 'NR==1 { print $1 }')
htree pr create origin --title "Short title" --description "Details" \
  --branch <branch> --target-branch master --clone-url "htree://${SELF_NPUB}/<fork-repo>"

# List, inspect, fetch, comment, and update status (pass --relay wss://... or NOSTR_RELAYS=... if needed)
htree pr list --json
htree pr view <id|nevent> --json
git fetch htree://<author-npub>/<fork-repo> <branch>
htree pr comment <id|nevent> --body "Review feedback"
htree pr merge <id|nevent> --merge-commit <sha>   # also: --require-ci, apply, close, reopen, draft
htree issue list --json                           # also: view, create, comment, resolve, close, reopen
htree ci status [commit|pr] --json                # also: inspect, trigger, --require-ci-trust

# NIP-34 extras beyond htree (labels, kind 1617 patches, nostr:// repos)
ngit --repo "nostr://<owner-npub>/<repo>" pr list --json
```

Browse repos, issues, and PRs at [git.iris.to](https://git.iris.to/).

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
cargo install hashtree-cli                    # CLI, daemon, and Git helper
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
