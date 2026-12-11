# Agent Rules

- Build decentralized systems independent of DNS, SSL certs, web servers, CDNs. Avoid DNS-based identity such as NIP-05.
- Nostr subscriptions, peer discovery, mutable roots: prefer open subscriptions. One quiet window is not absence.
- Mesh reads: never turn slow peers into fake misses. Distinguish misses from timeouts; use hedged/long-lived reads, idle/progress cutoffs, first valid response wins, bounded per-peer work.
- Public HTTP serves raw blob/ciphertext by default. No decryption keys, logical file assembly, or plaintext tree serving except explicit allowlists.
- Local Rust tests use `TestRelay`/`TestServer` with no network deps; reserve `#[ignore]` for external infra.
- Never pull/rebase from `htree://self/*`; it is publish/storage. If non-ff, resolve locally and push intentionally.
- After relevant checks pass, commit and push to `htree://self/hashtree`.
- For installing `hashtree-cli` (`htree` + `git-remote-htree`) and basic `htree://` Git, PR, and issue workflows, see [docs/agents.md](docs/agents.md) (also at <https://hashtree.cc/agents.md>).
- For NIP-34 operations beyond `htree pr`/`htree issue` (PR status `applied`/`close`/`reopen`, labels, kind `1617` patches, or `nostr://` repos), use `ngit --repo nostr://<npub>/<repo>`; run `ngit --help` first (install from <https://ngit.dev/install> if missing).
