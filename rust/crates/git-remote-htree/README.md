# git-remote-htree

Git remote helper for hashtree - push/pull git repos via Nostr and hashtree.

For installation (`hashtree-cli` = `htree` + `git-remote-htree`), agent
identity, NIP-34 pull requests/issues, and `ngit` interop, see the root
[README.md](../../../README.md#quick-start-humans-and-agents).

## Installation

Install **`hashtree-cli`** (recommended — includes `htree`, `htree-cashu`, and
`git-remote-htree`), or install the standalone Git helper with Cargo:

```bash
cargo install hashtree-cli        # CLI + Git helper (recommended for PRs/issues)
cargo install git-remote-htree    # Standalone Git helper only
```

Prebuilt binaries (macOS, Linux, Windows) and Homebrew instructions are in the
root [README.md](../../../README.md#1-install-hashtree-cli-and-optionally-ngit)
and [rust/README.md](../../README.md#installation).

## Usage

```bash
# Clone a repo
git clone htree://npub1.../repo-name

# Clone or fetch a read-only immutable snapshot (no Nostr relays required)
git clone htree://nhash1.../repo-name
git fetch htree://nhash1... main

# Native SHA-256 Git repos (`git init --object-format=sha256`) work the same way
git push htree://self/my-sha256-repo main

# Find a repo by name and choose its publisher
htree clone iris-chat
htree clone alice/iris-chat
htree search iris-chat --git

# Push your own repo
git remote add htree htree://self/myrepo
git push htree master

# Link-visible repo (encrypted, shareable via secret URL)
git remote add origin htree://self/myrepo#link-visible
git push origin main

# Clone into repo/ using the share URL printed by the helper
git clone 'htree://npub1.../repo#k=<hex-key>/repo'

# With an older share URL, give Git the directory name explicitly
git clone 'htree://npub1.../repo#k=<hex-key>' repo

# Private repo (encrypted, author-only)
git remote add origin htree://self/myrepo#private
git push origin main
```

Keep `#private` or the original `#k=<secret>` on every push to a restricted
repository. If the helper observes a restricted root it cannot open, the push
stops, including with `--force` or `force_upload`. Always check the remote URL
before pushing. A relay may not return an existing root.

When a push updates a ref, configure at least one Blossom write server that keeps
blobs for your signing identity and supports the authenticated BUD-02 owner
list. The helper checks that one server has retained the entire reachable
repository before it publishes the new root. A server configured for public
caching can accept an upload without granting ownership. The helper reports an
error if it cannot verify the required claims on any configured writer.

Ref updates send signed repository blocks, including shared history. An
unchanged ref uses the ordinary Git no-op path. Writers that paginate by whole
seconds can return at most 1,000 owner records from a single second. The helper
paces groups of new claims at that boundary. A writer with older or concurrent
records hidden by that limit can still refuse verification. A failed retention
check leaves the previously announced refs in place.

For a public repository on a writer that serves content without recording
any ownership claims for this publisher, run
`git config --local htree.verifyReadback true`. The helper then permits a push
after downloading and hash-checking every reachable block on a single writer.
This can transfer an entire repository and proves current availability only.
The writer can evict cached blocks. Keep another copy of the source.
Private and link-visible pushes still require retention. Partial ownership,
failed uploads, unreadable blocks and corrupt responses still stop the push.

Each pusher should use their own identity-specific remote instead of sharing one private key. If multiple people push with the same key and their local refs are not in sync, a later push can overwrite refs published by someone else.

Unresolved names such as `git clone htree://iris-chat` or
`git clone htree://alice/iris-chat` show social-graph matches and explicit clone
commands on stderr, then exit. The helper never reads a choice from Git's
protocol input. Use `htree clone` for the interactive picker; the selected
`npub` URL becomes `origin`, keeping future fetches tied to that publisher.
Known local aliases keep their existing behavior. Discovery is bounded and
may be incomplete; `htree search --wait 30` allows a longer observation window.

## P2P

For P2P sharing between peers, run the hashtree daemon:

```bash
htree start
```

Git operations automatically use the local daemon when running, enabling direct
peer-to-peer transfers over configured FIPS transports such as WebRTC.

## Configuration

Keys file: `~/.hashtree/keys`

```
nsec1abc123... default
nsec1xyz789... work
```

Use petnames in remote URLs: `htree://work/myproject`

### Local repository publisher (`git config htree.publisher`)

Git stores the publisher locally in `.git/config`. Linked worktrees share it.
Global settings, tracked metadata and aliases cannot set the project publisher.

```bash
git config --local htree.publisher npub1...   # Public npub or 64-character hex key only
htree user --as project                      # Verify the local signer
```

- Use `htree://project/<repo>` (or `htree://<npub>/<repo>`) to sign with the matching key from `~/.hashtree/keys`.
- When `htree.publisher` is configured locally and differs from `self`, pushes to `htree://self/<repo>` fail fast instead of accidentally publishing under `self`. Set `git config htree.allowPublisherMismatch true` (or `HTREE_ALLOW_PUBLISHER_MISMATCH=true`) to push under `self` intentionally.
- Secret keys (`nsec1...`) in `htree.publisher` are rejected fail-fast.

### NIP-34 announcements (`kind: 30617`) and GRASP/`ngit` coexistence

Public pushes publish a NIP-34 repository announcement (`kind: 30617`) on first
publish or when metadata changes, while preserving existing tags. To avoid
stepping on GRASP/`ngit`-managed announcements, `git-remote-htree` automatically
skips `kind: 30617` when the repository has a matching `nostr://`/`grasp://`
remote (or `nostr.repo`), or when an existing `30617` (including on NIP-65 write
relays) lists non-`htree://` `clone` URLs. Override per repository or via
environment variable:

```bash
git config htree.announce false   # Never publish kind: 30617 (or HTREE_ANNOUNCE=false)
git config htree.announce true    # Non-destructively merge htree:// into an existing 30617
```

When an `htree://` URL is added as an `--additional-clone` in `ngit`, `git push`
and `ngit sync` on the `nostr://` remote update GRASP, mirrors, and `htree://`
together (including bootstrapping a newly-announced `htree://` target on the
first push) without clobbering `kind: 30617`.

## Performance Tuning

`git-remote-htree` fetches missing loose Git objects concurrently during clone/fetch. The default object download concurrency is 64, capped at 256. Override it for local experiments:

```bash
HTREE_GIT_OBJECT_DOWNLOAD_CONCURRENCY=32 git clone htree://npub1.../repo
```

Tree enumeration is controlled separately by `HTREE_GIT_TREE_WALK_CONCURRENCY` and defaults to 4, capped at 32.

Pushes batch new loose Git objects before uploading them to a single Blossom
write server. The default batch target is 4 MiB, tuned for public edge-backed
uploads. Batch requests run with the configured Blossom `upload_concurrency`.
Override the target in bytes for local-origin benchmarks or unusual server paths:

```bash
HTREE_GIT_BATCH_UPLOAD_TARGET_BYTES=8388608 git push htree://npub1.../repo main
```

First publishes with at least 256 reachable Git objects also build a single
underfull Git pack checkpoint even when they are below the normal 4096-object
deterministic checkpoint interval. This reduces loose Git-object request churn
for medium repos without increasing the large-repo checkpoint range count.
Override or disable the underfull threshold for experiments:

```bash
HTREE_GIT_PACK_CHECKPOINT_UNDERFULL_MIN_OBJECTS=0 git push htree://npub1.../repo main
```

To repair unavailable remote packs from a complete local Git repository, opt in
on the next ordinary update of a single ref:

```bash
HTREE_GIT_REBUILD_FROM_LOCAL=1 git push origin main
```

This requires readable existing remote refs and valid local history for every
retained ref. It preserves those refs and `HEAD`, rebuilds all reachable objects
as loose objects, and checks the full upload without trusting the old tree.
Force pushes, deletions, multiple updates, and `force_upload` are rejected.
An up-to-date ref remains a no-op; the option does not force an update.

For a full content re-upload, set `force_upload = true` under `[blossom]` in
the publisher's configuration. An ordinary push then uploads full local history
even if the branch tip is unchanged. Fast-forward checks still apply, and other
remote refs are preserved.

Part of [hashtree-rs](https://git.iris.to/#/npub1xdhnr9mrv47kkrn95k6cwecearydeh8e895990n3acntwvmgk2dsdeeycm/hashtree).
