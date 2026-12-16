# Agent Rules

- Build decentralized systems independent of DNS, SSL certs, web servers, CDNs. Avoid DNS-based identity such as NIP-05.
- Nostr subscriptions, peer discovery, mutable roots: prefer open subscriptions. One quiet window is not absence.
- Mesh reads: never turn slow peers into fake misses. Distinguish misses from timeouts; use hedged/long-lived reads, idle/progress cutoffs, first valid response wins, bounded per-peer work.
- Public HTTP serves raw blob/ciphertext by default. No decryption keys, logical file assembly, or plaintext tree serving except explicit allowlists.
- Local Rust tests use `TestRelay`/`TestServer` with no network deps; reserve `#[ignore]` for external infra.
- Never pull/rebase from `htree://self/*`; it is publish/storage. If non-ff, resolve locally and push intentionally.
- Check `git config --local --get htree.publisher` before publishing. Verify a configured signer with `htree user --as project`. PRs and issues use the personal default unless you pass `--as`. Use `htree user list --json` to inspect saved identities without generating keys. Never put secrets in arguments.
- After relevant checks pass, commit and push to `htree://self/hashtree`.
- For installing `hashtree-cli` (`htree` + `git-remote-htree`) and basic `htree://` Git, PR, and issue workflows, see [README.md](README.md#quick-start-humans-and-agents).
- For NIP-34 operations beyond `htree pr`/`htree issue` (labels, kind `1617` patches, or `nostr://` repos), use `ngit --repo nostr://<npub>/<repo>`; run `ngit --help` first (install from <https://ngit.dev/install> if missing).
