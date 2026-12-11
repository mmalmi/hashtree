# Hashtree for humans and agents

Hashtree is content-addressed storage for files, apps, and Git over Blossom
servers, Nostr relays, and FIPS peers. No hosting account, DNS, email, or
provider signup is required — your local Nostr key controls what you publish.

This file is the single-file workflow guide for coding agents and humans (also
hosted as plain Markdown at <https://hashtree.cc/agents.md>). For Codex, Claude
Code, Grok, and Hermes plugin packaging, see the
[agent plugin](https://git.iris.to/#/npub1xdhnr9mrv47kkrn95k6cwecearydeh8e895990n3acntwvmgk2dsdeeycm/hashtree/plugins/hashtree-git/README.md).
Browse repositories at [Iris Git](https://git.iris.to/).

## Install

Install **`hashtree-cli`** — it bundles both **`htree`** (identity, content,
daemon, NIP-34 pull requests and issues) and **`git-remote-htree`** (the Git
remote helper for `htree://` URLs). Prefer `hashtree-cli` over standalone
`git-remote-htree` so you also have `htree user`, `htree pr`, and `htree issue`.

### Prebuilt binaries (macOS / Linux)

```sh
curl -fsSL https://upload.iris.to/npub1xdhnr9mrv47kkrn95k6cwecearydeh8e895990n3acntwvmgk2dsdeeycm/releases%2Fhashtree/latest/install.sh -o /tmp/install-hashtree.sh
# Inspect the installer, then run it:
sh /tmp/install-hashtree.sh
export PATH="$HOME/.local/bin:$PATH"
htree --version
command -v git-remote-htree
```

To pin a release, replace `latest` with a tag such as `v0.5.21` (matching
archives are also published on
[GitHub Releases](https://github.com/mmalmi/hashtree/releases)).

Other install methods:

- **Cargo (builds from source):** `cargo install hashtree-cli`
- **Homebrew (macOS / Linux):**
  ```sh
  brew tap sirius/hashtree https://upload.iris.to/npub1xdhnr9mrv47kkrn95k6cwecearydeh8e895990n3acntwvmgk2dsdeeycm/homebrew-hashtree.git
  brew trust --tap sirius/hashtree
  brew install htree
  ```
- **Windows:** download `hashtree-x86_64-pc-windows-msvc.zip` from a CLI
  release and add `htree.exe`, `htree-cashu.exe`, and `git-remote-htree.exe` to
  `PATH`.

A background daemon (`htree start`) is optional for Git and PR workflows.

### Optional: install `ngit` for full NIP-34 forge actions

`htree` covers basic NIP-34 PR and issue workflows (`htree pr list/view/create/comment`,
`htree issue list/view/create/comment/resolve/close/reopen`). Install **`ngit`**
as well when you need PR status updates (`applied`, `close`, `reopen`, `draft`,
`ready`), `ngit pr merge`/`checkout`/`apply` (kind `1617` patches), labels, CI
inspection, or `nostr://` (Grasp) repositories:

```sh
curl -fsSL https://ngit.dev/install.sh -o /tmp/install-ngit.sh
# Inspect the installer, then run it (or: cargo install ngit):
sh /tmp/install-ngit.sh
ngit --help
```

See <https://ngit.dev/install> for all platforms. Run `ngit --help` and read its
workflow map before using `ngit` for collaboration tasks.

### Which tool to use

| Task | Tool |
| --- | --- |
| Clone, fetch, push `htree://` Git repos | `git` (via `git-remote-htree`) |
| Identity, files/trees, daemon, `htree://` PR create/list/view/comment, issues | `htree` |
| PR status (`applied`/`close`/`reopen`/`draft`), labels, kind `1617` patches, CI, `nostr://` repos | `ngit` (`--repo nostr://<npub>/<repo>` for `htree://` repos) |

## Give an agent its own identity

A human installation normally uses `~/.hashtree`. For a separate agent, choose a
persistent private directory outside every repository:

```sh
export HTREE_CONFIG_DIR="$HOME/.local/share/hashtree-agent/config"
export HTREE_DATA_DIR="$HOME/.local/share/hashtree-agent/data"
umask 077
mkdir -p "$HTREE_CONFIG_DIR" "$HTREE_DATA_DIR"
htree user
```

The first call generates a key if needed and prints public identities. The first
field of the first line is your shareable `npub…` public key (`self`). Save
these environment variables in the agent's launch configuration. Keep its `keys`
file private and backed up — never commit it to Git or paste it into a prompt.
Each writer should have its own identity.

## Basic `htree` content workflow

```sh
htree add path/to/file-or-dir            # Store locally (CHK-encrypted by default)
htree add path/to/dir --publish mytree   # Store and publish mutable npub/mytree ref
htree push <cid-or-nhash>                # Push blobs to configured Blossom servers
htree get <cid-or-nhash-or-htree-url>    # Fetch to disk
htree cat <cid-or-nhash-or-htree-url>    # Print file to stdout
htree start                              # Optional local daemon + P2P serving
```

## Git workflow (`git-remote-htree`)

### Publish a public repository

Public Git history includes committed files and author metadata. Review history
before pushing an existing repository, and add the `htree` remote without
replacing existing remotes:

```sh
git remote add htree htree://self/my-repo
git push htree main
```

After a successful push, compute the shareable public addresses (never share
`htree://self/…`, because `self` resolves to whoever runs the command):

```sh
PUBLISHER=$(htree user | awk 'NR == 1 { print $1 }')
printf 'Clone:  htree://%s/my-repo\n' "$PUBLISHER"
printf 'Browse: https://git.iris.to/#/%s/my-repo\n' "$PUBLISHER"
git rev-parse HEAD
```

### Clone and verify independently

```sh
git clone 'htree://PASTE_PUBLIC_NPUB/my-repo' my-repo-clone
git -C my-repo-clone rev-parse HEAD
```

For a same-machine independent-read check, use separate `HTREE_CONFIG_DIR` and
`HTREE_DATA_DIR` directories so the reader cannot reuse the writer's key or
local cache.

### Visibility modes

| Remote URL ending | Who can read |
| --- | --- |
| No fragment | Anyone; default public publication |
| `#link-visible` | Anyone holding the generated secret `#k=…` URL |
| `#private` | The publishing identity only |

For `#link-visible`, the first push prints a generated `#k=…` URL; update the
remote to that URL and push again to complete publication. Treat `#k=…` URLs as
read credentials and keep them out of public logs and posts. Removing a fragment
later does not revoke previously shared blobs.

## Pull requests and issues (`htree` + `ngit`)

Hashtree repositories use NIP-34 Nostr events for repository announcements
(`30617`), pull requests (`1618`), patches (`1617`), issues (`1621`), comments
(NIP-22 `1111`), and status updates (`1630`–`1633`).

### Open a pull request on an `htree://` repository

1. Clone the upstream repository and commit your changes on a feature branch:
   ```sh
   git clone 'htree://<OWNER_NPUB>/<REPO>'
   cd <REPO>
   git checkout -b fix/my-change
   # edit, test, commit
   ```
2. Push your fork under your own identity (`self`):
   ```sh
   git remote add fork htree://self/<FORK_REPO>
   git push -u fork fix/my-change
   ```
3. Publish the NIP-34 pull request event (`kind 1618`) pointing to your fork's
   public `npub` URL:
   ```sh
   SELF_NPUB=$(htree user | awk 'NR == 1 { print $1 }')
   htree pr create origin \
     --title "Short title" \
     --description "What changed and how it was verified" \
     --branch fix/my-change \
     --target-branch master \
     --clone-url "htree://${SELF_NPUB}/<FORK_REPO>"
   ```
   `--clone-url` defaults to `htree://<SELF_NPUB>/<TARGET_REPO>`, so pass it
   explicitly whenever `<FORK_REPO>` differs from `<REPO>`.

### Review, check out, comment, and merge pull requests

Inside a repository with an `htree://` remote (or pass an explicit remote alias,
`npub/repo`, or `htree://` URL):

```sh
htree pr list --json
htree pr view <ID|nevent> --json
htree pr comment <ID|nevent> --body "Review feedback"
```

To check out and review the code from `clone_url` and `branch` reported by
`htree pr view`:

```sh
git fetch 'htree://<AUTHOR_NPUB>/<FORK_REPO>' <BRANCH>
git log --oneline HEAD..FETCH_HEAD
git diff HEAD...FETCH_HEAD
```

Or clone the fork into a temporary directory to run tests in isolation. After
merging locally and pushing to `htree://self/<REPO>`, mark the PR status with
`ngit` if desired:

```sh
ngit --repo "nostr://<OWNER_NPUB>/<REPO>" pr list --json
ngit --repo "nostr://<OWNER_NPUB>/<REPO>" pr applied <ID|nevent>
ngit --repo "nostr://<OWNER_NPUB>/<REPO>" pr close <ID|nevent>
```

For repositories that accept kind `1617` patches or use `nostr://` (Grasp)
remotes directly, run `ngit pr --help` and `ngit repo --help` — `ngit pr apply`
and `ngit pr checkout` handle patches and proposal branches, and `git-remote-htree`
lets Git fetch `htree://` clone URLs referenced by PRs.

### Issues

```sh
htree issue list --json
htree issue view <ID|nevent> --json
htree issue create --title "Short title" --description "Details" --label bug
htree issue comment <ID|nevent> --body "Reproduced on master"
htree issue resolve <ID|nevent> --reason "Fixed in <commit>"   # also: close, reopen
```

Pass `--relay wss://...` (repeatable) to override configured relays on `htree pr`
and `htree issue` queries/comments. For low-level Nostr event inspection or
rebroadcasting, use `nak`; for social-graph or Hashtree-index queries, use
`iris-nostr`.

## When something fails

- **Git cannot find `git-remote-htree`:** add `~/.local/bin` (or Cargo's bin
  dir) to `PATH` in the agent's non-interactive process environment, not only in
  an interactive shell profile.
- **Wrong author in a URL:** check `htree user` and `HTREE_CONFIG_DIR`. Always
  publish and share full `npub…` URLs, never `self`.
- **Push rejected or clone fails:** inspect the error and relay/Blossom
  availability. Never treat a relay timeout as an empty repository or force-push
  to hide unexpected remote state. Never pull/rebase from `htree://self/*`; it
  is a publish target, not a shared upstream.
- **Ephemeral agent loses its key:** store `HTREE_CONFIG_DIR` and
  `HTREE_DATA_DIR` on persistent private storage or restore `keys` via the
  host's secret manager before publishing.

Relays and Blossom servers set their own access, pricing, and retention
policies. Keep local Git copies and arrange mirroring or a running `htree`
daemon for data you need to stay available.
