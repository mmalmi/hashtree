# git-remote-htree

Git remote helper for hashtree - push/pull git repos via Nostr and hashtree.

For a complete single-file guide to installation, agent identity, Git pushes,
NIP-34 pull requests/issues (`htree pr`, `htree issue`), and `ngit` interop,
start with [Hashtree for humans and agents](../../../docs/agents.md) (also at
<https://hashtree.cc/agents.md>).

## Installation

Install **`hashtree-cli`** (recommended — bundles `htree`, `htree-cashu`, and
`git-remote-htree` so you also get `htree user`, `htree pr`, and `htree issue`):

```bash
curl -fsSL https://upload.iris.to/npub1xdhnr9mrv47kkrn95k6cwecearydeh8e895990n3acntwvmgk2dsdeeycm/releases%2Fhashtree/latest/install.sh -o /tmp/install-hashtree.sh
# Inspect the installer, then run it:
sh /tmp/install-hashtree.sh
```

That installs `htree`, `htree-cashu`, and `git-remote-htree` into `~/.local/bin` by default. Prebuilt release binaries intentionally omit FUSE mount support so `htree` runs without platform FUSE libraries installed. For a system-wide install, pass a target directory, for example `sh /tmp/install-hashtree.sh /usr/local/bin`.

To pin a release, replace `latest` with a CLI tag such as `v0.5.21` (matching archives are also published on [GitHub Releases](https://github.com/mmalmi/hashtree/releases); avoid GitHub's `latest` redirect, which can point to a TypeScript package release).

Windows note: this shell bootstrap is not supported on Windows. Download the latest `hashtree-x86_64-pc-windows-msvc.zip` release asset, extract it, and add `htree.exe`, `htree-cashu.exe`, and `git-remote-htree.exe` to your PATH. The Windows release zip does not include FUSE mount support.

Or install with Cargo:

```bash
cargo install hashtree-cli
```

For the standalone Git helper:

```bash
cargo install git-remote-htree
```

## Usage

```bash
# Clone a repo
git clone htree://npub1.../repo-name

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
