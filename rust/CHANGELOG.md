# Changelog

## Unreleased

- Fixed Haps-managed unaudited update retries (`hashtree-updater 0.3.19`, `tauri-plugin-hashtree-updater 0.3.19`): accept routine/partial-relay stderr notices during `haps update --check --json` (still blocking on total `Feedback refresh unavailable` errors), match zero-audit errors wrapped by unpinned-source context, and honor `inherit_unaudited: true` when retrying after a transient failure on newer Haps clients.

## 0.5.39 - 2026-12-29

- Haps-managed apps using hashtree-updater 0.3.18 can update an unaudited installation with an older Haps client at the default audit threshold. The retry checks both releases, pins the selected version and publisher, and stops on warnings, mutes, dependencies or missing policy data. Newer clients retain control of the audit decision.

## 0.5.38 - 2026-12-29

- **Safe multi-ref and concurrent Git pushes (`git-remote-htree 0.4.27`, `hashtree-cli 0.5.38`):** Preserve untouched, up-to-date, and rejected branches during multi-ref pushes instead of dropping them from the remote; serialize same-host concurrent pushes with a per-repo advisory lock, cache published roots locally, and add pre-publish CAS + post-publish read-after-write verification with reload-and-remerge retries so simultaneous PR branch pushes do not overwrite each other; preserve remote `HEAD`, packs, and working-tree bases when pushing non-HEAD branches from checkouts missing remote `HEAD`'s latest commit; reject directory/file ref path conflicts cleanly.
- **Compressed cached `htree add`, Nostr mirror contention fixes, and workspace cohort (`hashtree-cli 0.5.38`, `hashtree-lmdb 0.3.14`, `hashtree-fs 0.3.15`, `hashtree-client 0.2.17`):** Support `--compress` together with `--cache` in `htree add`; keep live Nostr mirroring active during profile transaction contention and defer startup history until the first profile snapshot is acquired; reclaim unreferenced external packs, bound the local git root cache, and update dependent workspace crates for the `0.5.38` release cohort.

## 0.5.37 - 2026-12-25

- **Optional compressed leaf encryption suites (`hashtree-core 0.3.10`, `hashtree-index 0.3.12`, `hashtree-cli 0.5.37`, `@hashtree/core 0.4.9`, `@hashtree/worker 0.4.48`):** Add suite `03` (`chk-deflate-v1`) and suite `04` (`rnd-deflate-v1`) leaf chunk raw DEFLATE compression before AES-256-GCM encryption with fixed 8 MiB hard output cap, exact parent link `s` length verification, strict trailing-byte rejection, manifest-node rejection, and opt-in `htree add --compress` (pinned pure-Rust `flate2`/`miniz_oxide` level 6, 2 KiB minimum, 32 KiB fast-skip probe, and >= 1/8 savings gate).
- Git lookups and pushes recover from a damaged local lookup cache once a relay has answered, instead of failing until the cache is removed by hand. They still stop when relays or the author's own index cannot be read, and a relay that cannot be reached no longer counts as having answered.
- Trimming that cache, including with `htree storage evict`, keeps the events its current index still uses.

## 0.5.36 - 2026-12-21

- **Nostr CI (`htree ci`) and PR merge CI gate (`git-remote-htree 0.4.26`, `hashtree-cli 0.5.36`):** Inspect Nostr CI runs, trigger workflows, and optionally gate `htree pr merge` on trusted CI checks.
- **NIP-5A site manifest read support (`hashtree-resolver 0.3.9`, `hashtree-cli 0.5.36`):** Read NIP-5A manifests supporting both `x/hashtree` roots and flat `path` entries.
- **Opt-in OS keychain, `--nsec-file`, and NIP-5F local signer socket (`hashtree-config 0.2.90`, `git-remote-htree 0.4.26`, `hashtree-cli 0.5.36`):** Keep normal CLI usage file-based with zero automatic OS keychain prompts; add opt-in `htree user add --keychain` / `--from-keychain <npub>` (shared `nostr` service compatible with `ngit`), one-shot `--nsec-file` / `HTREE_NSEC_FILE`, and `htree user signer-socket` exposing file-backed keys over a `0600` NIP-5F Unix socket.
- **Streaming memory, CLI startup, and modular `--features ops` split (`hashtree-core 0.3.9`, `hashtree-cli 0.5.36`):** Eliminate 2 MiB -> 4 MiB chunk over-allocation and redundant public-stream chunk copies in `put_stream_with_progress`; use constant-memory unbatched `NullStore` for `htree add --only-hash`; skip multi-thread Tokio/rustls startup for synchronous CLI commands; gate server-specific LMDB pool migration, bulk Nostr index projection/repair, and routed post-search sync behind `--features ops` (off by default) and update dependent workspace crates for the `0.5.36` release cohort.

## 0.5.35 - 2026-12-20

- Push public, link-visible and private Git repositories to cache-only Blossom writers without owner confirmation. Keep another copy because caches can evict data.
- `git-remote-htree 0.4.25` accepts both forms of Git’s object format request. This restores remote listing and cloning with Git 2.39.5, including Debian Bookworm.

## 0.5.34 - 2026-12-20

- Git pushes now work with cache-only Blossom writers for public, link-visible and private repositories. No owner list or configuration change is required. The helper checks root readability and still supports optional full readback for public mirrors. Caches can evict data, so keep another copy.
- `git-remote-htree 0.4.24` also resolves annotated tags in packed and base refs.
- Since the previous binary release, the CLI adds paid-demand caching, deterministic hybrid torrent packing and shared rate limits for FIPS transit and file uploads.

## 0.5.31 - 2026-12-17

- **Multihop paid HTL forwarding, attenuated neighbor Bloom routing, zero-copy torrent seedbox, and Node Control API (`hashtree-network 0.4.8`, `hashtree-paid-retrieval 0.1.10`, `hashtree-cli 0.5.31`):** Add balance- and credit-gated multihop HTL forwarding for Cashu (`hashtree.paid-blob/1`) and peer-credit (`peer-payments/v1`) with cycle suppression, SHA-256 verification, local hit caching, and 24–1,000 node network simulations; add split-horizon 16 KiB attenuated per-hop Bloom filter routing (`hashtree.bloom/1`, `HTB2`, FIPS port `39022`, native `u64` words, generation-gated idle suppression) so cold lookups steer down shortest-path hop gradients privately without public seeder announcements; add lock-free zero-copy watch-folder seeding (`FsSeedStore`), daemon `[torrent_seeder]` with revenue-aware eviction, `htree torrent watch` / `htree torrent seedbox`, authenticated `/api/node/*` + `/api/umbrel/widget` endpoints, and optional `HTREE_UI_STATIC_DIR` SPA serving.
- **Trustless hybrid/v2 BitTorrent bridge, BUD-03 Blossom write-server discovery, and per-command saved signer selection (`hashtree-bittorrent 0.2.9`, `hashtree-nvpn-exit 0.1.1`, `hashtree-config 0.2.89`, `hashtree-resolver 0.3.8`, `git-remote-htree 0.4.22`, `hashtree-cli 0.5.31`):** Add trustless BEP 52 v2/v1 Hashtree/FIPS torrent bridge with live earn/spend E2E tests and multi-exit budget improvements; discover own BUD-03 `kind 10063` Blossom write servers with non-blocking fanout and SWR caching; select saved `htree` signers per command while respecting repository-local publishers.
- **Haps-managed updater cohort and dependent workspace crates (`hashtree-updater 0.3.14`, `tauri-plugin-hashtree-updater 0.3.14`, `hashtree-blossom 0.3.10`, `hashtree-client 0.2.14`, `hashtree-cashu-cli 0.3.8`, `hashtree-ffi 0.3.10`, `hashtree-fips-transport 0.5.13`, `hashtree-embedded 0.4.24`, `hashtree-embedded-ffi 0.3.20`):** Include Haps-managed update delegation and unified Haps release support in the `0.5.31` workspace release cohort.
  - **Automatic Haps-managed self-update delegation (`hashtree-updater 0.3.13`, `tauri-plugin-hashtree-updater 0.3.13`):** Add `detect_haps_install`, `current_haps_install`, `haps_release_event_id`, `find_haps_binary`, and `apply_haps_managed_update*` so Haps-installed CLIs and desktop apps detect updates themselves and delegate atomic slot switching directly to `haps --home <home> update <publisher>/<pkg> --if-current <id> [--release <id>] --json` without requiring manual `haps` commands.
  - **Unified Haps release support (`hashtree-updater 0.3.12`, `tauri-plugin-hashtree-updater 0.3.12`):** Support `haps://npub1.../<package>[/<channel>]` references reading signed Haps `kind 32267` (`haps.package-head.v1`) and `kind 30078` (`haps.release.v1` + `haps/release-meta-v1`) releases over `nostr-pubsub` and native public Hashtree DAGs (with legacy CHK `blobs/aa/bb/rest` fallback); materialize unpacked `haps.files.v1` payloads or synthesize `.app.tar.gz`/`.tar.gz`/`.zip` archives without duplicate uploads; add single-window dual-source fallback (`check_with_fallback`, `select_product_update_with_fallback`) and `is_haps_managed_install` / `is_haps_managed_executable` guards.

## 0.5.30 - 2026-12-15

- **Default pure-Rust Nostr VPN exit BitTorrent engine and paid FIPS sharing (`hashtree-nvpn-exit 0.1.0`, `hashtree-bittorrent 0.2.8`, `hashtree-paid-retrieval 0.1.9`, `hashtree-cli 0.5.30`, `hashtree-embedded 0.4.23`, `hashtree-embedded-ffi 0.3.19`):** Ship a pure-Rust userspace Nostr VPN paid exit client (`kind: 37196` v5 offer discovery, `kind: 7368` rating/country-diverse ranking, Cashu Spilman v2 `SIG_ALL` + NUT-28 P2BK + DLEQ/reclaim ledger, IPv4/UDP/TCP/DNS/HTTP, multi-exit failover/rollover) and pure-Rust BEP 3/5/6/9/10/15/19/47/52 v1/v2/hybrid BitTorrent engine enabled in default `htree` binaries with zero C++ `libtorrent` dependencies (`htree torrent exits|reclaim|inspect|export|get|import|share`, `--via-nvpn`, `--publish`, `--share-paid`, while keeping `htree torrent seed` and `ht_pay` opt-in under `--features bittorrent`); add `htree paid serve` for one-command paid Hashtree FIPS sharing and opt-in `[paid_retrieval.client] discover_fips_peers = true` dynamic paid buying from connected FIPS peers.
- **ETB-v3 `BlobRouter`, tiered FIPS peer budgets, frame policy, WebRTC multihop queries, and Git push readback (`hashtree-network 0.4.7`, `hashtree-fips-transport 0.5.12`, `hashtree-updater 0.3.11`, `tauri-plugin-hashtree-updater 0.3.11`, `git-remote-htree 0.4.21`):** Upgrade `BlobRouter` to ETB-v3; add tiered peer resource budgets and serverless `/ws` FIPS pubsub for embedded hosts; enforce `iris-frame-policy.json` same-publisher `frame-ancestors` on `*.iris.localhost`; support WebRTC multihop `nostr-event-index` queries; and allow explicit full readback for untracked public Git writers.

## 0.5.28 - 2026-12-13

- **Local per-checkout publisher routing/guards, SHA1DC verification, `nhash` clone/fetch, and SHA-256 Git repos (`git-remote-htree 0.4.20`, `hashtree-cli 0.5.28`, `hashtree-embedded 0.4.21`, `hashtree-embedded-ffi 0.3.18`):** Support local `git config htree.publisher <npub>` routing via `htree://project/<repo>` (listing available local signing keys when unset, rejecting `nsec1...` values, and failing fast on mismatched `htree://self/<repo>` pushes unless `git config htree.allowPublisherMismatch true`); verify fetched Git loose objects with `sha1collisiondetection` (SHA1DC) before writing to `.git/objects`; add relayless immutable `htree://nhash1...` clone and incremental fetch; and add end-to-end support for SHA-256 Git repositories.

## 0.5.27 - 2026-12-13

- **Safe NIP-34 `kind: 30617` announcements and GRASP/`ngit` interop (`git-remote-htree 0.4.19`, `hashtree-cli 0.5.27`, `hashtree-embedded 0.4.20`, `hashtree-embedded-ffi 0.3.17`):** Preserve existing `name`, `clone`, `relays`, `euc`, `personal-fork`, `forked-from`, `maintainers`, `content`, and unknown NIP-34 tags instead of overwriting them on public pushes; skip redundant `kind: 30617` republishes when metadata is unchanged; avoid clobbering GRASP/`ngit`-managed announcements by checking local self `nostr://`/`grasp://` remotes (`nostr.repo`), querying all configured relays plus author NIP-65 (`kind: 10002`) write relays with EOSE tracking, refusing blind publishes on incomplete lookups, and adding `git config htree.announce false|true|auto` (`HTREE_ANNOUNCE`); treat announced or `ngit`-managed empty `htree://` targets as empty on `list` (`git ls-remote`) so `ngit sync`/`git push` can bootstrap brand-new `htree://` mirrors directly without a manual seed push.

## 0.5.26 - 2026-12-12

- Fixed a privacy bug in `git-remote-htree` 0.4.18 and `hashtree-cli` 0.5.26. Earlier helpers could make a restricted repository public when the owner pushed without its URL fragment. Pushes now stop when an observed private or link-visible root cannot be opened, including with `--force` and `force_upload`. Private clone URLs printed after a push now include `#private`.
- Check existing remotes for `#private` or the original `#k=` fragment before pushing. If a repository was already published publicly, treat its history as exposed and rotate affected credentials. Updating the helper cannot retract previously published data.

## 0.5.25 - 2026-12-12

- **Git remote helper packing, deletions, worktree preservation, and Blossom diagnostics (`git-remote-htree 0.4.17`, `hashtree-cli 0.5.25`, `hashtree-embedded 0.4.18`, `hashtree-embedded-ffi 0.3.15`):** Preserve the base working tree and `.git/index` in O(1) when `HEAD` is unchanged over pack-only bases (avoiding `ObjectNotFound` repair hydrations) and import `HEAD`'s tree/blobs on uncached/force non-HEAD pushes; publish updated repository roots on deletion-only pushes (re-pointing `HEAD` if its target branch is deleted) instead of reporting `[deleted]` without publishing; use `git merge-base` for forked branch/tag delta pushes and build self-contained `<= 16 MiB` pack checkpoints across both single-ref fork pushes and multi-ref batch pushes; fail fast after the initial ≤16-blob / ≤256 KiB upload wave with an actionable `blossom.write_servers` message when a Blossom writer does not track ownership for the caller's key.

## 0.5.24 - 2026-12-12

- **NIP-34 pull request status commands and default relay parity (`hashtree-cli 0.5.24`, `git-remote-htree 0.4.16`, `hashtree-config 0.2.88`):** Add `htree pr merge` (aliases `apply`/`applied`, optional `--merge-commit <sha>`), `htree pr close`, `htree pr reopen`, and `htree pr draft` publishing NIP-34 status events (kinds `1630`–`1633`) with `"root"` markers; add `wss://relay.ditto.pub` to `DEFAULT_RELAYS` to match TypeScript and Iris Git defaults; update quick-start docs and agent skill instructions.
- **Git tag & same-SHA push safety and workspace cohort (`git-remote-htree 0.4.16`, `hashtree-blossom 0.3.9`, `hashtree-client 0.2.13`, `hashtree-cashu-cli 0.3.7`, `hashtree-ffi 0.3.9`, `hashtree-updater 0.3.10`, `tauri-plugin-hashtree-updater 0.3.10`, `hashtree-embedded 0.4.17`, `hashtree-embedded-ffi 0.3.14`):** Preserve the HEAD working tree on tag and same-SHA delta pushes, and update dependent workspace crates for the `0.5.24` release cohort.

## 0.5.23 - 2026-12-11

- **Author BUD-03 (kind 10063) Blossom server discovery and opt-in publishing (`hashtree-config 0.2.87`, `hashtree-resolver 0.3.7`, `hashtree-client 0.2.12`, `git-remote-htree 0.4.15`, `hashtree-cli 0.5.23`):** Automatically discover and append viewed authors' sanitized public HTTPS Blossom read servers from kind `10063` (enabled by default, configurable via `blossom.discover_author_servers`), and add merge-safe opt-in kind `10063` publishing via `NostrRootResolver::publish_blossom_servers`, `htree blossom list`, and `htree blossom publish` (`--replace`, `--dry-run`).
- **`git-remote-htree` & Blossom reliability (`hashtree-core 0.3.8`, `hashtree-blossom 0.3.8`, `git-remote-htree 0.4.15`):** Write split Git commit-graph chains with `--changed-paths` Bloom filters on push, preserve remote `HEAD` when pushing non-HEAD branches and single-ref tags, load refs from directories split across fanout nodes (`hashtree_core::is_internal_directory_link`), build checkpoint packs inside the object directory to avoid cross-device renames, page Blossom owner listings with BUD-12 cursors, and isolate rebuild-mode push tests.
- **CLI collaboration trust filtering, Nostr index pruning, and workspace cohort (`hashtree-cli 0.5.23`, `hashtree-nostr 0.4.11`, `hashtree-index 0.3.10`, `hashtree-nostr-social-graph-heed 0.2.1-hashtree.5`, `hashtree-peer-payments 0.1.2`, `hashtree-fips-credit-link 0.1.3`, `hashtree-bittorrent 0.2.7`, `hashtree-buckets 0.1.5`, `hashtree-cashu-cli 0.3.6`, `hashtree-collection 0.3.10`, `hashtree-embedded 0.4.16`, `hashtree-embedded-ffi 0.3.13`, `hashtree-ffi 0.3.8`, `hashtree-fips-transport 0.5.9`, `hashtree-fs 0.3.12`, `hashtree-fuse 0.3.6`, `hashtree-lmdb 0.3.11`, `hashtree-network 0.4.6`, `hashtree-nostr-pubsub 0.4.11`, `hashtree-paid-retrieval 0.1.8`, `hashtree-s3 0.3.6`, `hashtree-updater 0.3.9`, `tauri-plugin-hashtree-updater 0.3.9`):** Add social-graph trust annotations and filtering for `htree pr` and `htree issue`, add local parallel `prune-authors` commands for Nostr index archives and routed post search with `nostr-social-graph 0.2.6`, refresh the Alpine 3.22 `xz-libs 5.8.5-r0` Linux musl release pin, and update dependent workspace crates for the `0.5.23` release cohort.

## 0.5.21 - 2026-12-08

- **Single-binary `htree nostr-index sync` daemon, catch-up, and hydration (`hashtree-cli 0.5.21`, `hashtree-nostr 0.4.10`):** Add the native `htree nostr-index sync` continuous catch-up and live publishing daemon with restart resume, batched ID reconciliation, bisected relay batching, `syncfs` coverage persistence, depth-1 hydration of quoted posts, reply parents, reposts, and profiles, distance-tiered author caps with graceful best-effort capping and malformed-event skipping, adaptive FIPS pubsub probe backoff and zero-peer wait bypass, partial kind-30064 self-publish resume, and transient HTTP/relay transport retries during root publishing and public archive verification.
- **Storage retention and pin management (`hashtree-cli 0.5.21`):** Support `ref_key` pin replacement, add `/api/unpin-tree` and bulk `/api/unpin-trees` metadata cleanup endpoints, skip raw blob reads in `collect_tree_hashes`, and raise the metadata LMDB mapsize to 64 GiB.
- **Android `hashtree-fs`, local-first releases, and dependent workspace crates (`hashtree-fs 0.3.11`, `hashtree-client 0.2.11`, `hashtree-nostr-pubsub 0.4.10`, `git-remote-htree 0.4.14`, `hashtree-embedded 0.4.14`, `hashtree-embedded-ffi 0.3.11`):** Use `libc::__errno` on Android in `hashtree-fs`, default local release publication and install verification to Hashtree-first with optional GitHub mirroring, and update dependent workspace crates for the `0.5.21` release cohort.

## 0.5.20 - 2026-12-07

- **FIPS `0.4.134` and `nostr-pubsub-fips 0.7.5` (`hashtree-fips-transport 0.5.8`, `hashtree-fips-credit-link 0.1.2`, `hashtree-paid-retrieval 0.1.7`, `hashtree-cli 0.5.20`, `hashtree-cashu-cli 0.3.5`):** Upgrade `nvpn-fips-core` to `0.4.134`, `nvpn-fips-tcp-endpoint` to `0.2.68`, and `nostr-pubsub-fips` to `0.7.5` across the Rust workspace.
- **Storage, B-tree merge, and Nostr index performance (`hashtree-core 0.3.7`, `hashtree-index 0.3.9`, `hashtree-collection 0.3.9`, `hashtree-lmdb 0.3.10`, `hashtree-nostr 0.4.9`, `hashtree-cli 0.5.20`):** Add `PoolStore` mirror-backed recovery with self-describing pack footers, parallel B-tree merge with unified 9-tree waves, zero-alloc codec paths, coalesced pack batch reads, and a 2-gen NVMe tree-node cache.
- **Workspace crates (`git-remote-htree 0.4.13`, `hashtree-bittorrent 0.2.6`, `hashtree-blossom 0.3.7`, `hashtree-buckets 0.1.4`, `hashtree-client 0.2.10`, `hashtree-embedded 0.4.13`, `hashtree-embedded-ffi 0.3.10`, `hashtree-ffi 0.3.7`, `hashtree-fs 0.3.10`, `hashtree-fuse 0.3.5`, `hashtree-network 0.4.5`, `hashtree-nostr-pubsub 0.4.9`, `hashtree-resolver 0.3.6`, `hashtree-s3 0.3.5`, `hashtree-updater 0.3.8`, `tauri-plugin-hashtree-updater 0.3.8`):** Update dependent workspace crates for `hashtree-core 0.3.7` and the `0.5.20` release cohort.

## 0.5.18 - 2026-12-06

- **Storage, cloud, and local adapter throughput (`hashtree-core 0.3.6`, `hashtree-fs 0.3.9`, `hashtree-s3 0.3.4`, `hashtree-blossom 0.3.6`, `hashtree-client 0.2.9`, `hashtree-cli 0.5.18`):** Key `MemoryStore` by native `[u8; 32]` with O(1) `total_bytes`/`stats()` and batched `BufferedStore` writes/deletes; wire `FsBlobStore` `Store::supports_batch_get`/`get_many`; add bounded parallel S3 sync, batched `DeleteObjects`, singleflight GET coalescing, `HEAD`-only `blob_size`, and concurrent `get_many`; add Blossom `Arc<Vec<u8>>` LRU cache, singleflight GET coalescing, `POST /blob/batch` `get_many`, read-server `HEAD` `has()`/`blob_size`, and zero-clone upload bodies; add `hashtree-client` dead-daemon cooldown, immediate hedge wakeup, `stat`/`HEAD` metadata, and singleflight; optimize `hashtree-cli` `LocalStore::Fs`, `StorageRouter`, `AccessRecordingStore`, `PooledReadStore`, `ShardedFsStore`, `HttpDaemonStore`, and transacted `StateDb::filter_unuploaded`.
- **Network, transport, BitTorrent, and Nostr resolver adapters (`hashtree-network 0.4.4`, `hashtree-fips-transport 0.5.7`, `hashtree-bittorrent 0.2.5`, `hashtree-resolver 0.3.5`):** Add local `primary` fast-path, singleflight, batch forwarding, and skip local-hit cache write-backs in `RoutedStore`/`BlobRouter`; add keep-alive per-peer connection pooling, multi-chunk progress loops, and off-actor SHA-256 verification in `TcpBlobTransport`; batch single-pass verified `Snapshot::new` reads and release window mutex across I/O in `hashtree-bittorrent`; release subscription write locks before channel sends and pre-filter/deduplicate events before Schnorr verification and NIP-44 decryption in `NostrRootResolver`.
- **Workspace crates (`git-remote-htree 0.4.12`, `hashtree-buckets 0.1.3`, `hashtree-collection 0.3.8`, `hashtree-embedded 0.4.12`, `hashtree-embedded-ffi 0.3.9`, `hashtree-ffi 0.3.6`, `hashtree-fuse 0.3.4`, `hashtree-index 0.3.8`, `hashtree-lmdb 0.3.9`, `hashtree-nostr 0.4.8`, `hashtree-nostr-pubsub 0.4.8`, `hashtree-paid-retrieval 0.1.6`, `hashtree-updater 0.3.7`, `tauri-plugin-hashtree-updater 0.3.7`):** Update dependent workspace crates for `hashtree-core 0.3.6` and the `0.5.18` release cohort.

## 0.5.17 - 2026-12-05

- **Batched BFS B-tree reads & 64k pool commit coalescing (`hashtree-core 0.3.5`, `hashtree-index 0.3.7`, `hashtree-collection 0.3.7`, `hashtree-lmdb 0.3.8`, `hashtree-cli 0.5.17`):** Add `Store::supports_batch_get` and `HashTree::list_directories_batch`, batch BFS B-tree node lookups and updates via elevator-sorted `get_many` across LMDB/read-only pool stores and catch-up read caches, and coalesce 64k pool commits.
- **NIP-34 repository metadata on push (`git-remote-htree 0.4.11`, `hashtree-cli 0.5.17`):** Extract and emit repository `description`, `topics`, `image`, and `homepage` metadata on NIP-34 announcements during Git pushes while preserving existing fields.
- **Workspace crates (`hashtree-blossom 0.3.5`, `hashtree-buckets 0.1.2`, `hashtree-network 0.4.3`, `hashtree-resolver 0.3.4`, `hashtree-s3 0.3.3`, `hashtree-fuse 0.3.3`, `hashtree-ffi 0.3.5`, `hashtree-fips-transport 0.5.6`, `hashtree-paid-retrieval 0.1.5`, `hashtree-updater 0.3.6`, `hashtree-nostr 0.4.7`, `hashtree-bittorrent 0.2.4`, `tauri-plugin-hashtree-updater 0.3.6`, `hashtree-fs 0.3.8`, `hashtree-nostr-pubsub 0.4.7`, `hashtree-client 0.2.8`, `hashtree-embedded 0.4.11`, `hashtree-embedded-ffi 0.3.8`):** Update dependent workspace crates for `hashtree-core 0.3.5` and the `0.5.17` release cohort.

## 0.5.16 - 2026-12-05

- **FUSE caching, chunked write-back, and Merkle root diff (`hashtree-fuse 0.3.2`, `hashtree-cli 0.5.16`):** Add bounded content-addressed decrypted block/chunk and parsed tree-node caches with lock-free reads, chunked dirty write-back buffers with `put_many` batched commits, and O(changed) Merkle root diffing in `replace_root` so unchanged subtrees skip full re-indexing and preserve warm caches.
- **Filesystem blob store syscall & batch optimizations (`hashtree-fs 0.3.7`, `git-remote-htree 0.4.10`, `hashtree-cli 0.5.16`):** Optimize `FsBlobStore` hot paths with dirfd-relative Unix I/O, parallel directory walks, batched `has_many_sync`/`get_many_sync`/`put_many_sync`/`delete_many_sync`, `Store::has_committed_many` support, and safer Windows file replacement handling.
- **LMDB pool, multi-index collection, and Nostr catch-up throughput (`hashtree-core 0.3.4`, `hashtree-lmdb 0.3.7`, `hashtree-index 0.3.6`, `hashtree-collection 0.3.6`, `hashtree-nostr 0.4.6`, `hashtree-cli 0.5.16`):** Add `Store::has_committed_many` for fast duplicate checks; optimize `PoolStore` with lock-free open, member-first batch commits, batched verified `get_many_sync`, parallel/sorted `delete_many_sync`, cached external pack file descriptors, and skipped catalog `last_accessed` updates on optimistic ingest; parallelize multi-index collection writes, compaction tree depth probes, per-relay Nostr catch-up batches, and coverage fsyncs.
- **Workspace crates (`hashtree-blossom 0.3.4`, `hashtree-buckets 0.1.1`, `hashtree-network 0.4.2`, `hashtree-resolver 0.3.3`, `hashtree-s3 0.3.2`, `hashtree-paid-retrieval 0.1.4`, `hashtree-updater 0.3.5`, `hashtree-bittorrent 0.2.3`, `tauri-plugin-hashtree-updater 0.3.5`, `hashtree-nostr-pubsub 0.4.6`, `hashtree-client 0.2.7`, `hashtree-ffi 0.3.4`, `hashtree-fips-transport 0.5.5`, `hashtree-embedded 0.4.10`, `hashtree-embedded-ffi 0.3.7`):** Update dependent workspace crates for `hashtree-core 0.3.4` and the `0.5.16` release cohort.

## 0.5.14 - 2026-12-05

- **LMDB lock-free open, faster eviction, and batched reads (`hashtree-lmdb 0.3.6`, `hashtree-fs 0.3.6`, `hashtree-client 0.2.6`, `hashtree-cli 0.5.14`, `hashtree-embedded 0.4.9`, `hashtree-embedded-ffi 0.3.6`):** Open existing LMDB databases in a `read_txn` fast path so read-only commands and reopens no longer block on active writers; switch LMDB existence checks to key-only probes without faulting blob overflow pages; add `LmdbBlobStore::has_many_sync` and sorted parallel `get_many_sync`; optimize `evict_to_target`, `delete_many_sync`, and `delete_blob_in_txn` with hash-sorted batches, parallel leaf-page prewarming before acquiring `write_txn`, metadata-first size lookup, short-circuited external checks, and coalesced once-per-commit `stats` updates.
- **Fast cold-cache Git archive verification (`git-remote-htree 0.4.9`, `hashtree-cli 0.5.14`):** Replace sequential single-blob `archive_hashes` traversal (which issued one HTTP `GET` and one `F_FULLFSYNC` LMDB write transaction per evicted block) with bounded level-batched BFS using `POST /blob/batch` prefetching, 2,048-item / 16 MiB `put_many` cache writes, batched `LocalStore::has_many` / `get_many`, parallel SHA-256 verification and `WalkContext::decode`, sorted batched upload reads, and a silent-when-fast 5 s progress reporter.

## 0.5.13 - 2026-12-05

- **Storage buckets & fixed-term paid storage leases (`hashtree-buckets 0.1.0`, `hashtree-cli 0.5.13`, `hashtree-cashu-cli 0.3.4`, `hashtree-paid-retrieval 0.1.3`, `hashtree-embedded 0.4.8`, `hashtree-embedded-ffi 0.3.5`):** Add named logical storage allocations (`cache`/`own`/`hosted`) sharing deduplicated verified ciphertext on physical stores (`PoolStore`/LMDB/FS), operator Blossom quota grants, fixed-term prepaid Cashu storage leases (`/storage/terms`, `/storage/quote`, `/storage/purchase`, `/storage/grants`) with reserved physical capacity and restore grace periods, durable request-keyed `htree-cashu` WAL (`retrieval` vs `storage-lease` purpose separation, fee-cap enforcement, receive reconciliation), bucket-scoped paid retrieval with zero-body-read size probes and bounded restart resync, `htree storage` / `htree status` CLI views, clean embedded daemon reload shutdown, 8 MiB CLI/daemon startup stack on all platforms, and full in-place backwards compatibility for existing installs.
- **Opt-in paid BitTorrent (`hashtree-bittorrent 0.2.2`, `hashtree-cli 0.5.13`):** Add opt-in BEP 10 `ht_pay` paid piece retrieval on libtorrent and expose it under `htree torrent` while preserving ordinary BitTorrent interoperability.
- **Git & NIP-34 tooling (`git-remote-htree 0.4.8`, `hashtree-cli 0.5.13`, `hashtree-index 0.3.5`, `hashtree-lmdb 0.3.5`, `hashtree-fs 0.3.5`, `hashtree-collection 0.3.5`, `hashtree-nostr 0.4.5`, `hashtree-nostr-pubsub 0.4.5`, `hashtree-client 0.2.5`):** Add `htree issue` and `htree pr view/comment` commands, allow new-repo pushes when a third-party index is unreadable, restore workspace `cargo fmt` compliance, align catchup/PR integration tests with 8 parallel workers, and honor configured cold pubsub discovery timeout on the first catchup author.

## 0.5.6 - 2026-12-04

- **Latest FIPS, Nostr Pubsub, and Social Graph cohort (`hashtree-cli 0.5.6`, `hashtree-embedded 0.4.7`, `hashtree-fips-transport 0.5.4`, `hashtree-paid-retrieval 0.1.2`, `hashtree-fips-credit-link 0.1.1`, `hashtree-peer-payments 0.1.1`, `hashtree-nostr-social-graph-heed 0.2.1-hashtree.4`, `hashtree-nostr 0.4.4`, `hashtree-nostr-pubsub 0.4.4`, `hashtree-updater 0.3.4`, `git-remote-htree 0.4.7`, `tauri-plugin-hashtree-updater 0.3.4`):** Adopt `nvpn-fips-core 0.4.129`, `nvpn-fips-tcp 0.2.7`, `nvpn-fips-tcp-endpoint 0.2.63`, `nostr-pubsub 0.1.26`, `nostr-pubsub-fips 0.7.0`, `nostr-pubsub-relay 0.1.17`, `nostr-pubsub-reconcile 0.1.5`, `nostr-pubsub-social-graph 0.3.5`, and `nostr-social-graph 0.2.5`, updating `hashtree-cli` routed-peer configuration to binary/hex `PeerIdentity` APIs.
- **B-tree compaction, unary-chain self-healing & LMDB/catch-up throughput (`hashtree-index 0.3.4`, `hashtree-lmdb 0.3.4`, `hashtree-nostr 0.4.4`, `hashtree-cli 0.5.6`):** Eliminate and self-heal unary internal B-tree nodes, add verified subtree-preserving B-tree compaction (`preserve_height=3`), parallelize B-tree frontier expansion and batch author reconciliation, chunk large LMDB `put_many` commits with 64-worker dynamic work-stealing and coalesced adaptive pool writes, cache verified pin-tree subtrees recursively, and add opt-in author write-relay outbox with conditional NIP-77 negentropy.

## 0.5.5 - 2026-12-03

- **Release binary size optimization & dependency reduction (`hashtree-cli 0.5.5`, `hashtree-cashu-cli 0.3.3`, `git-remote-htree 0.4.6`, `hashtree-config 0.2.86`, `hashtree-lmdb 0.3.3`, `hashtree-nostr-social-graph-heed 0.2.1-hashtree.3`):** Decouple `htree-cashu` from `hashtree-cli` (moving `CashuConfig` into `hashtree-config`) and split release Cargo invocations so Cashu/CDK and `reqwest` compression crates do not unify into `htree`; replace the duplicated release `git-remote-htree` binary with a pure-`std` sibling launcher dispatching to `htree __git-remote-htree`; eliminate `aws-lc-rs`/`aws-lc-sys`, `rayon`, `mime_guess`, and runtime `reqwest/blocking` from release binaries; tighten `axum`, `tower-http`, `heed`, `rustls`, and `regex` features and deduplicate `dirs`, `lru`, `socket2`, `webpki-roots`, and `git-remote-htree`'s `tokio-tungstenite`; enable `opt-level = "s"`, fat LTO, `codegen-units = 1`, and `strip = "symbols"` in `[profile.release]` with `opt-level = 3` preserved for hot crypto/hashing/compression crates (cutting `aarch64-apple-darwin` `.tar.gz` size by 58.5% from 49.49 MiB to 20.53 MiB while improving 32 MiB encrypted `cat` throughput by 11.5%).
- **Routed BM25 search & NIP-50 pubsub (`hashtree-index 0.3.3`, `hashtree-nostr 0.4.3`, `hashtree-nostr-pubsub 0.4.3`, `hashtree-cli 0.5.5`):** Move the routed leveled search engine and Nostr search indexing into workspace crates, add `htree sync-post-search` and NIP-50 pubsub queries, carry `createdAt` on routed postings for exact Latest ranking and time filtering, cache `seen_events` with concurrent author prefetching, and skip events exceeding the 256 KiB packed-page value limit.
- **Blossom batch owner check & pubkey blob timeline (`hashtree-blossom 0.3.3`, `hashtree-cli 0.5.5`):** Add the `POST /list/<pubkey>/check` batch ownership/durability check endpoint and `OwnerUploadPlan` client fallback, backed by an indexed LMDB `pubkey_blob_timeline` table with bounded legacy backfill; coalesce LMDB pin-tree leaf verification in physical pack and parallel loose-file order and add batched `/__iris/store` endpoints.
- **Haps packaging:** Add the official Hashtree Haps listing (`listings/hashtree.json`) and rendered icon (`listings/media/hashtree.png`).

## 0.5.4 - 2026-12-02

- **B-tree & search performance (`hashtree-index 0.3.2`):** Optimize Rust B-tree node encoding/decoding, point lookups, prefix/range iteration, diffing, mutations, and full-text search hot paths; fix unbalanced B-tree node splitting on overflow.
- **Reverse-proxy keep-alive & Blossom hedging (`hashtree-cli 0.5.4`, `hashtree-blossom 0.3.2`, `hashtree-client 0.2.2`, `hashtree-config 0.2.85`):** Extend loopback HTTP/1.1 keep-alive/header timeout to 300 s (keeping 30 s for non-loopback peers) to eliminate reverse-proxy TCP RST races; suppress redundant Blossom/client download hedges while a primary `200 OK` response is actively streaming body chunks (still hedging on 150 ms header stalls, 3 s body stalls, or misses/errors) and preserve `read_servers` priority order so CDN tiers precede write origins.
- **Archive ingestion (`hashtree-cli 0.5.4`):** Validate public Hashtree and Haps subtypes in forward Nostr archive imports.
- **Release & CI hardening:** Harden crates.io publication with isolated verification of unchanged crates, sparse-index visibility polling, and HTTP 429 retry/backoff; consolidate integration test binaries and optimize CI/release builds across `hashtree-cli`, `git-remote-htree`, `hashtree-lmdb`, and `hashtree-nostr`.

## 0.5.3 - 2026-11-30

- A default `cargo install hashtree-cli` includes the Git remote helper.
- Link-visible Git clone URLs now end in the repository name so plain `git clone` uses that name for the checkout.
- Product releases publish the workspace crates to crates.io.
- `htree add` now coalesces durable LMDB directory writes into bounded 16 MiB batches instead of committing once per small file.
- `htree push` and auto-push now pre-filter existing blobs with `POST /upload/check` and upload in bounded binary batches (`POST /upload/batch-binary`), falling back cleanly to single `PUT /upload` on plain Blossom servers without sending wasted batch bodies.
- `htree get`, `htree load`, `htree cat`, and `htree pin` now fetch in parallel (`concurrency = 16`), use `POST /blob/batch` for small/medium blobs, batch LMDB cache writes, retry transient 408/429/5xx/transport errors, hedge downloads across configured read servers (150 ms hedge delay), and return an explicit error instead of silently succeeding when a child chunk cannot be fetched.
- `HashTree::get_stream` (`hashtree-core 0.3.3`) prefetches bounded upcoming chunks in order (up to 8 chunks / 8 MiB), and `BlossomStore` (`hashtree-blossom 0.3.1`) caps its in-memory LRU blob cache (64 MiB default) and propagates read errors instead of turning timeouts into misses.
- `git-remote-htree` fixes 5 s and 10 s progress-reporter stall bugs in `clone`/`fetch`, batches multi-ref pushes (`git push --tags` / `--all`) into a single root build/upload/publish (fixing ancestor-branch validation failures), batches Blossom reads (`POST /blob/batch`) and LMDB commits with automatic plain-Blossom fallback, avoids wasted batch upload bodies on plain Blossom servers, reuses a single process-wide Tokio runtime and shared HTTP/Blossom clients, caches clean unobserved roots within `list for-push` → `push`, pipelines `git cat-file`, compresses objects in parallel, and reuses unchanged `.git/index` subtrees on incremental pushes.

### Security

- **Nostr verification & relay handling:** Verify event IDs and Schnorr signatures across raw WebSocket relay queries (`hashtree-resolver`, `hashtree-nostr`, `git-remote-htree`, `@hashtree/nostr`, `@hashtree/worker`), signed event snapshots, root event parsing, and upstream relay proxy forwarding/caching; verify queried event IDs match the requested ID; harden the embedded WASM verifier against empty-ID bypass and out-of-bounds length checks.
- **HTTP daemon, auth & origin boundaries:** Enforce constant-time Basic auth comparisons; require write authentication for local `POST /api/nostr/events` and trusted-author checks for `/api/socialgraph/snapshot`; restrict `*.iris.localhost` virtual host resolution to loopback requests; check `Sec-Fetch-Site` on loopback-only mutation routes and strip `Access-Control-Allow-Origin: *` from private API routes; remove `unsafe-inline` from directory listing CSP, add `X-Content-Type-Options: nosniff`, and sanitize `Content-Disposition` filenames; require strict 64-hex hashes and bounded sizes across `/blob/batch`, `/upload/*`, WebSocket frames, and Blossom fetches; validate archive/tree entry names against path traversal in `htree get`, `hashtree-nostr` snapshot permalinks, and `@hashtree/git`.
- **Paid retrieval & peer credit:** Isolate HTTP bearer accounts in a dedicated ledger separate from FIPS peer accounts and scope authenticated-peer explicit subaccounts per peer identity so one peer or unauthenticated caller cannot spend another peer's balance; bound wire frame reads and lazy buffer allocation; reject negative/overflowing balances, enforce `max_loss_msat` on balance resyncs, validate Cashu token prefixes/mints/limits, and reject malformed non-canonical CBOR/JSON tokens; require `0600`/`0700` permissions on newly written keys, auth cookies, and account files.
- **Storage, FUSE, P2P & parsers:** Verify SHA-256 hashes on S3/Blossom/peer reads and `@hashtree/core` `verifyTree`; cap `HashTree` declared size arithmetic, `StreamReader` range bounds, `ZlibDecoder` decompression sizes, MessagePack decode collection/depth limits, and `@hashtree/index` acronym expansion (eliminating quadratic ReDoS); validate LMDB external pack filenames and file-length bounds; add in-process `RwLock` protection for `EnvFlags::NO_LOCK` handles; bound FUSE reads/writes and BitTorrent path/size inputs; cap per-peer FIPS TCP connections and frame allocations; sanitize `tauri-plugin-hashtree-updater` and `hashtree-updater` download URLs, filenames, redirects, and release manifest fields; redact S3 credentials from `Debug` output and tree decryption keys from `hashtree-nostr` error logs.
- **Release & packaging scripts:** Pin Homebrew tap and bootstrap installer templates to verified HTTPS downloads, verify SHA-256 digests before extraction, and quote shell/GitHub Actions workflow variables safely.

### Fixed

- Gate Unix-socket Core Lightning cashout CLI handlers behind `#[cfg(unix)]` so Windows builds compile cleanly.
- Restore catch-up resume stderr logging, update the 4-worker capacity-probe test, and restore the `archive-io-diagnostics` feature gate on the heavy `append_io` benchmark tests.
- Cap `HttpPaidTransport` idle connection pooling below the server's HTTP/1 header read timeout to prevent stale keep-alive write errors, and bump modified workspace crates so `cargo package --locked` and crates.io publication succeed without registry collisions.

## 0.5.2 - 2026-11-21

- `htree storage stats` now calculates quota utilization from writable bytes, including unindexed data. It reports `N/A` when the limit is zero.
- `GET /api/stats` now includes `quota_used_bytes` and `quota_limit_bytes` alongside the existing inventory totals.
- Verify the Windows release build against the updated Windows Server 2022 runner image.

## 0.5.1 - 2026-11-18

- Serve verified upstream downloads when the local blob cache is full, and respect configured cache-write admission.
- Use hashtree-fips-transport 0.5.2 for the same peer selection in packaged and workspace builds.
- Refresh the Windows release compiler and SDK inventory.

## 0.5.0 - 2026-11-18

- Pool migrations tolerate transient file descriptor reuse during the systemd writer check.
- The packaged Git helper uses hashtree-core 0.3.2 to open link-visible trees.
- Retains the public peer feed and Negentropy provider from the 0.4.6 CLI crate.
- Applications that use the CLI’s public blob router types should update to hashtree-network 0.4.

### Security

- Routes meant for local callers no longer trust a loopback peer address
  alone. A request counts as local only when it comes from loopback and
  carries no forwarding marker (`Forwarded`, `Via`, `X-Real-IP`, any
  `X-Forwarded-*`, or the `CF-*` connection headers). A reverse proxy on the
  same host also connects from loopback, so before this change
  `/api/socialgraph/snapshot` (unless made public) and
  `POST /api/nostr/events` were reachable through such a proxy, and the
  `X-Source` diagnostic header was returned to proxied clients. `/api/status`
  now shares the same check. The boundary holds only if the proxy in front of
  the daemon sends one of these headers, so check that yours does: some
  proxies add `X-Forwarded-For` only when configured to.
- The relay proxy forwards and caches an upstream relay's event only when it
  matches a filter of the subscription and its signature verifies.

### Fixed

- On Linux, a second process linked against a different C library than the
  process holding a store no longer hangs. The release binaries are statically
  linked against musl; a reader built against glibc that opened the same LMDB
  environments blocked forever in its first read transaction, on x86_64, and
  overwrote a word of the holder's lock while it waited. Such a process is now
  refused when it opens the environment (`MDB_VERSION_MISMATCH`), and a stock
  glibc LMDB reader gets `EINVAL` from transaction begin. Sharing a store still
  requires both processes to use the same C library: build external readers for
  the musl target when the store is held by a release binary, or run a glibc
  build of `htree` next to glibc readers.
- Upstream relay connections race IPv6 and IPv4 through the WebSocket
  handshake: the other address family starts after 250 ms, each address gets
  4 s and the whole connection 8 s. A host with one broken address family no
  longer delays or loses relay subscriptions. The relay hostname is still used
  for TLS verification and SNI.

### Added

- Add the `hashtree-paid-retrieval` crate: a provider that serves
  blobs against prepaid Cashu balances, the matching opaque `BlobRoute`, and a
  wallet interface with a spending limit. The blob wire is unchanged. See
  `docs/paid-retrieval.md`.
- `hashtree-paid-retrieval`: carry the exchange between FIPS nodes as its own
  service (`fips` feature, `hashtree.paid-blob/1`, port 39020), and keep the
  provider's accounts, credited payments and tokens in a file ledger that is
  written before `paid` is sent and restored on start.
- `hashtree-network`: a cost tier in `BlobRouter`. A route registered with
  `BlobRouteEntry::paid` is asked only after every free route of the search
  has finished without data, one paid route at a time and never as a hedge;
  `get_request_within_cost` holds a search to free routes and
  `get_request_at_cost` searches one tier on its own. `BlobRouteEntry`
  has a new public field `cost`, so code that builds it as a struct literal
  must use `BlobRouteEntry::new` or `::paid`.
- The daemon can sell and buy blobs, off by default. `[paid_retrieval.provider]`
  (tariff, mints, minimum top-up, grace, ledger directory, `paying_only`)
  serves the local store over the paid FIPS service with its ledger on disk;
  `[paid_retrieval.client]` (providers, price cap, mints, top-up, prepaid,
  loss and fee caps, total spending limit) registers one paid route per
  provider in a router of its own. Nothing paid starts without
  `[paid_retrieval]`; a section that is present takes defaults for what it
  leaves out: a price of 1 msat per 10 KiB (at least 10 msat), a price cap of
  five times that, a 10 sat top-up, 21 sat held per provider, 10 sat of loss
  before a block, a lifetime spending limit of 1000 sat that the daemon never
  resets, no grace, and the mints of the daemon's own Cashu wallet
  (`[cashu] accepted_mints`); with no mint at all the daemon refuses to start.
  Money is spent only after the store, the free routes and the Blossom
  servers have all finished without the blob (a failing free source falls
  through to buying, as in the router), only for reads through a loopback
  HTTP listener unless `pay_for_remote_reads` is set, and never for a peer's
  request. `htree status` shows balances, sats paid, declined reads,
  unresolved tokens, blocks and the spending limit. See
  `docs/paid-retrieval.md`, "Configuration", for the reasons.
- `htree paid status`, `htree paid clear-block <provider>` and
  `htree paid settle`: show the paid accounts (from the files when the daemon
  is not running), pay a blocked provider again by writing off its recorded
  loss, and resend unacknowledged payments and unresolved tokens. The daemon
  holds a lock on the accounts; the commands refuse while it runs.
- Paid retrieval without FIPS: a provider with `http = true` sells only
  through its HTTP listener, and a client buys from providers named by `url`,
  when `server.enable_fips` is off.
- Paid retrieval over HTTP. With `http = true` in `[paid_retrieval.provider]`
  the daemon serves the exchange at `POST /paid-blob` (one encoded request,
  at most 64 KiB, answered by `200` with one encoded reply, `no-store`), and a
  provider of `[paid_retrieval.client]` may be named by `url`, the base URL of
  its gateway, instead of `npub`. Off by default. A provider may name a key
  that tokens should be locked to (`lock`, unset by default).
  `hashtree-cli` now depends on `hashtree-paid-retrieval`, which is published
  with it.

## 0.4.6 - 2026-11-11

Includes `git-remote-htree` 0.4.3.

- Ordinary first pushes now work when more than eight public event indexes are observed. The Git helper checks each distinct index with up to eight concurrent reads and can find an existing repository beyond the first eight announcements. An unreadable source still makes an otherwise empty lookup inconclusive.

## 0.4.5 - 2026-11-11

Includes `git-remote-htree` 0.4.2.

### Added

- Find public trees and Git repositories by name through your social graph:
  `htree search <name>` lists matches, and `htree clone <name>` and
  `htree get <name>` ask you to choose a publisher before fetching. Names
  resolve through signed profiles, follow lists, public mutes and public tree
  announcements, up to two follow hops from your identity. Profile names are
  not unique, so nothing is downloaded without an explicit publisher choice;
  without a terminal the commands print explicit `npub` URLs and exit.

### Performance

- Relay query diagnostics no longer read `/proc/self/smaps_rollup` before and
  after every query. The value was unused, and the read walks every mapping of
  the process, which is slow on a daemon with a large memory-mapped store.

### Security

- `htree start` prints the web UI login link, which carries the credential,
  only when its output is a terminal. Under a service manager or when
  redirected to a file it prints the address and the path of the credential
  file instead, so the credential no longer lands in captured logs.

### Compatibility

- `htree add --legacy-keys` and `htree release publish --legacy-keys` write
  32-byte CHK keys instead of the default suite-prefixed 33-byte keys. A
  reader built before suite-prefixed keys existed cannot open the default
  form: a gateway still running one returns ciphertext for every path of such
  a tree. The ciphertext is the same either way; only the key encoding
  differs. The release and Homebrew tap scripts now publish with this option
  so install URLs keep working through such a gateway.

### Fixed

- The post-publish install check reads the Homebrew tap from `rust/README.md`,
  where the instructions are, instead of the repository root README.

## 0.4.4 - 2026-11-10

No changes to the tools themselves; this release repairs the release path so
binaries can be published again.

- macOS release binaries are built on macOS 15 with Xcode 16.4. The macOS 14
  build image the release workflow pinned was retired by its host.
- The release receipt check accepts the Hashtree source that the pinned
  integration lab certifies, and the hosted Rust release gate installs
  `rustfmt`.

## 0.4.3 - 2026-11-10

### Performance

- `git-remote-htree` writes a repo tree to the local store in batches instead
  of one transaction per blob, and no longer copies every imported object
  while building it.
- Encrypted file responses decrypt each chunk once. The CID range stream keeps
  the current decrypted chunk and slices response pieces from it, instead of
  re-reading the root and decrypting the whole chunk for every 256 KiB piece.
- CID range streaming and the logical-file route run their store reads on the
  bounded blocking pool rather than on async workers.
- `htree add` on a directory hashes and encrypts files of 32 KiB and larger on
  up to four threads and builds directory nodes in time linear in the
  directory count.
- Whole-file reads assemble into one buffer, and `put_stream` no longer
  allocates a chunk-size scratch buffer per file.
- Synchronous S3 calls share one runtime, so the S3 client keeps its
  connections between calls.

### Fixed

- Range requests for plaintext files large enough to nest interior nodes
  returned node bytes on the logical-file route; chunk metadata now lists the
  data chunks.
- `htree add --only-hash` on an empty directory returns an empty root.

### Changed

- `git-remote-htree`: remove the unused `GitStorage::hashtree` accessor.
- `hashtree-core`: add `HashTree::read_file_chunk_at`. `TreeBuilder`,
  `StreamBuilder` and `TreeReader` are deprecated in favour of `HashTree`.
- `hashtree-cli`: add `UploadOptions`, `HashtreeStore::upload_file_with` and
  `upload_dir_with`. The `upload_*_with_chunk_size*` variants are deprecated.

## 0.2.157 - 2026-10-22

- Add optional BitTorrent v1, v2 and hybrid import, range reads, magnets and
  immutable snapshot seeding through the `bittorrent` CLI build feature.
- Keep BitTorrent out of default builds and daemon startup. Encrypted snapshot
  export requires explicit `--allow-plaintext` permission.
- Require libtorrent-rasterbar 2.1.x only when the optional feature is enabled.

## hashtree-bittorrent 0.1.0 - 2026-10-22

- Publish the reusable adapter with no default features. Enable `libtorrent`
  for torrent metadata, verified range downloads, imports, snapshot seeding and
  explicitly mapped blob routes.
- Bound downloaded piece storage, preserve timeout/cancellation errors and
  require consent before serving decrypted hashtree content.

## 0.2.153 - 2026-10-17

### Security

- Update Negentropy to 0.5.2 to reject malformed reconciliation ID counts before
  allocating memory (GHSA-jcg8-qg98-373g / RUSTSEC-2026-0365).
- Require the published indexing preparation API from hashtree-nostr 0.2.90.

## hashtree-nostr 0.2.90 - 2026-10-17

- Require Negentropy 0.5.2 in consuming applications to prevent unbounded
  allocation from malformed reconciliation messages.
- Export ordered append preparation so CLI checkpoint positions match durable
  batches across interrupted imports.

## Unreleased

## hashtree-fips-transport 0.4.28 - 2026-10-08

- Require FIPS core 0.4.95, TCP core 0.2.5, and TCP endpoint 0.2.30 to bound idle
  control work and retransmission attempts while preserving packet and loss accounting.
- Preserve blob protocol behavior and transport defaults.
- Align the workspace with nostr-pubsub-fips 0.5.22 and the same FIPS core.

## hashtree-fips-transport 0.4.27 - 2026-10-08

- Require TCP/FIPS 0.2.4 to avoid false fast retransmission on receiver window
  updates and to reset stale duplicate acknowledgment counts. Keep FIPS core
  0.4.94, TCP endpoint 0.2.29, and blob protocol behavior unchanged.
- Align the workspace with nostr-pubsub-fips 0.5.21 for the same TCP fix.

## hashtree-fs 0.2.83 - 2026-10-07

- Prevent concurrent filesystem stores from colliding on a blob's temporary
  file. Each writer exclusively creates its own temporary file before
  atomically replacing the complete blob.
- Keep failure cleanup limited to the writer's own temporary file, preserving
  completed blobs and other writers' temporary files.

## hashtree-core 0.2.91 - 2026-10-06

- Enable automatic ARM SHA-256 and AES-GCM acceleration through updated
  RustCrypto dependencies, retaining portable software fallbacks and identical
  CHK keys, ciphertext and content addresses. A matched local ARM benchmark
  improved durable encrypted imports by 4.77x; network and cold-storage gains
  are not inferred. See `docs/EXPERIMENTS.md` for the measured conditions.
- Preserve blob link types while streaming files and expose bounded buffered
  store flush hints without weakening explicit final flushes.
- Require Rust 1.85 or newer.

## hashtree-updater 0.2.88 - 2026-10-04

- Report update checks as inconclusive when shared pubsub delivery closes early
  or lags, while retaining authenticated roots as rollback watermarks.
- Require nostr-pubsub 0.1.16 for delivery status and retain compatibility with
  published Hashtree core 0.2.89.

## hashtree-fips-transport 0.4.26 - 2026-10-04

- Require FIPS core 0.4.94 and TCP endpoint 0.2.29 for bounded concurrent
  discovery. Keep blob protocol behavior and transport defaults unchanged.
- Align the workspace with nostr-pubsub-fips 0.5.18.

## 0.2.152 - 2026-10-06

- Accelerate ARM encrypted imports and reads with Hashtree core 0.2.91 while
  preserving stored data compatibility and portable software fallbacks. The
  matched local durable import benchmark improved by 4.77x; see the core entry
  and `docs/EXPERIMENTS.md` for conditions and limits.
- Coalesce buffered append payloads with index writes while preserving the final
  flush and checkpoint sync. A signed seven-commit fixture now uses seven write
  batches instead of fourteen. Matched Linux tests reduced physical writes by
  5–21% and improved warm append times; cold latency remains inconclusive under
  shared storage load. See the payload coalescing entry in `docs/EXPERIMENTS.md`.

- Add per-environment physical write admission for LMDB catch-up, preserving
  the last committed checkpoint and retained history when capacity is refused.
- Publish the matching vendor cohort: hashtree-lmdb-master-sys
  0.2.6-hashtree.2, hashtree-heed 0.20.5-hashtree.2, and
  hashtree-nostr-social-graph-heed 0.1.3-hashtree.3. Require the same Heed
  version from hashtree-lmdb 0.2.89 and the CLI.

- Fail B-tree mutations when existing nodes or values are unavailable, instead
  of replacing them with incomplete content, using hashtree-index 0.2.85.
- Repair one verified missing event-ID entry without advancing the retained
  catch-up checkpoint or publishing a new root.
- Overlap two bounded author fetches while preserving ordered durable writes.
- Add opt-in best-effort catch-up with per-source failure tracking and immutable
  coverage receipts; strict catch-up remains the default.
- Discover other local Hashtree providers through the shared FIPS service
  advertisements, including when an anchor does not serve blocks itself.
- Preserve blob link types while streaming files with Hashtree core 0.2.91.
- Retain signed release heads in a bounded Hashtree event index across daemon
  restarts, and replay retained heads through the application-owned Nostr
  Pubsub provider when they leave the in-memory event cache.
- Preserve the committed index on failed writes and keep its writer lease
  until replay workers and owned cache reads finish during daemon shutdown.
- Publish the event-index helpers in hashtree-nostr 0.2.89 and checkpoint
  support in hashtree-nostr-pubsub 0.2.86; require both from the CLI.
- Update hashtree-fips-transport to 0.4.26 with nvpn-fips-core 0.4.94 and
  nvpn-fips-tcp-endpoint 0.2.29, and require nostr-pubsub-fips 0.5.20.
  Query deadlines are unchanged.
- Preserve in-flight pubsub responses when a physical connection becomes an
  advertised service and when an inbound session is promoted to outgoing.
- Prevent raw LMDB writes from evicting stored blocks when no cache-size
  limit is configured, using hashtree-lmdb 0.2.89.
- Include git-remote-htree 0.2.90 with the same LMDB fix and require it
  from this CLI.
- Require this CLI from hashtree-embedded 0.2.93.

## 0.2.151 - 2026-10-01

- Publish Hashtree core 0.2.90 with canonical metadata encoding and loaded-CID
  tree decoding required by pin verification.
- Use application-owned Nostr Pubsub providers for signed update discovery in
  updater 0.2.87, retaining authenticated rollback watermarks between checks.
- Share authenticated root parsing and release event construction in resolver
  0.2.86. Publish FIPS release announcements through the running local daemon.
- Update the Rust FIPS transport to 0.4.21 with FIPS core 0.4.89 and TCP
  endpoint 0.2.22. Use Nostr Pubsub's matching FIPS adapter 0.5.12.
- Use relay adapter 0.1.13 for bounded catch-up of retained Nostr events after
  live notification gaps.

## 0.2.150 - 2026-09-11

### Fixed

- Initialize the embedded social graph on Android toolchains whose standard
  library does not support file locking. Use native shared/exclusive file locks
  for profile transactions, retaining contention deadlines and explicit guard
  release; errors still prevent an unlocked transaction.
- Require this CLI fix from `hashtree-embedded` 0.2.92.

### Tests

- Keep a duplicated file descriptor open after dropping the real transaction
  guard, and require a new writer to acquire the released OS lock. Existing
  process-contention, graph-startup, durable-reopen and deadline tests remain.

## 0.2.149 - 2026-09-10

### Fixed

- Make `get` use configured active Nostr relays and keep mutable-root
  subscriptions open after an empty EOSE. Observe signed roots for a bounded
  ten-second window and select the newest valid root for the exact author and
  tree, including deterministic event-ID ordering for equal timestamps.
- Report a timeout when that mutable-root window stays quiet. Immutable CID
  reads remain immediate and work with Nostr disabled.
- Preserve existing Homebrew tap history when publishing updates, and remove
  transient fetch metadata from the published repository snapshot.

### Tests

- Exercise the actual CLI with delayed relay responses, invalid and unrelated
  signed roots, timeout cleanup, and immutable reads. Reuse one resolver for
  repeated roots and require its subscriptions to be removed after each call.

## 0.2.148 - 2026-09-10

### Changed

- Limit repeated pubsub service connection attempts to one every three seconds
  while keeping initial attempts and established connections immediate. Retain
  queued-event recovery, fresh trust decisions, and existing state limits.
- Adopt FIPS 0.4.81 and the matching TCP and pubsub adapters to size crypto work
  buffers for active batches and avoid copied peer-identity metadata keys.
- Require the corrected CLI from the Cashu helper and embedded runtime packages,
  and require the matching embedded runtime from the C ABI package.

### Recovery

- Reuse bounded coordinate discovery when cached peer coordinates are cleared,
  so retained sessions can rekey after verified coordinates return.
- Query deadlines are unchanged. A one-shot query with a deadline shorter than
  the service retry interval can finish before a recovering service reconnects;
  retained subscriptions continue recovering. Hashtree's default FIPS query
  timeout remains 5,500 ms.

## 0.2.147 - 2026-09-10

### Changed

- Use local connection observations in the daemon's FIPS pubsub peer policy.
  Optional `nostr.fips_trusted_raters` accepts npub or hex identities for signed
  machine ratings, defaults to empty, and does not infer trust from follows.
  The shared client owns bounded rating exchange and its shutdown lifecycle.
- Adopt FIPS 0.4.79 to stop session measurement reports from sustaining more
  reports after traffic settles, while retaining connection metrics and recovery.
- Require a passing resource measurement from the exact Hashtree release
  candidate before publishing, including idle CPU and wire-traffic budgets
  measured across the 60-second maintenance interval.

### Fixed

- Stop and join mesh client and event bridge tasks during daemon shutdown, even
  when an embedded caller or upgraded WebSocket retains the shared provider.

### Tests

- Retain an embedded controller, live WebSocket, and subscription across repeated
  shutdown; verify subscription closure, rejected new work, and stopped mesh ticks.
- Exercise configured raters through the daemon startup path, reject invalid
  identities, and retain root/event delivery through an uninterested transit peer.

## 0.2.146 - 2026-09-09

### Fixed

- Allow explicitly configured Nostr service identities to exchange events
  through FIPS routers that do not run pubsub. Configure `nostr.fips_pubsub_peers`;
  social follows and physical transit connections do not imply service support.
- Recover coalesced mesh reads when the shared upstream request is cancelled,
  retaining each waiting reader's deadline.
- Prefer cached daemon blobs while preserving remote hedges for slow stores.
  Repeated reads in the three-node FIPS regression use half the blob-protocol
  bytes by serving from the intermediate cache.
- Require FIPS 0.4.78 and TCP/FIPS 0.2.2 so retained routes and bursts of small
  writes recover after transit outages, while rejecting future-dated peer ratings.
- Restore evicted pubsub payloads on explicit retries and isolate malformed
  peer streams without discarding healthy peers' frames.
- Expose FIPS peer byte and packet counters in daemon status for mesh monitoring.

### Tests

- Cover hop-budget exhaustion, cyclic paths, invalid providers, intermediate
  caches after provider departure, and cancellation recovery across mesh readers.

## 0.2.145 - 2026-09-08

### Security

- Remove expired cache entries before dropping their keys, so a custom key's
  panicking destructor cannot leave the public timed cache's LRU links invalid.
- Initialize the complete libfuse3 callback table before creating a mount
  session. The corrected compatible carrier preserves checked timestamp
  handling and is required by the published optional FUSE packages.
- Require the corrected CLI in the Cashu helper and embedded runtime packages.

### Fixed

- Include the bounded FIPS provider retry fairness and incomplete-search
  reporting prepared for 0.2.144. Untried providers remain eligible on later
  reads of the same retained hash.

## 0.2.144 - 2026-09-08 (superseded before CLI publication)

### Fixed

- Retry different FIPS blob providers for each requested hash, so a holder
  beyond the first bounded provider group can be reached on later reads.
- Report incomplete provider searches separately from confirmed misses when
  candidates remain outside the current attempt window.
- Require the corrected adapter in the CLI, Cashu helper, embedded runtime and
  embedded C ABI packages, including consumers with older dependency locks.

## 0.2.143 - 2026-09-08

### Security

- Update Nostr event validation and encrypted payload parsing dependencies,
  including protection against forged relay events and resource exhaustion.
- Require patched Nostr versions in published Cargo manifests so existing
  consumer lockfiles cannot retain vulnerable SDK dependencies.
- Update the HTTP/2 stack to bound queued empty DATA frames and remove the
  deprecated HTTP/TLS dependency stack from optional S3 support.
- Rebuild the CLI, Cashu helper and Git remote helper with the patched lockfile.

## 0.2.142 - 2026-09-07

### Security

- Reject multipart upload filenames containing paths before creating files,
  preventing upload callers from overwriting files outside the staging directory.
- Use exclusive temporary files for updater downloads and binary/AppImage
  installation, preventing precreated symlinks from redirecting writes.
- Isolate macOS app staging and backups, reject symlink app bundles, and quote
  paths safely in elevated install commands. Preserve the original app if a
  failed installation cannot roll back automatically.
- Publish these installer fixes as `hashtree-updater` 0.2.83 and update the
  CLI and Tauri updater plugin dependencies.

## 0.2.141 - 2026-09-06

### Fixed

- Start the Windows CLI with real operating-system file locks for social-graph
  transactions. Shared readers and exclusive writers retain cross-process
  exclusion, and locks are released when their owner closes or exits.
- Persist Windows profile metadata with write-through renames and durable
  removal of transaction markers, avoiding unsupported directory flushing.
- Avoid startup stack overflows by deferring large command groups and running
  only the selected command's async work. Commands, options and protocol remain
  unchanged.

### Changed

- Exercise profile-lock contention and actual CLI startup in ordinary Windows
  CI, sharing the startup check with packaged release verification.
- Add a bounded startup regression that also runs with a 1 MiB stack on Unix.
- Includes the complete Git uploads and error reporting fixes from 0.2.140.
  See the [full changelog](https://github.com/mmalmi/hashtree/blob/v0.2.141/rust/CHANGELOG.md).

## 0.2.140 - 2026-09-06

### Fixed

- Upload every chunk of Git objects split by the 64 KiB Git storage writer.
  The uploader previously used the generic 2 MiB chunk limit to identify
  leaves, which could leave child chunks unavailable to fresh clones.
- Preserve raw file bytes that resemble encoded tree nodes during CLI uploads,
  while still validating structural nodes and traversing shared chunks.
- Report failed blob uploads as command failures instead of successful pushes.
- Publish the Git upload fix as `git-remote-htree` 0.2.88 and update the CLI's
  exact dependency. Storage remains on the verified `hashtree-lmdb` 0.2.88.

### Changed

- Cover chunked loose Git objects through the production storage and upload
  paths in regression tests.
- Includes the Windows fixes from 0.2.139 and protocol-compatible cleanup and
  migration improvements from 0.2.138. See the
  [full changelog](https://github.com/mmalmi/hashtree/blob/v0.2.140/rust/CHANGELOG.md).

## 0.2.139 - 2026-09-06

### Fixed

- Restore Windows builds of the LMDB-backed store, CLI, and Git helper by
  excluding Unix-only pinned-directory and terminal-publication operations.
- Publish synchronized external blobs and packs with a Windows write-through
  move, avoiding unsupported directory flushing.
- Prevent Windows read-only storage crashes after another process grows the
  catalog. Readers report `MapResized` and can be reopened safely.
- Publish the storage fix as `hashtree-lmdb` 0.2.88 and update the exact storage
  dependency in `git-remote-htree` 0.2.87 and the CLI.

### Changed

- Run Windows storage tests and compile the release CLI, Cashu helper, and Git
  helper in ordinary CI, so platform errors are caught before release tagging.
- Synchronize the background-worker test with completed work and verify the
  committed location, removing its setup race and short timing assumption.
- Includes the protocol-compatible cleanup, migration improvements, and complete
  Git mirror recovery documented in 0.2.138 below.

## 0.2.138 - 2026-09-06

### Added

- Pool migration can import an exact root-certified target-body evidence
  manifest from an earlier source rollout that addresses the same pinned Pool.
  The parent certification is explicit in controller state, audit binding,
  receipt, and certification; evidence is streamed through a bounded
  quarantine and becomes reusable only after authenticated EOF, with
  crash-resumable promotion. Every current catalog row is still rescanned,
  while unchanged bodies avoid another multi-terabyte read. Online checkpoint
  pages may contain up to 32,768 entries under a hard 4 MiB read bound;
  stopped-final pages remain fixed at 4,096.
- Pool migration online authority v6 now reconciles an exact source key
  directly with the target Pool's `Stored` size, avoiding legacy source-value
  reads when the target already has the content address. Missing and pending
  targets still require a source payload read and SHA-256 verification, every
  target body remains independently audited, and source-terminal v4 proves
  the complete frozen source key sequence without rereading source sizes or
  storage locations. Raw-key cursors pass a null data pointer to LMDB so key
  evidence does not fault overflow-value pages, and metadata-only rows cannot
  satisfy source membership. Frozen-source replay tolerates stale online
  evidence for keys deleted before the source fence while still requiring
  every frozen raw key and its Pool-derived size exactly.
- PoolStore now supports a durable, non-expiring logical-delete protection
  record for online legacy retirement. All delete paths coordinate through a
  cross-process lock, while reads, writes, migration copies, and physical
  member moves remain available. Acquisition is idempotent, release requires
  both the exact lease and stored-record SHA-256, and the real CLI exposes
  status plus receipt-producing protect/release commands. Long-running audits
  can hold that exact record against release without blocking ordinary writes.
- The daemon can temporarily serve exact-hash misses from one independently
  pinned, strict read-only PoolStore while keeping its main PoolStore as the
  sole write and enumeration authority. Startup requires an explicit mode,
  canonical source path, and exact manifest digest; malformed or stale pin
  bundles fail closed. Each returned body is still verified against its
  requested SHA-256 and catalog size.
- `storage pool migrate-lmdb` now requires an invocation-bound v3 controller
  request. Before opening either the source LMDB or target PoolStore, it
  disables background updates, durably consumes a root-controlled
  `attempts-v3/NONCE` with an O_EXCL start claim, waits for the exact request,
  and verifies the boot ID, systemd system-manager invocation/cgroup,
  MainPID plus `/proc` starttime, root-owned executable, direct ExecStart,
  sanitized root-owned environment file, exact argv, controller/source/Pool
  evidence, complete LMDB and external-directory inode identities, exact Pool
  manifest, cursor parent/value, and non-overlapping authority roots. It then
  publishes a fully written unnamed file O_EXCL as `launch-ack.json`, fsyncs
  the file and directory, and revalidates every identity before opening data.
  Online passes are bounded and never terminal; a stopped-write final pass
  requires a fresh absent cursor, strict source-and-target writer fences, and
  a full rescan. A held cursor-parent lease and per-publication cursor CAS
  serialize attempts and make `complete` terminal. `complete` is withheld
  until the source `blobs`/`metadata` scan authority is proven complete and an
  exhaustive authority-pinned Pool audit verifies that every target catalog
  entry is stored, every body matches its hash and declared size, all member
  indexes/counts agree, and no active move or addressable orphan remains.
- Added an exact, idempotent, offline-only stale-`Pending` Pool cleanup
  primitive for controller-audited physically absent hashes. It rejects pins,
  live bodies, move ownership, partial batches, and changed catalog/index
  state, and requires every Pool writer and open handle to remain fenced
  across audit and commit.
- The security-hardened heed and LMDB C changes used by `hashtree-lmdb` are
  packaged as the publishable `hashtree-heed` and
  `hashtree-lmdb-master-sys` crates. The social graph adapter is likewise
  packaged as `hashtree-nostr-social-graph-heed`, so the CLI, blob store, and
  social graph share one heed package and one unprefixed native LMDB archive.
  The hardened blob-store dependency is released as `hashtree-lmdb` 0.2.87
  rather than reusing the already-published 0.2.86 manifest. The crate release
  also releases `git-remote-htree` 0.2.86 with an exact 0.2.87 blob-store
  dependency rather than reusing its already-published 0.2.85 manifest. The
  crate release plan publishes those exact versions before their consumers,
  and a Linux packaged-downstream link gate rejects any second LMDB package
  before release.
- `nostr-index repair-bulk-projection-profiles` now rebuilds a complete v2
  profile root pair from an exactly pinned retained spool and rank authority.
  It verifies every retained profile signature, exhaustively reconciles all
  nine pinned event roots with the spool from the exact read-only PoolStore,
  audits unpublished profile roots exhaustively, force-syncs their blocks,
  and publishes the pair through a durable compare-and-swap protocol with
  crash-safe, idempotent intent, receipt, and completion records. An immutable
  retention lease and root-snapshot transaction protect every encrypted
  event/profile DAG from all local deletion paths across process death;
  incomplete intents fence ordinary event, graph, and profile writers before
  mutation; and profile-root Blossom/relay publication now drains safely in a
  dedicated lane without blocking local ingestion.
- `nostr-index repair-bulk-projection-event-blobs` now exhaustively walks all
  nine v2 event roots against the retained signed spool, records every missing
  immutable event body in a crash-safe intent, verifies signatures and
  precomputes exact CIDs before writing, and restores only intended body blocks
  through an fd-pinned Pool manifest/member authority while holding the
  existing retention and profile-root transactions. Missing and interrupted
  `Pending` writes resume in bounded force-synced batches without changing
  index roots; both new and already-published receipts require exact physical
  readback, a committed catalog, and a fresh full root/spool audit.
- `nostr-index build-bulk-tranche` now advances a sealed v3 bulk projection
  from its exact Freeze boundary through crash-resumable index construction to
  Candidate. It reattests the frozen stage, spool, profile-distance, and rank
  authority; CAS-persists each of the nine canonical index roots; validates
  the reachable event and profile trees; and installs the canonical manifest
  only after the complete build passes.
- `nostr-index audit-bulk-projection --v3-candidate` now derives the stage,
  policy, complete author count, B-tree order, profile-distance seal, and rank
  evidence exclusively from the sealed Candidate state. Audit format 4
  independently reattests the sealed segment chain before and after the
  exhaustive audit, verifies every staged event CID and Schnorr signature from
  PoolStore, and byte-compares the resulting retained records and replaceable
  slots with the spool before proving spool-to-Candidate index parity. Raw v2
  authority overrides and recovery-tranche mode are rejected for this path.

### Changed

- Release `hashtree-fips-transport` 0.4.13 with `nvpn-fips-core` 0.4.74,
  `nvpn-fips-tcp` 0.2.1, and `nvpn-fips-tcp-endpoint` 0.2.10; advance the
  workspace to `nostr-pubsub-fips` 0.4.17. These updates improve connection
  startup and delivery through reconnects and key rotation without changing
  the protocol or the existing Rust dependency aliases. The adapter retains
  its `hashtree-core` 0.2.86 registry floor.

### Fixed

- Add opt-in local Git mirror rebuilding that preserves every retained ref and
  `HEAD`, verifies their full object history, and replaces unavailable inherited
  packs with a complete loose-object tree before checking the full upload.
  Preserve direct refs such as `refs/stash` when reading and writing mirrors;
  reject empty remote ref files instead of silently dropping them.
- Fetch from available loose Git objects when an advertised pack is unavailable,
  requiring complete, valid history for every requested ref before succeeding.
- Recover unavailable Git mirror objects from local loose or packed history
  after verifying their object IDs. Missing or corrupt local data still fails;
  multiline diagnostics no longer corrupt Git remote-helper responses.
- Raise the default Pool catalog virtual map from 16 GiB to 64 GiB, align
  reopened maps to the host page size, and report the active map size in
  `storage pool status`.
- Scan migration source keys concurrently from one LMDB snapshot with bounded
  buffers and ordered, resumable output. Concurrent scanners also share the
  macOS LMDB transaction-acquisition gate.
- Keep GitHub releases in draft until the canonical installer, release
  manifest, and platform archives are uploaded successfully, so immutable
  release publication cannot freeze an incomplete asset set.
- Release `hashtree-resolver` 0.2.83 with the existing NIP-01 event-ordering
  correction for replacements with equal timestamps.
- Release `tauri-plugin-hashtree-updater` 0.2.49 with matching Nostr dependency
  versions so registry consumers use compatible key types.
- Let final migration workers validate root-certified source receipts without
  opening the controller’s private publication and mount journals.
- Wait for systemd to finish assigning migration worker credentials before
  capturing process identity, retaining the existing deadline and identity checks.
- Validate worker mount namespaces against the root controller’s attestation
  without requiring privileged access to PID 1, preserving exact mount identity checks.
- Resume durable event-body repairs without repeating the planning scan, while
  retaining intent validation before writes and the complete final integrity audit.
- Enable thread-independent read transactions in the standalone social-graph
  storage adapter, matching the workspace configuration.
- Treat zero traversal concurrency as serial execution and omit decryption keys
  from tree-walk errors. Collected and streamed diffs share one implementation.
- Remove unnecessary worker-pool startup from in-memory property tests without
  reducing randomized coverage.

- Online Pool migration now records source-to-target hash/size reconciliation
  separately from target-body proof. Exact-size `Stored` entries skip source
  and target payload rereads, while Missing/Pending entries still read,
  hash-check, and write source bodies. A v4 audit binding and explicit
  evidence kinds prevent older body-proof ledgers from being reused; the
  independent root target audit remains responsible for batched SHA-256 body
  verification before any terminal receipt.
- Exhaustive pinned LMDB migration scans can now opt into kernel read-ahead
  while ordinary sparse readers retain `MDB_NORDAHEAD`, avoiding one blocking
  major page fault per inline value page during multi-terabyte ordered audits.
  Online source key/metadata reconciliation stays sparse so its cursor does not
  prefetch unneeded inline payload overflow pages.
- No-write online Pool reconciliation and target-audit pages now revalidate
  their exact controlled catalog/member authority without force-syncing
  unrelated active target writers; pages that attempt writes retain the full
  durability sync.
- Root-brokered online source audits now open their exact source LMDB and
  external corpus through retained directory descriptors before validating a
  checkpoint page, keeping both directory pins alive for the reader's complete
  use. Linux pinned opens no longer receive an ordinary namespace path, and
  source-path replacement cannot redirect the audit.
- Ordinary online Pool migration checkpoints no longer require the nonempty
  runtime writer-mask set reserved for target-fenced and stopped-final passes.
  The root broker still revalidates its controller, worker, and legacy-worker
  activation fences before authorizing every online checkpoint.
- Controlled Pool opens now accept a live manifest member path only when it is
  either byte-identical to, or resolves to the same canonical directory as,
  the pinned topology path. This preserves canonical topology authority while
  allowing an existing manifest's stable symlink alias to use its fd-pinned
  runtime member.
- Unprivileged Pool migration workers now validate their user, PID, and mount
  namespace identities against the root controller's immutable host-namespace
  authority in the launch request. This preserves the exact host-namespace
  proof without requiring worker access to `/proc/1/ns/*`, which may be
  denied by production process-visibility policy.
- The Pool migration controller now gives a freshly execed systemd worker a
  bounded 250 ms window for `/proc/PID/cmdline` to stabilize after
  `/proc/PID/exe` identifies the exact pinned binary. A permanently different
  argv still fails closed before request publication.
- Pool migration workers now prove their user namespace against the owner of
  the already-verified host PID namespace through `NS_GET_USERNS`. This keeps
  the initial-user-namespace gate fail-closed on hosts where an unprivileged
  service cannot inspect `/proc/1/ns/user`, and additionally requires the
  complete initial GID map.
- Single-blob uploads now always call the writable store's verified put path.
  A public fallback read can no longer make an upload return success without
  verifying or repairing the body in the destination Pool.
- Bulk profile repair can now consume the exact canonical receipt from the
  immediately preceding event-blob repair instead of repeating its
  multi-hour nine-root parity scan. The command pins the receipt bytes,
  validates its evidence against the retained roots and B-tree authority,
  requires the fresh Pool catalog to equal the event-repair completion
  snapshot before any profile mutation. Existing profile intents and receipts
  remain byte-compatible and must carry the same parity evidence.
- Optional Nostr event-blob reads now classify an absent linked chunk as a
  missing body, allowing exact spool-authoritative repair to restore partially
  missing large events while still rejecting corrupt bytes.
- Bulk profile repair now bootstraps the root-pair transaction lock for
  otherwise valid legacy socialgraph stores created before that lock existed.
  Invalid invocations still fail before creating it, and ordinary read-only
  root snapshots remain non-creating.
- Profile-repair rank authority now reconstructs the frozen crawl allowlist in
  canonical `(follow distance, pubkey)` order instead of rank-decision JSONL
  key order. Background profile publication also owns and drains upload
  workers independently of its temporary Tokio runtime, including error exits.
- Terminal Pool validation now merge-scans each member's complete blob and
  metadata databases, requires exact key equality and valid metadata encoding,
  and binds every metadata row into the audit digest. Equal-count mismatches
  such as blob keys `A,B` with metadata keys `A,C` can no longer authorize
  `complete`.
- Systemd launch validation now rejects missing, duplicate, or malformed
  scalar/environment properties. Empty environment and stopped-writer `Job`
  properties must be explicitly present and empty. Because systemd 255
  suppresses empty `Exec*` arrays, omitted forbidden hooks are accepted only
  after exact fragment, empty-drop-in, and fresh-loaded-state validation; any
  emitted nonempty hook is rejected.
- Derived social-graph and profile projections now verify both incoming and
  stored events, then reuse the canonical stored bytes when the same event ID
  has a different valid Schnorr signature. Forced local-list reloads and
  pending projection recovery no longer fail on equivalent re-signatures,
  while invalid signatures and unsigned-field mismatches remain rejected.
- The aggregate release gate now propagates the first failing command from
  every lane explicitly, so Bash conditional-call semantics cannot turn a
  failed Rust, FIPS, static, or TypeScript check into a false-green release.
- V3 Candidate construction now has generated crash-boundary coverage at both
  index-root force-sync/state-CAS and manifest force-sync/Candidate-CAS. Each
  interrupted build resumes to byte-identical state, index roots, and manifest
  root compared with an uninterrupted build.
- Strict Pool audit-serving now leaves social-graph, spambox, historical Nostr
  index, and Bluetooth-log writers unopened. Production `htree start` and
  embedded daemons resolve external roots through the configured pubsub router
  and a memory-only relay projection while preserving every durable data file.

## 0.2.137 - 2026-07-23

### Fixed

- Durable allowlist indexers can now use `--max-authors-per-run` to stop a
  native process after an exact number of checkpointed authors without
  publishing an incomplete final report. Supervising software can reopen all
  LMDB mappings and resume from the preserved cursor, bounding lifetime memory
  and page-table accumulation in long profile crawls.

## 0.2.136 - 2026-07-23

### Fixed

- Long-running `storage pool migrate-lmdb` passes now close and reopen their
  source and target LMDB mappings every 256 batches by default. This releases
  accumulated page tables before bounded-memory systemd services can stall in
  memory-high reclaim; migration-only pool sessions also disable background
  temperature balancing. `--reopen-batches` can tune the remap interval.

## 0.2.135 - 2026-07-23

### Fixed

- `storage pool migrate-lmdb` now splits each durable cursor page into
  byte-bounded writes, defaults to a 64 MiB payload buffer, and disables LMDB
  read-ahead for its sparse source reader. Migration memory no longer scales
  with 256 arbitrarily large blobs.
- Catch-up migration passes consult the pool catalog before loading payloads,
  skipping committed hashes while retrying interrupted pending locations.
  Re-running a completed migration now scans compact hash metadata and copies
  only blobs added since earlier passes.

## 0.2.134 - 2026-07-22

### Fixed

- Bulk staged Nostr projection now stores ordered index entries in a
  bounded-key disk trie and hashes exact-match replaceable slots. Large tag or
  parameter values no longer exceed LMDB's physical key limit, while streaming
  the final indexes retains their original logical byte ordering.

## 0.2.133 - 2026-07-22

### Added

- `socialgraph index --project-staged --bulk-project-staged` now performs a
  resumable rebuild through a durable ordered LMDB spool and can follow a live
  staging pass without publishing intermediate trees. It resolves
  replaceable-event winners on disk, streams each of the nine final indexes
  once with bounded memory and no reads of prior B-tree generations, then
  atomically installs the validated manifest root. This avoids the severe
  copy-on-write read/write amplification of checkpointing every small staged
  batch while preserving encrypted event links and the ordinary query format.

## 0.2.132 - 2026-07-21

### Added

- Social-graph indexing accepts `--btree-update-concurrency` to bound the
  number of independent copy-on-write B-tree subtrees updated in parallel.
  Tight-memory projectors can use one worker to avoid fanout-driven anonymous
  memory spikes while preserving the same durable roots and resume offsets.

## 0.2.131 - 2026-07-21

### Changed

- Closed-store Nostr repair now detaches every derived projection while
  retaining the authoritative author/kind/time index, then rebuilds all eight
  derived indexes in bounded pages. This recovers from damage in more than one
  projection, reclaims broken generations before rebuilding, and emits a
  measured checkpoint after every page.

## 0.2.130 - 2026-07-21

### Added

- `nostr-index prepare-time-repair` atomically publishes a closed-store repair
  manifest that preserves every authoritative index and event link while
  detaching a damaged derived chronological index. Retained-root cleanup can
  then reclaim the broken generation before rebuilding it without requiring
  extra filesystem headroom.

## 0.2.129 - 2026-07-21

### Fixed

- Copy-on-write B-tree updates no longer report an original node as
  superseded when a split retains that content-addressed node as one of its
  replacement chunks. Offline chronological-index repair can now reclaim
  intermediate generations without deleting nodes still reachable from the
  repaired root.

## 0.2.120 - 2026-07-20

### Changed

- Two-phase Nostr fetch backpressure is now based on the 8 GiB staged-live-byte
  budget instead of an arbitrary 256-author lag. Authors with empty or small
  segments no longer make relay fetching wait for slow global-index projection.

## 0.2.119 - 2026-07-20

### Changed

- Two-phase Nostr crawls accept `--staging-data-dir`, allowing fetch state and
  individual event blobs to live in a separate Hashtree store. Relay ingestion
  and index projection no longer contend for the same LMDB writer lock.
- Fetching applies durable backpressure at 256 projected authors or 8 GiB of
  selected live data ahead, bounding staging-disk growth without re-coupling
  either LMDB writer.

## 0.2.118 - 2026-07-20

### Changed

- Social-graph archive crawls can run as two independent durable phases:
  `--stage-only` fetches each author and stores every selected event as an
  individual content-addressed Hashtree blob, while `--project-staged` consumes
  those blobs without contacting relays and advances the published index
  watermark separately.
- Staging segments and fetch state are atomically persisted and fsynced before
  their cursor advances. Projection batches are bounded by both author and
  event counts, can follow a live staging pass, and retain the existing
  resumable index cursor as their publication watermark.
- Release `hashtree-nostr` 0.2.87 with explicit fetch-only and independent
  event-blob storage APIs used by the two-phase CLI.

## 0.2.117 - 2026-07-20

### Changed

- Durable Nostr author checkpoints can use LMDB `NO_SYNC`/`NO_META_SYNC` for
  bounded internal event-index commits, then force-sync the graph, ambient,
  metadata, pool catalog, and pool members once before advancing the author
  cursor. This removes hundreds of redundant disk barriers from large authors
  without weakening checkpoint durability.
- Nostr checkpoint logs now report `checkpoint_sync_ms` separately from relay
  fetching and index construction.

## 0.2.116 - 2026-07-20

### Changed

- Resumed Nostr event ingestion now flushes event blobs and each independent
  B-tree projection separately. This bounds the buffered node set without
  forcing tiny event commits that repeatedly walk all nine indexes.
- Sparse updates of legacy B-tree roots preserve unknown subtree counts instead
  of recursively scanning untouched descendants during ingestion. Exact counts
  remain available through explicit scans, while newly built and fully counted
  subtrees continue to expose constant-time stored counts.
- Release `hashtree-core` 0.2.88, `hashtree-index` 0.2.84,
  `hashtree-collection` 0.2.84, and `hashtree-nostr` 0.2.86 with the bounded
  projection-flush path used by the CLI.

## 0.2.115 - 2026-07-20

### Changed

- Bounded Nostr event-store builds now return freed per-index change-map arenas
  to glibc after every configured index commit. Large single-author crawls no
  longer need to reach the outer author checkpoint before reclaiming memory.

## 0.2.114 - 2026-07-20

### Changed

- Durable social-graph Nostr checkpoints now return freed B-tree working
  arenas to glibc before processing the next author batch. This prevents
  bounded multi-checkpoint crawls from accumulating inactive heap until their
  cgroup memory limit is exhausted.
- Native FIPS WebRTC endpoints now bootstrap over the same authenticated
  WebSocket seeds as browser consumers. `server.fips_websocket_seed_urls` can
  override the defaults, and an explicit empty list disables seed bootstrap.
- Release `hashtree-fips-transport` 0.4.11 with FIPS core 0.4.20 so configured
  WebSocket adjacencies remain admitted under configured-only discovery.
- Release `hashtree-core` 0.2.87 with the optimistic batch-store API already
  used by the CLI, keeping registry builds self-contained.
- Release `hashtree-index` 0.2.83 and `hashtree-lmdb` 0.2.86 with their batch
  APIs already consumed by the CLI, completing registry package verification.
- Release `hashtree-nostr` 0.2.84 with the bounded event-store options and
  crawl timing fields already consumed by the CLI.
- Release `hashtree-collection` 0.2.83 with the known-absent batch writer used
  by the Nostr event store.

## 0.2.113 - 2026-07-20

### Changed

- Bounded social-graph Nostr checkpoints retain only kind-0 metadata in their
  in-memory report projection while still committing every selected event to
  Hashtree. This removes a redundant full-content copy that could exhaust a
  1 GiB crawler cgroup during large author batches.

## 0.2.112 - 2026-07-20

### Changed

- Nostr crawl batches reuse their existing by-id absence check instead of
  walking the same large B-tree a second time during collection updates.
- `htree socialgraph index` now uses bounded 32,768-event index commits and
  256-way B-tree nodes by default. Both values are configurable with
  `--index-commit-batch-size` and `--btree-order` for storage-specific tuning.

## 0.2.111 - 2026-07-19

### Added

- `htree socialgraph index --per-author-kind-event-limit` independently bounds
  retained events for every requested author/kind pair. Compact identity crawls
  can now keep exactly the newest profile, follow list, and mute list without
  one replaceable kind displacing another.

## 0.2.110 - 2026-07-19

### Changed

- Each bounded profile checkpoint now buffers mirrored kind-0 events and both
  profile index updates into one `put_many` flush. This replaces thousands of
  tiny LMDB write transactions with one checkpoint-sized commit while keeping
  the overlay bounded by the caller's author checkpoint cadence.

## 0.2.109 - 2026-07-19

### Added

- `htree socialgraph publish-profile-indexes` publishes the existing
  `profile-search` and `profiles-by-pubkey` roots without rebuilding either
  Hashtree index, allowing bounded crawlers to expose durable checkpoints
  progressively without loading the whole profile catalog into memory.

## 0.2.108 - 2026-07-19

### Changed

- Profile metadata checkpoints now update the profile-by-pubkey tree and all
  profile-search terms in two subtree-reusing Hashtree batches instead of one
  tree rewrite per profile and term. This removes profile-crawl write
  amplification while keeping the checkpoint transaction and memory bounded.
- String-valued B-tree indexes now support deterministic batched insertions and
  deletions with stored subtree counts, matching the existing CID-link batch
  update path.

## 0.2.107 - 2026-07-19

### Changed

- Full-history Nostr crawls now prefer Negentropy per relay while allowing a
  healthy source to advance the durable author cursor when another relay is
  unavailable or lacks reconciliation support. Optional relay work has a
  bounded deadline, while relays without Negentropy retain the paged REQ
  fallback.
- Large Nostr event updates now apply and flush every 8,192 events instead of
  retaining a whole author checkpoint in one in-memory store overlay. Derived
  collection projections materialize one change map at a time, bounding peak
  memory and LMDB transaction size without changing the final index schema.

## 0.2.106 - 2026-07-19

### Changed

- Resumable Nostr crawls now treat author batch size and checkpoint cadence as
  operational tuning rather than content identity. Operators can increase the
  batch after a durable checkpoint to amortize cumulative tree-update costs;
  relay coverage, author ordering, selection limits, and every other content
  policy field remain exact resume invariants.

## 0.2.105 - 2026-07-19

### Fixed

- Resumed PoolStore-backed index builds now batch locally generated
  content-addressed candidates without rereading payloads for hashes already
  present in the committed location catalog. Ordinary writes retain full
  payload verification and repair, while interrupted crawl retries avoid
  multi-gigabyte read amplification before committing their next root.

## 0.2.104 - 2026-07-19

### Fixed

- Full-history Nostr crawls now tolerate relay records that are advertised by
  negentropy but omitted identically by both direct retrieval and a complete
  paging pass. Incomplete paging or disagreeing omission sets still fail the
  all-relay checkpoint, so transient relay gaps cannot silently advance the
  durable author cursor.

## 0.2.103 - 2026-07-19

### Fixed

- Resumed Nostr event-index builds now resolve existing events in batched tree
  walks and apply each collection projection with one subtree-preserving bulk
  update. This removes the per-event B-tree mutation amplification that could
  stall large crawl checkpoints while preserving replacement, duplicate,
  missing-blob, and obsolete-blob semantics.

## 0.2.102 - 2026-07-18

### Fixed

- Strict all-relay Nostr crawls now wait within the existing fetch timeout for
  startup and reconnecting WebSocket handshakes before rejecting a relay. This
  removes the fixed 250 ms startup race without weakening checkpoint coverage.

## 0.2.101 - 2026-07-18

### Added

- Added bounded, resumable full-history Nostr indexing for explicit author
  allowlists. One ordinary event-index root now advances behind an atomic local
  cursor, exact crawl-policy validation, an exclusive writer lock, required
  all-relay coverage, incremental profile indexing, and per-checkpoint
  fetch-versus-build timings without a whole-index completion scan.

### Fixed

- Prepared `hashtree-nostr-pubsub` 0.2.83, `hashtree-cli` 0.2.101, and
  `hashtree-embedded` 0.2.87 with the
  transport-neutral Nostr router: bounded Hashtree index queries are merged
  with the explicitly selected FIPS or traditional-relay backend, while
  publish and live routes remain explicit and globally deduplicate event IDs.
- Prepared `hashtree-fips-transport` 0.4.9 for FIPS 0.4.11: configured
  Nostr relays remain ordinary discovery/signaling relays, while the removed
  `nostr_relay` packet transport and kind-21060 adapter are no longer exposed
  or accepted as peer addresses. Native WebSocket listeners and URL-only
  first-adjacency seeds are available through the endpoint options.
- Released `hashtree-fips-transport` 0.4.8 with adaptive TCP blob polling:
  active transfers retain the 10 ms service cadence while transports without
  application work back off to 250 ms, eliminating needless mobile idle CPU.
- Released `hashtree-fips-transport` 0.4.7 with bounded 100 ms provider
  hedging, so a failed or slow first TCP/FIPS provider cannot starve a healthy
  peer during a multi-provider blob read.

## 0.2.100 - 2026-07-17

### Added

- Released `hashtree-network` 0.2.87 with `RoutedStore`, the canonical
  Store-shaped facade for centrally verified routed reads and mutations owned
  only by the application's explicit primary Store. It replaces the deleted
  transport-owned same-host adapter without introducing a write router.
- Added a bounded Hashtree mesh-forwarding owner that consumes exactly one HTL
  before handing a request to the FIPS composite route, coalesces equal
  in-flight work, and suppresses lower-budget cycle re-entry. FIPS carriers and
  terminal routes continue to preserve HTL unchanged.

### Changed

- Released `hashtree-cli` 0.2.100 and `hashtree-embedded` 0.2.86 with the same
  three-node `2 -> 1 -> 0` forwarding and exhaustion behavior. The FIPS
  composite remains the sole owner of its peer set and preserves its bounded
  discovery-rank, explicit-peer interleave, and first-valid race policy.
- Documented that production paid blob retrieval never existed: the deleted
  quote/chunk path was called only by the simulator. Cashu wallet operations
  remain available, but paid blob retrieval remains unimplemented; obsolete
  paid-blob policy fields are now ignored as legacy TOML rather than implying a
  configured incentive route.

## 0.2.99 - 2026-07-17

### Changed

- Published CLI artifacts now compile the FIPS WebRTC underlay on all five
  targets while continuing to omit optional FUSE integration. Every builder
  extracts its finished archive and starts that exact `htree` binary, requiring
  the WebRTC transport to initialize before the artifact can be released.
- Released `hashtree-embedded` 0.2.85 with the same FIPS WebRTC feature so
  application-owned embedded daemons and the standalone CLI expose one
  consistent native transport boundary.

### Fixed

- Replaced cached Blossom `HEAD` misses immediately after a hash-verified batch
  commit. A concurrent Git push can no longer mistake a freshly stored old-tree
  blob for missing and abandon its bounded diff upload.

## 0.2.98 - 2026-07-17

### Changed

- Released `hashtree-network` 0.2.86 as the read-only adaptive `BlobRouter`
  crate. Route implementations own transport addresses and composite peer
  selection; the outer router retains bounded, decaying route outcomes and
  centrally verifies every Data reply.
- Released `hashtree-config` 0.2.83, `hashtree-embedded` 0.2.84, and
  `hashtree-cli` 0.2.98 without the retired direct-WebRTC/STUN/multicast peer
  settings or status surfaces. FIPS WebRTC remains available strictly as a
  FIPS-owned underlay.

### Removed

- Deleted the duplicate `DataRequest`/`DataResponse` MessagePack framing,
  response fragmentation, raw data-channel carrier, private mesh pubsub,
  WebRTC compatibility stub, dormant paid-peer wrapper, and their simulations.
  Nostr events remain owned by Nostr providers; blob reads retain the published
  `BlobRequest`/`BlobReply` TCP/FIPS wire format and HTL semantics.

## 0.2.97 - 2026-07-17

### Added

- Released `hashtree-lmdb` 0.2.85 with an automatic, multi-terabyte-safe
  `PoolStore` temperature balancer. Reads feed sampled bounded CLOCK queues;
  decaying heat is flushed in batches, and a persisted incremental cursor keeps
  startup and cycle work independent of total pool size.
- Added adaptive hot promotion and cold capacity demotion without media labels.
  Per-member high/low watermarks preserve fast-member headroom, while minimum
  residence and measured performance hysteresis prevent thrashing.
- Added configurable cycle, byte, concurrency, sample, scan, heat, foreground
  load, lease, residence, and stream-chunk bounds. `htree storage pool` now
  exposes member watermarks and an explicit bounded `balance-temperature`
  command; the application still owns one Store and one write destination.

### Fixed

- Made every relocation persist and resume `Moving(source, target)` state,
  stream source bytes in bounded chunks, verify size and SHA-256 before the
  atomic location switch, and delete the source only afterward. Interrupted
  target writes are verified and reused after restart.
- Kept multiprocess balancers under one expiring catalog lease while allowing
  every process to batch its own samples. Long moves heartbeat ownership,
  process death still expires it, and corrupt interrupted target copies are
  discarded and rebuilt from the authoritative source. Foreground load
  throttles new move batches, and correctness remains independent of all heat
  and performance observations.

## 0.2.96 - 2026-07-17

### Added

- Added a strict-auth daemon endpoint that validates, indexes, and pins a
  complete encrypted or public DAG atomically, with storage-sized byte bounds,
  a hard traversal limit, and rollback on missing or invalid descendants.
- Added an opt-in, bounded `fips_open_discovery_max_pending` daemon setting;
  the default remains closed and configured-peer-only.

### Fixed

- Prevented a daemon whose client-facing Blossom endpoint points at its own
  listener from recursively querying itself on a local miss; the daemon now
  keeps that endpoint for explicit client writes while excluding it only from
  its upstream read alternatives.
- Made background mirror DAG uploads owned, cancellable tasks so daemon reload
  and shutdown cannot wait indefinitely for unreachable Blossom servers.
- Released `hashtree-nostr` 0.2.83 so optional negentropy timeouts fall back
  to the configured bounded relay query or paging path. Strict negentropy and
  failures after a relay advertises exact missing IDs still remain errors.
- Released `hashtree-network` 0.2.85 with consistent mesh-event HTL semantics:
  publishers preserve the initial inventory budget, forwarding peers consume
  it, and bounded deduplication accepts a later copy only when it carries more
  remaining budget. Long first-arrival paths can no longer suppress a valid
  shorter subscription route.
- Corrected the GitHub release bootstrap to fetch archives from GitHub's flat
  release directory while preserving the `/assets` default used by htree-hosted
  releases. Added an exact installer smoke test and changelog-backed release
  notes so publication fails before creating an unusable immutable release.
- Required `fips-core` 0.4.6 and released `hashtree-fips-transport` 0.4.6
  plus the superseding `hashtree-cli` 0.2.96 artifact release, keeping
  session-control handshake futures within Tokio's default worker stack without
  changing FMP, FSP, or blob wire formats.
- Routed advertised same-host FIPS blob requests through the daemon's existing
  `BlobRouter`, so a local miss can continue to its configured authenticated
  peer set without decrementing HTL. Released the correction in
  `hashtree-cli` 0.2.94 without changing the blob wire format.
- Corrected replaceable/addressable event resolution, storage, snapshots,
  bounded caches, and worker root tracking to use NIP-01's lexically lowest
  event ID when timestamps tie, without changing ordinary event ordering.
- Required final `fips-core` 0.4.5 and released `hashtree-fips-transport`
  0.4.5 so native CLI packaging uses the verified final FIPS runtime.
- Released `hashtree-core` 0.2.86 with the shared LMDB runtime needed by the
  packaged pool store, and moved the CLI release to 0.2.93.
- Gave the 1 MiB TypeScript crypto round-trip an explicit bounded test budget
  so the full gate remains deterministic on slower hosted runners.

## Adaptive pool storage - 2026-07-16

### Added

- Added `hashtree-lmdb` 0.2.84's application-owned `PoolStore`: persisted
  member identity and exact placement, hash-verified idempotent writes and
  moves, shared pins/access metadata, bounded adaptive member ordering, and
  safe add, drain, rebalance, repair, and remove operations.
- Added real multiprocess crash, resize, pin/GC, member-refresh, placement, and
  migration coverage, plus a resumable read-only LMDB migration command and
  systemd service template.

### Changed

- Made a fresh shared same-host LMDB store one canonical pool while preserving
  existing single-store layouts until explicitly migrated.
- Released `hashtree-cli` 0.2.93 with pool status/configuration/maintenance and
  migration commands.

### Removed

- Removed the four hot/legacy LMDB environment variables and their duplicate
  read/write/retention branches. Applications now write to one explicit store;
  the read-only `BlobRouter` continues to treat the complete pool as one opaque
  route.

## Blob routing crates - 2026-07-16

### Changed

- Added `BlobRouter` as the single adaptive read router across opaque routes,
  with explicit route preferences, bounded decaying outcomes, cooldown and
  recovery, route-local misses, bounded hedging, and central hash verification.
- Made Hashtree mesh resolution one composite route that retains peer selection,
  cycle suppression, caching, and HTL semantics; only mesh forwarding decrements
  HTL, while terminal and FIPS routes receive the request unchanged.
- Added `FipsBlobRoute` 0.4.4 as the sole owner of a deduplicated, bounded union
  of discovered and explicit FIPS peers, and removed `SameHostBlobStore`.
- Added `hashtree-lmdb` 0.2.83's canonical shared-store opener and documented
  the boundary between immutable blob sharing and mutable pins, quota, and GC.
- Released `hashtree-core` 0.2.85, `hashtree-network` 0.2.84, and
  `hashtree-cli` 0.2.89 for the unified route contract.

### Fixed

- Made cross-process quota and GC decisions read persisted LMDB totals instead
  of stale process-local byte counts.
- Removed the non-WebRTC fallback's duplicate mesh request types and framing;
  it now re-exports the canonical Hashtree network codec without wire changes.

## 0.2.88 - 2026-07-16

### Fixed

- Reused the live LMDB store while `htree add --publish` uploads the new DAG,
  avoiding a conflicting second environment open after the store resizes.
- Added a real CLI-process regression covering explicit publication from a
  resized store through both the file-server and Nostr stages.

## 0.2.87 - 2026-07-16

### Fixed

- Made explicit `htree add --publish` fail unless configured file servers accept
  the content and a configured Nostr relay accepts the root announcement.
- Published immutable content before the mutable Nostr root, stopped the
  resolver on both success and failure, and printed `published:` only after
  both required stages completed.

## 0.4.3 - 2026-07-16

### Fixed

- Recognized configured `nostr_relay:<npub>` peer addresses as canonical FIPS
  relay fallbacks at priority 250 instead of misparsing them as UDP addresses.
- Required `fips-core` 0.4.3 so an authenticated relay fallback keeps racing
  available direct and WebRTC upgrades.

## 0.4.2 - 2026-07-16

### Fixed

- Enabled the ordinary FIPS Nostr relay carrier whenever an embedded endpoint
  has relay discovery configured, reusing the canonical bounded
  `fips-core::NostrRelayAdapter` without changing FMP, FSP, or blob wire
  formats.

## 0.2.86 - 2026-07-16

### Fixed

- Made the htree daemon own the FIPS relay adapter for its full endpoint
  lifetime, so browser and native peers can establish the authenticated base
  session before negotiating WebRTC over the same configured relays.
- Packaged the daemon with `fips-core` 0.4.2 and
  `hashtree-fips-transport` 0.4.2 instead of resolving the older WebRTC stack.

## 0.4.1 - 2026-07-16

### Fixed

- Required `fips-core` 0.4.1 so WebRTC consumers receive the corrected
  multi-address offer handling instead of retaining the 0.4.0 registry lock.

## 0.4.0 - 2026-07-16

### Changed

- Exposed native endpoint configuration independently from the legacy mesh
  carrier, including endpoint-only WebRTC support.
- Removed the duplicate raw-datagram `legacy-mesh` carrier, framing, and
  feature. `hashtree-fips-transport` now has one authenticated TCP/FIPS blob
  protocol; `hashtree-network` remains the canonical HTL router and is
  composed through the shared `BlobRoute` contract.

### Fixed

- Retried only transient pre-establishment TCP/FIPS readiness failures, with a
  short delay bounded by the existing request deadline; authenticated protocol,
  hash, and post-establishment failures remain terminal.

## 0.2.85 - 2026-07-16

### Changed

- Replaced the htree daemon's legacy raw FIPS status and Nostr mesh carrier
  with one native embedded endpoint and one authenticated `nostr-pubsub`
  service shared by local-only root operations and decentralized relay events.
- Made the fixed loopback UDP rendezvous address optionally configurable for
  isolated full-stack tests while preserving the well-known production default.
- Made FIPS LAN/mDNS discovery independently disableable so loopback-only labs
  cannot silently use host-network discovery; the production default remains on.
- Removed the CLI's `legacy-mesh` feature dependency and obsolete Nostr mesh
  forwarding, fanout, HTL, framing, and payload helpers; canonical Hashtree
  blob routing remains on `BlobResolver` and `fips-tcp`.

### Fixed

- Made local adds that spill blobs into the deterministic external pack tier
  readable after a fresh process opens the store, while ordinary writes remain
  inline unless storage policy explicitly opts into external blobs.

## 0.3.1 - 2026-07-15

### Changed

- Generalized the authenticated `hashtree.blob/1` TCP/FIPS service from a
  direct store wrapper to any bounded `BlobRoute`, so a same-host provider can
  answer locally or continue through its normal Hashtree resolver.
- Added explicit strong and weak peer-route handles, live authenticated inbound
  policy, configurable local/standalone HTL, and transport deadlines that
  preserve the resolver's search budget.

### Fixed

- Rejected oversized requests, responses, and HTL values at every adapter
  boundary, and kept provider failure distinct from an explicit `NoResult`.

## 0.2.84 - 2026-07-15

### Changed

- Made `BlobRequest { hash, htl }`, `BlobReply::{Data, NoResult}`, and
  `BlobRoute` the shared retrieval contract across local stores, Hashtree mesh
  routing, same-host providers, and the daemon's HTTP cache path.
- Routed daemon FIPS retrieval through the canonical HTL resolver over
  `fips-tcp`, with exact one-step HTL consumption only at Hashtree mesh
  forwarding and central hash verification and caching.

### Fixed

- Preserved timeout, corruption, overload, and incomplete searches as retryable
  failures instead of false absence at the HTTP boundary.
- Bounded fanout, blob size, HTL, and authenticated inbound work; made hedged
  source cancellation abort-safe; and prevented same-hash requests with equal
  or different HTL budgets from overwriting or stranding each other.

## 0.3.0 - 2026-07-15

### Added

- Added a bounded Rust TCP/FIPS blob service and optional local-first Store
  wrapper that discovers providers through FIPS 0.4's authenticated same-host
  capability roster.
- Added a bidirectional Rust/TypeScript process gate for small and multi-segment
  hits plus explicit misses over real FIPS and TCP/FIPS implementations.

### Changed

- Made the old Rust mesh adapter an explicit `legacy-mesh` compatibility
  feature; the TCP blob path has no duplicate framing fallback.
- Updated the compatibility CLI to `nostr-pubsub-fips` 0.3.0 so every FIPS
  endpoint in the process uses the FIPS 0.4 type.

### Fixed

- Preserved pins while replacing corrupt cache data, kept mixed
  miss/provider-failure results as errors, and prevented client-only stores from
  serving inbound blobs.

## 0.2.83 - 2026-07-15

### Added

- Added the canonical `BlobRoute` request/reply boundary to `hashtree-core`,
  including compact HTL-aware request vectors and terminal Store routing.
- Let the `htree` daemon advertise its existing `StorageRouter` as an
  authenticated same-host blob provider through its existing FIPS endpoint.

### Changed

- Versioned only `hashtree-core`, `hashtree-cli`, and `hashtree-embedded` at
  `0.2.83`, allowing embedded consumers to resolve one Core/transport/FIPS type
  graph while workspace-versioned crates remain at `0.2.82` and
  `hashtree-fips-transport` advances independently to `0.3.0`.

## 0.2.82 - 2026-07-14

### Added

- Exposed bounded, first-winner delivery evidence for hash-verified mesh blocks,
  allowing application adapters to account for useful service without coupling
  Hashtree networking to a payment implementation.
- Reported delivery-evidence overflow explicitly so lost evidence is never
  inferred as a billable service claim.

### Changed

- Updated the optional service-accounting integration to `cashu-service` 0.3.0
  and the FIPS pubsub adapter to `nostr-pubsub-fips` 0.2.3.
- Restored warning-denying Rust 1.95 Clippy coverage across all targets and
  features, including benchmarks and async test serialization.

### Fixed

- Credited useful bytes only to the first valid responder; corrupt responses,
  late duplicates, and concurrent losers no longer receive reciprocity credit.
- Included every publishable workspace crate in the staged Cargo release plan.

## 0.2.81 - 2026-07-14

### Changed

- Updated the decentralized Nostr pubsub core, FIPS, relay, social-graph, and
  FIPS endpoint dependencies to their hardened production releases.

## 0.2.80 - 2026-07-13

### Changed

- Added a transport-neutral updater event cache that derives the exact signed
  Hashtree root subscription from the trusted release reference, consumes
  `nostr-pubsub` providers, and seeds relayless update resolution.
- Updated the FIPS pubsub adapter to the peer-serving `0.1.8` release with
  isolated service-port receive ownership and late-subscriber replay.

### Fixed

- Rejected malformed, wrong-author, wrong-tree, duplicate, and stale update
  announcements before they reach the release resolver.

## 0.2.79 - 2026-07-13

### Changed

- Routed browser Hashtree mesh traffic through the external FIPS provider and
  removed the duplicate direct WebRTC worker transport.
- Simplified shared Rust and TypeScript storage, indexing, Git, Nostr, and
  updater paths while preserving their existing public behavior.

### Fixed

- Hardened Git tree and pack transfer against incomplete or transient reads,
  bounded relay publication, and let normal pushes rebuild a published root
  only after a definitive `404`/not-found result.

## 0.2.78 - 2026-07-11

### Changed

- Let transport adapters ingest verified kind `30064`/legacy `30078` root
  events into `NostrRootResolver`, including relayless one-shot resolution and
  open subscription updates.
- Added a secure updater builder that seeds its resolver from signed root
  events supplied by decentralized pubsub.

## 0.2.77 - 2026-07-09

### Changed

- Added normal Nostr-filter import, query, and local-relay replay for stored
  event indexes, including signed rating facts.
- Added feature-gated decentralized Nostr pubsub over FIPS with bounded caches
  and subscription-routed inventory adverts.

### Fixed

- Closed failed, duplicate, replaced, and timed-out FIPS WebRTC sessions so
  repeated inbound offers cannot leak ICE sockets or drive an mDNS CPU loop.
- Deduplicated non-replaceable Nostr events within one index batch, preventing
  repeated relay events from failing derived-index updates.

## 0.2.76 - 2026-06-29

### Fixed
- Reuploaded a missing published git root from the local hashtree store when
  push ref discovery resolves the root event but Blossom returns 404 for that
  tree, then retried normal ref loading before deciding whether a push is stale.

## 0.2.75 - 2026-06-29

### Fixed
- Rejected ordinary htree git pushes when existing remote state cannot be read,
  keeping network/root-download failures from being treated like empty new
  repositories. Use `git push --force` only for explicit root repair.

## 0.2.74 - 2026-06-29

### Changed

- Ordered local tree-root publishes by write time so browser/runtime consumers
  replay locally queued roots in the same order they were written.
- Buffered FIPS app message bursts before forwarding them to the runtime so
  startup-time peer traffic is less likely to be dropped.
- Tidied `htree add --publish` output so mutable links and helper URLs are
  grouped more clearly after a publish.

### Fixed

- Pinned shared Dexie package versions in the TypeScript workspace so downstream
  consumers avoid unresolved workspace ranges.

## 0.2.73 - 2026-06-23

### Changed

- Kept htree release bootstrap publishing as a top-level `install.sh` while
  removing same-origin checksum/signature sidecar verification from that
  bootstrap path.
- Tightened release artifact defaults so prebuilt binaries omit optional
  FUSE/WebRTC paths while source builds can still opt into them.

### Fixed

- Rejected Blossom uploads at the route layer before JSON/body extraction and
  body-limit handling when upload auth is missing or invalid.
- Hardened WebSocket relay and Git import paths against untrusted or mismatched
  blobs reaching trusted storage or clients.
- Preserved legacy Nostr contact closure behavior while avoiding fallback
  default secret material.

## 0.2.72 - 2026-06-22

### Changed

- Published mutable hashtree roots as Nostr kind `30064` while keeping legacy
  kind `30078` read/query compatibility.
- Added embedded daemon bootstrap roots for native hosts that need to serve
  app-provided hashtree roots before relay resolution catches up.
- Lowered browser embedded storage/social graph defaults and allowed explicit
  browser settings to use smaller LMDB map sizes.

### Fixed

- Reported the last indeterminate upstream Blossom miss reason in daemon status
  to make native/browser root and blob fetch diagnosis clearer.
- Fixed chunked-file reads to follow explicit child link types so raw file
  chunks that resemble MessagePack tree nodes are not mis-decoded.
- Updated architecture docs to describe kind `30064` roots with legacy `30078`
  compatibility.

## 0.2.71 - 2026-06-17

### Fixed

- Restored explicitly allowed mutable `npub` plaintext release routes for
  encrypted hashtree roots while keeping public-supplied decryption keys
  forbidden on HTTP content-serving routes.

## 0.2.70 - 2026-06-17

### Changed

- Cached immutable file chunk metadata and seek directly to overlapping uniform
  chunks for range reads, cutting hot PMTiles range latency from roughly 62 ms
  average to roughly 5 ms average in the live origin benchmark.
- Made public content-addressed HTTP routes serve raw blobs/ciphertext only:
  direct hashes and `nhash` no longer assemble logical files or accept
  decryption keys, while explicitly configured virtual hosts and approved
  mutable `npub` routes remain the plaintext-serving exceptions.

### Fixed

- Replaced a timing-based Nostr mirror upload test delay with an explicit
  fake-server hold/release gate so threaded Rust test runs no longer depend on
  a lucky 250 ms scheduling window.

## 0.2.69 - 2026-06-16

### Changed

- Added an underfull first-publish Git pack checkpoint for medium repos so
  `git-remote-htree` avoids hundreds of loose Git-object uploads below the
  normal deterministic checkpoint interval.
- Improved `htree add --local` on large LMDB stores by using bulk local ingest,
  link-aware indexing, relaxed per-blob fsyncs, and one final store sync,
  roughly doubling the measured 4 GiB local-add throughput versus the prior
  optimized path while preserving the default chunk size.

### Fixed

- Avoided writing orphan external LMDB pack files when a batch upload repeats
  blobs that are already present, reducing retry/replay write amplification.
- Served tree-host `HEAD` requests from metadata and streamed full-file `GET`
  responses so large release assets do not require full blob reads before the
  first byte is sent.
- Added force and shallow file-server push modes, and made release publishing
  seed both artifact DAGs and mutable release roots to the public upload host.
- Recovered release publishing when a mutable release tree had previously been
  pointed directly at a release directory instead of the versioned parent tree.

## 0.2.68 - 2026-06-12

### Fixed

- Refreshed gateway mutable-root caches during hashtree and Homebrew release
  publishing so live URL gates do not validate stale release roots.
- Updated Homebrew release smoke checks and install instructions for Homebrew's
  explicit trust requirement on non-official taps.

## 0.2.67 - 2026-06-09

### Fixed

- Made mutable npub/htree HTTP reads refresh stale cached tree roots from
  local/upstream relays before serving files, while falling back to stale roots
  when refresh misses so origin caches no longer pin releases forever.

## 0.2.66 - 2026-06-08

### Changed

- Collapsed `git-remote-htree` checkpoint pack install output into one
  aggregate `Loading git packs` progress line, using terminal same-line updates
  when possible and throttled pipe-safe heartbeats otherwise.

## 0.2.65 - 2026-06-08

### Changed

- Made `git-remote-htree` enumerate Git pack metadata directly from
  `.git/objects/pack` and load loose-object prefixes concurrently, reducing
  fresh clone object-tree enumeration without adding a current-tip tail pack.
- Kept fetches pack-aware by installing checkpoint packs before the loose
  object local check, so objects already covered by installed packs are not
  fetched or written again.

### Fixed

- Refused to publish a mutable Git root when the local repo tree is incomplete,
  Blossom upload replication is degraded, or the uploaded root is not readable
  from a configured write server.
- Treated local-daemon roots as fallbacks unless they came from a live Nostr
  source, so stale daemon cache entries cannot hide a newer relay root.

## 0.2.64 - 2026-06-08

### Changed

- Made `git-remote-htree` clone and push progress line-oriented with bounded
  update intervals, so Git/SSH sideband output no longer repeats
  carriage-return transfer fragments while long pack downloads still report
  periodic byte progress.

## 0.2.63 - 2026-06-08

### Fixed

- Fixed new tag/ref pushes over existing remote history so they choose an
  existing remote ref as the delta base, preserving checkpoint-pack clone
  behavior instead of relisting the whole repository as loose objects.
- Rebuilt missing checkpoint-pack roots from deterministic checkpoint
  boundaries without adding a current-tip tail pack.

## 0.2.62 - 2026-06-08

### Changed

- Let `git-remote-htree` use the multi-server loose-object download concurrency
  when a local daemon read server is followed by remote read servers, while
  keeping direct/single-server reads on the conservative direct-origin default.

## 0.2.61 - 2026-06-08

### Fixed

- Fixed `git-remote-htree` clone and push recovery when the local htree daemon
  resolves a stale or mismatched repository root/key. Daemon roots are now
  validated before being cached, and clone fetches retry via relays if the
  daemon root fails while loading the git object tree.
- Made encrypted hashtree decode failures while reading remote git refs surface
  as integrity errors instead of silently advertising an empty remote.

## 0.2.60 - 2026-06-08

### Changed

- Changed `git-remote-htree` pack checkpoints from overlapping full packs to a
  deterministic chain of checkpoint pack ranges. Later checkpoint packs now
  exclude the previous checkpoint tip, so independent publishers with the same
  history can reuse earlier pack blobs instead of reuploading the same history
  inside a different pack.
- Made checkpoint pack generation independent of local Git pack reuse by
  disabling object and delta reuse and pinning pack settings.

### Fixed

- Kept untracked `.gitignore`d files out of checkpoint packs and added
  regression coverage for that path.
- Made `git-remote-htree` storage unit tests use an explicit filesystem backend
  instead of inheriting the developer machine's configured storage backend.

## 0.2.59 - 2026-06-08

### Changed

- Increased `git-remote-htree` clone fetch concurrency for direct Blossom reads
  and recorded the clean-cache clone performance results.
- Preserved Git pack checkpoints across delta pushes and avoided rechecking or
  reuploading objects already represented by inherited packs.
- Moved product-aware updater helpers into `hashtree-updater` so CLI update
  flows can share the same manifest and target selection logic.

### Fixed

- Fixed pack-backed delta pushes so inherited pack objects are not emitted as
  broken loose objects while current tree objects remain available for new refs.
- Fixed pack-only base reuse during pushes so unchanged visible files can be
  merged from the cached root without requiring all old loose Git objects.

## 0.2.58 - 2026-06-07

### Changed

- Updated the Rust Nostr dependency stack to `nostr`/`nostr-sdk` 0.44 and
  migrated event builders, relay messages, filters, timestamps, and query APIs.

### Fixed

- Fixed encrypted large-directory traversal so chunk fanout nodes use their own
  link keys across recursive, parallel, and streaming walks.
- Fixed missing intermediate tree chunks to surface as missing data instead of
  resolving paths as absent.
- Fixed git remote repair pushes to re-upload missing old-tree chunks to the
  servers that need them, while ignoring corrupt local cache entries.
- Fixed first raw-blob fetch responses to report the actual upstream source in
  `X-Source`.
- Fixed embedded reload expectations for non-P2P builds and LMDB map-size
  reopen sizing around existing environments.

## 0.2.57 - 2026-06-07

### Added

- Added Git pack checkpoints to `git-remote-htree` pushes and clone fetches so
  large repositories can install ordinary Git pack files instead of fetching
  every historical object as loose helper state.
- Added Blossom upload-check support and git push batching, reducing request
  count when many blobs are missing.

### Changed

- Made Git pack checkpoint generation deterministic so repeated pushes at the
  same checkpoint tip converge on the same pack blobs.
- Changed `git-remote-htree` same-tip pushes to advertise existing refs for
  `list for-push`, allowing Git to return `Everything up-to-date` without
  rechecking already-present Blossom blobs.
- Reduced clone-side tree-walk concurrency and retried transient Blossom cache
  misses so sparse LMDB-backed servers are not overwhelmed by many concurrent
  clone clients.
- Streamed Git pack checkpoint downloads directly into `.git/objects/pack` with
  byte-level progress before indexing.

### Fixed

- Fixed local daemon root cache lookups for git repos by using the `npub`
  identifier expected by the HTTP resolver, preserving the root decryption key
  after daemon restarts.
- Fixed `git-remote-htree` Blossom client setup to use the resolved helper
  config instead of reloading default write servers.

## 0.2.56 - 2026-06-06

Changes since the `0.2.54` release.

### Added

- Added a Blossom `POST /upload/batch` path that stores multiple uploaded blobs
  with one auth event and one owner-index batch write, including support for
  camelCase `contentType` payloads.

### Changed

- Changed Hashtree release publishing to require the complete macOS, Linux,
  and Windows CLI asset set for normal releases.
- Changed Hashtree release publishing to verify live versioned and `latest`
  URLs for every staged release file before continuing past the release gate.
- Changed post-publish install matrix failures to stop the release instead of
  only warning after publishing broken artifacts.
- Changed the install matrix smoke runner to use explicit non-login shells so
  the just-installed binaries and git helper are the ones being tested.
- Moved the reusable `cashu-service` crate out of the Hashtree workspace while
  keeping Hashtree's `htree-cashu` helper crate in the publish plan.
- Changed `htree release publish --draft` to update the sibling `draft`
  pointer while leaving the stable `latest` pointer unchanged.
- Changed `git-remote-htree` fast-forward pushes to merge deltas with the
  cached remote root directly, so normal pushes no longer report a
  cached-root repair before uploading the new tree.
- Changed Blossom owner listings to use a per-owner blob index for new writes,
  avoiding full owner-list rewrites on duplicate uploads while preserving
  compatibility with existing list records.

### Fixed

- Fixed the release path so `latest/install.sh` and platform asset 404s are
  caught immediately after publishing rather than surviving into the advertised
  quick-install command.
- Fixed `git-remote-htree` pushes when the previously published root is missing
  from configured file servers: the helper now preserves root metadata before
  ref hydration and probes existing remote blocks instead of blindly reuploading
  large histories.

## 0.2.54 - 2026-05-21

Changes since the `0.2.53` release.

### Changed

- Kept the daemon FIPS endpoint enabled by default in normal mode, including
  ordinary UDP and FIPS WebRTC endpoint transports, so HTTP blob misses can be
  satisfied through verified FIPS peer responses.
- Renamed the daemon FIPS miss-fetch setting to `fetch_from_fips_peers` while
  keeping `http_fips_fetch` as a legacy config alias.
- Updated the FIPS dependency to 0.3.16 so Linux musl release builds do not
  pull in gateway-only nftables bindings.
- Increased the CLI metadata LMDB map sizing from tiny fixed defaults to a
  storage-budget-derived allocation, avoiding map-full failures on larger
  stores while keeping same-process reopens stable.
- Moved blob access-time metadata writes off the foreground read path and
  bounded each background update batch.
- Added timeouts around synchronous S3 bridge operations so foreground storage
  calls do not hang indefinitely behind a degraded S3/R2 backend.
- Extended the TypeScript Blossom store with configurable read timeouts and an
  option to skip pre-upload existence checks when write endpoints handle
  duplicates.

## 0.2.53 - 2026-05-20

Changes since the `0.2.52` release.

### Changed

- Changed `git-remote-htree` repo-tree construction to emit live progress
  phases and counters while pushes build objects, refs, index entries, and
  working-tree files, so slow cached-root retries no longer appear stuck at
  `Building repo tree...`.
- Replaced the legacy Hashtree WebRTC adapter path with the FIPS transport
  direction and removed the old WebRTC stack from the Rust/TypeScript surface.

## 0.2.52 - 2026-05-20

Changes since the `0.2.51` release.

### Added

- Added `htree release publish --draft` for publishing versioned release
  entries without repointing the sibling `latest` pointer.

### Changed

- Changed `git-remote-htree` pushes so configured write servers act as
  best-effort replicas; a complete local publish can still succeed when remote
  Blossom replication is degraded.
- Changed Rust CID-link B-trees to store subtree link counts on internal
  directory entries, matching the TypeScript counted B-tree root format.
- Added Rust `BTree::count_stored_links(...)` for no-scan stored counts and
  `BTree::scan_links(...)` for explicit full scans. `BTree::count_links(...)`
  remains the compatibility scanning count.

## 0.2.51 - 2026-05-19

Changes since the `0.2.50` release.

### Added

- Added daemon and HTTP status metrics for Blossom upload queues, blob-read
  backpressure, and peer/router bandwidth so production storage pressure is
  visible without digging through logs.
- Added targeted R2 blob-import helpers plus resumable/import comparison paths
  that can stream through local storage instead of loading whole scans into
  memory.
- Added raw block storage APIs to the TypeScript worker so apps can store
  already-addressed blocks, optionally upload them to Blossom, and safely serve
  published raw blocks to peers.

### Changed

- Changed Blossom upload admission so optimistic uploads enter the bounded byte
  queue before the LMDB existence preflight, reducing push-visible latency while
  keeping the origin as the backpressure point.
- Changed Blossom and blob read paths to coalesce duplicate reads, bound
  blocking storage work, serve raw blob ranges efficiently, and cache immutable
  misses/hot reads at the edge.
- Reduced origin read/upload pressure with throttled Blossom HEAD/origin reads,
  transient R2 read retries, and cheaper duplicate optimistic upload handling.

### Fixed

- Fixed repeated no-op `git-remote-htree` pushes so exact fast-forward no-ops
  skip local repo-tree rebuilds instead of rewalking unchanged refs and tags.
- Fixed stalled Blossom uploads and TypeScript Blossom writes to abort rather
  than hang indefinitely.
- Fixed public Blossom ingest so signed Nostr snapshots and hashtree metadata
  pass the untrusted ingest filter while non-canonical import keys are skipped.
- Fixed WebRTC peer fetches so local HTTP peer discovery no longer stalls the
  worker path.

## 0.2.50 - 2026-05-14

### Added

- `htree stats` now reports storage size in human-readable units and, when the
  daemon is reachable, includes peer count plus in-memory mesh/relay traffic
  totals with the daemon uptime window.
- `htree peer` now prints aggregate peer-router traffic and mesh frame counters
  before the per-peer list.
- The daemon status API now exposes `daemon_started_at`, `uptime_seconds`, and
  aggregate `/api/peers` bandwidth counters so CLI traffic totals are clearly
  scoped to the current daemon process.

### Changed

- Reworded user-facing storage counters from internal "DAG" labels to
  "stored objects" and "pinned items".
- Release publishing now pushes updated release DAGs incrementally instead of
  re-uploading the whole release tree.
- The simulation harness gained additional pubsub baselines, shared peer-graph
  setup, tunable HTL budgets, and larger author workload distributions.

### Fixed

- `htree add` no longer runs storage eviction before the newly added root is
  pinned.
- Disabled Nostr/sync configurations now skip their background ref scans and
  keep request handlers responsive.
- Windows release artifact builds now run over SSH on `win11-dev` instead of
  relying on Parallels shared folders.

## 0.2.49 - 2026-05-06

### Added

- Added Rust wire protocol support for pubsub inventory and want messages:
  `PubsubInventory` (`0x0a`) and `PubsubWant` (`0x0b`).
- Added `PubsubDeliveryMode` so production mesh pubsub can choose between
  old full-frame interest push and inventory-first HTL flood delivery.

### Changed

- Changed production `hashtree-network` pubsub to default to HTL
  inventory/want delivery. Publishers flood small inventories and interested
  peers pull payload frames back along want routes, while the previous
  interest-push mode remains selectable for low-latency live-byte experiments.
- Extended the pubsub comparison harness with explicit production delivery
  modes and an `--only=` filter for large deterministic sweeps.

## 0.2.48 - 2026-05-04

### Fixed

- `tauri-plugin-hashtree-updater`: `download_and_install` defaulted
  `manifest_path` to `manifest.json` while `check` defaulted to
  `release.json`, so apps relying on the default would pass Check
  ("update available") and then fail Install with `manifest was not
  found at manifest.json`. Both code paths now default to
  `release.json` (the name `htree release publish` writes), and the
  config doc string was updated to match.

## 0.2.47 - 2026-05-04

### Added

- `htree update` refuses by default when the running binary lives under
  a known package-manager path (`~/.cargo/bin/`, `*/Cellar/*`,
  `*/homebrew/*`) and suggests the native upgrade command (`cargo
  install hashtree-cli --force` or `brew upgrade htree`) so the
  package manager's metadata stays in sync. Pass `--force` to bypass
  and replace the binary in place anyway.
- The auto-check notification picks the install-source-appropriate
  hint (`cargo install …`, `brew upgrade htree`, or `htree update`)
  based on the same path detection.
- The startup-hook read of the cached update result is bounded to
  50ms via a worker thread + `recv_timeout`, so a hung NFS/FUSE mount
  on `~/.hashtree` can't stall command startup.
- htree now opportunistically self-checks for updates in the background.
  Before each command (except `htree update`), it spawns a fire-and-
  forget task that — at most once per `updater.check_interval_hours` —
  resolves `releases/hashtree/latest` and either prints a one-liner to
  stderr ("htree update available: vX.Y.Z — run `htree update` to
  install") or, when `updater.auto_install = true`, replaces the running
  binary in place. Throttling is mtime-based on
  `~/.hashtree/data/last-update-check`. New `[updater]` section in
  `~/.hashtree/config.toml`:
  ```toml
  [updater]
  auto_check = true            # default on
  auto_install = false         # default off — opt in for hands-off
  check_interval_hours = 24
  ```

### Changed (breaking CLI)

- Renamed `htree update {check,download,install}` to a flat `htree install`
  with `--check` and `--download-only` mode flags. Reads better as a noun
  ("install <ref>") and frees `htree update` for self-updating htree
  itself.
- New `htree update [--check]` upgrades the running htree binary in place
  by resolving its own published reference (`releases/hashtree/latest`).
  Useful when htree was installed via `htree install` rather than
  `cargo install` (which has its own upgrade story).
- `htree install` now defaults `--to ~/.local/bin/<binary-name>` for the
  `binary` and `binary-archive` kinds when no destination is given.
  `app-bundle` and `appimage` still infer the destination from
  `current_exe()` since they typically self-replace.

## 0.2.46 - 2026-05-04

### Added

- Added `AssetKind::BinaryArchive` to `hashtree-updater`: a `.tar.gz` (or
  raw tar) containing one binary plus auxiliary files. The manifest's
  `executable` field names the entry to extract (eg `iris/iris`). The
  install dispatcher decompresses, finds the entry, and atomically writes
  it to the destination with the executable bit set. Cross-platform
  (no per-OS install support needed since it's just file extraction).
- Asset-kind inference now upgrades a plain archive to `BinaryArchive`
  when the manifest sets a non-empty `executable` field, so apps with the
  conventional `<name>-<target>.tar.gz` layout (eg iris-chat-rs) work
  without setting `kind` explicitly — only the `executable` hint.
- `htree update install` learned a `--archive-entry <path>` flag that
  overrides the manifest's `executable` field, useful for testing the
  install path before a publisher updates their `release.json`.

### Changed

- `flate2` and `tar` are now unconditional dependencies of
  `hashtree-updater` (were target-gated to macOS/Linux). Both crates are
  small and the binary-archive dispatcher needs them on every platform.

## 0.2.45 - 2026-05-04

### Added

- Added `hashtree-updater`, a reusable Rust updater crate that resolves signed
  `npub/tree/path` release roots, reads the existing `release.json` (the same
  file `htree release publish` consumers already write), selects the asset for
  the current platform, downloads chunks via hashtree (which authenticates
  every chunk against its CID), and emits Started/Progress/Finished events for
  UIs that want to render a progress bar.
- Added an `AssetKind` taxonomy (`binary`, `app-bundle`, `appimage`, `deb`,
  `rpm`, `nsis`, `msi`, `archive`) with platform install dispatchers: atomic
  file swap with executable bit for `binary`, `tar.gz` → `*.app` swap with
  AppleScript admin-elevation fallback for macOS `app-bundle`, gunzip + chmod
  in place for Linux `appimage`. Other kinds return `UnsupportedKind` so apps
  can fall back to opening the release page.
- Added filename inference for `target` and `kind` so the existing
  git.iris.to-style `release.json` schema (just `tag` + `assets[].name`)
  works without per-asset annotations: `…-linux-arm64.AppImage` →
  `linux-aarch64` + `appimage`, `…-macos-arm64.app.tar.gz` →
  `darwin-aarch64` + `app-bundle`, etc.
- Added `htree update {check, download, install}` to the CLI for plain Rust
  apps that prefer to shell out instead of linking the library. A
  `FetchingStore` adapter bridges the resolver/Fetcher pair into the
  updater's Store-generic API so chunks are pulled from WebRTC/Blossom on
  demand.
- Added `tauri-plugin-hashtree-updater`, a Tauri v2 plugin wrapping the core
  for desktop apps. Exposes `check()` and `Update.downloadAndInstall()` over
  IPC, with a Channel-based progress event stream and a TS guest API
  (`@hashtree/tauri-plugin-updater`). Auto-detects install destination from
  `current_exe()` so apps using the standard tauri-bundler layout don't need
  any path config — just the `htree://` reference.
- Documented the integration pattern (config schema, capability, JS API,
  copy-pasteable ~70 line prefs/banner helper, recommended UX) in the new
  `tauri-plugin-hashtree-updater/README.md`.

### Fixed

- Plugin now falls back to `NostrResolverConfig::default()`'s built-in 3-relay
  set when the app's `tauri.conf.json` doesn't list any, instead of silently
  passing an empty relay list and surfacing every check as "release root not
  found".
- Plugin maps `ReleaseNotFound` and `ManifestNotFound` from `check()` to
  `Ok(None)` so frontends can render a quiet "no releases yet" / "you're up
  to date" instead of leaking the technical error.
- Removed the redundant per-asset `sha256` and `size` fields from the
  manifest schema — the resolved root CID already authenticates every byte
  through the hash chain, so re-checking was a no-op and a footgun for
  stale manifests.

## 0.2.44 - 2026-05-02

### Fixed

- Fixed `git-remote-htree` cached-root retries so repeated pushes reuse the already-open git blob
  store instead of reopening the shared LMDB cache.
- Fixed LMDB map sizing to align to the host page size instead of assuming 4 KiB pages.
- Fixed Nostr relay query paths in `hashtree-cli` to bound blocking query batches and social-graph
  candidate fanout.
- Fixed a flaky static HTTP clone test by running `git clone` from a stable working directory.

## 0.2.43 - 2026-04-27

### Fixed

- Fixed Nostr mirror and relay startup memory spikes by bounding Blossom diff uploads, full-history
  crawl retention, relay index scans, and per-subscription local query batches, then trimming
  transient allocator pages after large mirror and relay batches.
- Fixed multi-author, multi-kind Nostr relay queries to use the author-kind index instead of broad
  kind scans that decoded large unrelated event sets.
- Improved Nostr relay diagnostics with process memory snapshots and compact filter summaries around
  trusted local queries and upstream subscription fanout.
- Improved Docker rebuild behavior so source edits reuse Cargo's persistent target cache instead of
  forcing dependency rebuilds through placeholder crate artifacts.
- Fixed owned Blossom uploads so they respect the configured durable storage limit: when protected
  owned blobs fill the local store, new owned uploads now fail with a storage-limit error instead
  of growing the LMDB blob store past the quota.
- Fixed LMDB blob-store stats so quota checks use transactionally maintained counters instead of
  scanning blob data on every check, avoiding slow starts and uploads on large stores.
- Fixed hashtree metadata LMDB environments to start with a small map instead of reserving a
  10GB map for tiny test and CLI stores, while still reopening larger existing environments.

## 0.2.39 - 2026-04-24

Changes since the `0.2.38` release.

### Added

- Added native WebRTC peer-state persistence for known peer hints and peer transfer statistics, so restarted daemons can prioritize previously useful peers and reconnect directly when their observed addresses are still valid.

### Changed

- Changed directed WebRTC-over-Nostr signaling to carry a sender-signed NIP-59 seal inside the encrypted relay envelope, keeping direct connection details private from relays while deriving the peer identity from the verified seal signer.

### Fixed

- Fixed native peer restart behavior so peers with persisted direct addresses can reconnect and fetch over WebRTC after relay rendezvous is unavailable, with e2e coverage for relay shutdown after initial discovery.

## 0.2.38 - 2026-04-22

Changes since the `0.2.37` release.

### Improved

- Improved `git-remote-htree` cached-root fast-forward pushes so large repos reuse unchanged working-tree subtrees, index metadata, and object-prefix directories from the previous published root instead of recursively hydrating the whole old repo into the local cache before every push.

### Fixed

- Fixed repeated `git-remote-htree` pushes against large published repos such as `iris-chromium` so the helper no longer falls into a long-running cached-root object-decrypt walk after already reducing the Git-object enumeration to the real delta.
- Fixed long cached-root merge phases to print an explicit progress label (`Reusing unchanged paths from cached remote root...`) instead of going quiet after the initial fallback line.
- Fixed mutable `htree release publish` updates so repointing `latest` survives missing local LMDB blobs by hydrating needed DAG chunks on demand, while keeping the release updater on the cheap parent-path fetch instead of silently reloading the entire release history first.

## 0.2.37 - 2026-04-22

Changes since the `0.2.35` crates.io release.

### Added

- Added tracked author mirroring plus end-to-end mirror coverage in `hashtree-cli`, so mirrored author trees and the renamed `htree mirror` flow are exercised against real daemon/test environments instead of only helper seams.
- Added an explicit embedded-daemon reload API for native hosts, making it possible for browser and app integrations to refresh transport and server settings without rebuilding the host-side bridge object.

### Improved

- Improved the embedded browser/native daemon runtime so host-managed relay, Blossom, and transport settings are honored consistently across startup and reload.
- Improved `git-remote-htree` repeated fast-forward pushes by hydrating existing remote objects from the cached hashtree root and enumerating only the Git-object delta instead of rewalking the full reachable history on every push.
- Improved the worker/mesh runtime with the current streaming/provider-bridge updates that keep the shared P2P stack aligned across the Rust and TypeScript hosts.

### Fixed

- Fixed repeated `git-remote-htree` fast-forward pushes so the helper can reuse cached remote objects and fall back cleanly when the delta set is incomplete instead of forcing a full-history local import on every push.

## 0.2.35 - 2026-04-20

Changes since the `0.2.34` crates.io release.

### Added

- Added a reciprocity-aware upload scheduler in `hashtree-network` so peers that have previously seeded us are preferred when outbound response bandwidth is contested.
- Added Blossom push helpers, storage compaction coverage, and broader social-graph/profile-index maintenance coverage across the CLI and Nostr crates.

### Improved

- Switched default read-side peer selection to weighted reply-likelihood ordering across the Rust and TypeScript mesh stacks.
- Improved CLI mirror, crawler, storage-maintenance, and relay-backed indexing behavior for larger profile/event histories.

### Fixed

- Fixed Rust package version wiring so the `0.2.35` workspace resolves cleanly from a fresh checkout.
- Fixed the worker/mesh upload path so capped WebRTC upload bandwidth is still enforced while reciprocal peers receive priority under contention.

## 0.2.34 - 2026-04-17

Changes since the `0.2.33` crates.io release.

### Added

- Added a hashtree-first app-building guide and library-side query surfaces for relay-backed event stores and collection sources, so apps can stream and query mutable data without rebuilding ad hoc Nostr HTTP layers.
- Added a portable PWA export helper plus broader live export coverage for manifest metadata, route metadata, and link-hinted assets.
- Added a Cashu send-payment helper and broader mirror/event-index maintenance improvements, including root republish support and expanded mirror history coverage.
- Added heavier media-oriented `hashtree-sim` transport scenarios plus a Tokio virtual-clock mode for `VirtualSteps`, so slow first-byte, throughput, and stall behavior can be tuned without waiting on wall-clock sleeps.

### Improved

- Improved mesh request handling so slow or hedged sources are tracked as timeouts instead of synthetic misses, making peer selection and retry behavior more stable on cold media reads.

### Fixed

- Fixed mutable root resolution so relay lookups only use the encoded tree name and resolve slash-separated subpaths inside the published tree instead of treating them as Nostr `d` tags.
- Fixed PWA export metadata preservation so released shells keep the intended manifest fields, route metadata, and asset links.
- Simplified the repo release pipeline by removing the obsolete sibling Iris packaging path from hashtree releases.
- Fixed mesh-store read accounting so late or slow responders no longer poison route quality as hard misses when the request was still in flight.

## 0.2.33 - 2026-04-13

Changes since the `0.2.32` crates.io release.

### Added

- Added `htree load` plus fetch progress reporting for loading published app/site payloads through the CLI.
- Added assist-mode `hash_get` support and an embedded daemon runtime for native hosts, making it easier to embed hashtree capabilities without a separate daemon process.
- Added reusable worker client/bootstrap surfaces so app hosts can embed the relay-backed worker runtime directly.

### Improved

- Improved adaptive mesh block scheduling and unified mesh query routing across the Rust and TypeScript stacks, reducing recursion and making upload/request prioritization more predictable.
- Neutralized and documented the generic worker runtime surface so app hosts can consume it without Iris-specific naming.

### Fixed

- Fixed Windows release verification flow during the cross-platform release pipeline.
- Fixed worker runtime issues around detached cached buffers and primary-store mesh recursion.

## 0.2.32 - 2026-04-10

Changes since the `0.2.31` crates.io release.

### Improved

- Added a real install-matrix smoke runner that exercises the documented install flow across the native host, Docker Linux targets, a Windows VM, and Homebrew with bounded Docker timeouts and per-platform logs where supported.
- The Windows VM artifact builder now stages the Rust workspace through a tar archive instead of bulk-copying the repo tree from the Parallels shared folder, which avoids the previous shared-folder copy failures on release builds.

### Fixed

- Fixed `git-remote-htree` on Linux environments where LMDB initialization returns `ENOSYS` by falling back to filesystem-backed local storage instead of failing the remote-helper startup.
- Improved the Windows VM smoke path to use the built-in `curl.exe` and `tar.exe` tools instead of the noisy `Invoke-WebRequest` path.
- Release publishing now runs the live install matrix after publishing the release tree and Homebrew tap, but only warns on failures so it does not strand an otherwise published release.

## 0.2.31 - 2026-04-10

Changes since the `0.2.30` crates.io release.

### Added

- Added a shared `.collection-manifest.json` contract for published collection roots, so peers can inspect `schemaVersion`, item/projection formats, and optional schema references directly from the root.

### Improved

- Aligned Rust and TypeScript `hashtree-collection` / `hashtree-nostr` roots around the same published collection manifest metadata and added interop coverage that compares the actual emitted metadata payloads.

### Fixed

- Fixed release publishing safeguards so the generated installer is only exposed when the full archive set is present, and release validation now derives the canonical upload npub from the documented install command.
- Fixed macOS release builds on Apple Silicon hosts so Intel macOS archives can still be produced for the published release set.

## 0.2.30 - 2026-04-10

Changes since the `0.2.29` crates.io release.

### Improved

- Bootstrapped new local identities with a default social-graph entrypoint follow, so fresh `htree socialgraph` usage starts from a reachable root instead of an isolated local user. This bootstrap is local-only and can be disabled with `nostr.bootstrap_follows = []`.
- Seeded the default aliases file with `siriusbusiness` for the binary releaser npub and updated the Rust docs to describe the new alias/bootstrap behavior.
- Forced local contact-list files into the social-graph state when the CLI starts or opens the graph, so newly seeded follows appear in stats immediately without requiring a separate publish step.

## 0.2.29 - 2026-04-10

Changes since the `0.2.28` crates.io release.

### Added

- Added the new `hashtree-collection` crate to the published Rust crate graph, including collection index lifecycle support, search indexes, schema hooks, federated search helpers, and explicit reindex support.

### Improved

- Switched the Rust social-graph dependencies from pinned GitHub revisions to the published `nostr-social-graph` crates.io releases.
- Improved `htree socialgraph stats` so the root prints as an `npub` and the reachability count is labeled more explicitly.
- Trimmed the default relay set by removing `wss://offchain.pub`.

### Fixed

- Fixed `htree cat` for published tree paths by resolving file targets inside encrypted directories with their decrypt keys intact and by rejecting bare directory CIDs unless a file path is specified.

## 0.2.28 - 2026-04-07

Changes since the `0.2.27` crates.io release.

### Fixed

- Fixed shared LMDB cache pressure handling so bounded stores evict stale blobs on the write path instead of only after later cleanup passes. This keeps `git-remote-htree` and other shared-store writers from wedging and requiring a fresh `HTREE_DATA_DIR` workaround.
- Added a real `git-remote-htree` regression test that fills a bounded shared LMDB cache and verifies new tree writes evict stale entries instead of letting the cache grow past its budget.

## 0.2.27 - 2026-04-06

Changes since the `0.2.26` crates.io release.

### Fixed

- Fixed LMDB-backed local stores so configured size increases actually grow the map instead of leaving `git-remote-htree` and other bounded stores stuck at the default 10 GiB mapping.
- Fixed local eviction behavior around uploads and mutable tree refs: `htree add` now runs quota eviction before and after indexing, superseded published roots are unpinned when refs move, and `git-remote-htree` evicts stale local blobs before building new trees so full stores recover without manual cleanup.
- Fixed `hashtree-cli` test coverage for the current peer-router state shape so targeted CLI test runs compile cleanly again.

## 0.2.26 - 2026-04-06

Changes since the `0.2.25` crates.io release.

### Improved

- Moved the production mesh runtime, transport orchestration, peer/session logic, and Cashu-aware request plumbing out of `hashtree-cli` and into `hashtree-network`, so Bluetooth, multicast, Wi-Fi Aware, and WebRTC now sit behind the shared mesh runtime instead of a CLI-owned stack.
- Tightened release coverage by wiring a real Rust E2E smoke job into CI and by keeping the offline LAN Docker verification path aligned with the locked Rust dependency graph used for releases.

## 0.2.25 - 2026-04-04

Changes since the `0.2.24` crates.io release.

### Improved

- Clarified `htree mount` semantics so the first argument is always a published hashtree target, while explicit mountpoints can reuse an existing empty directory or create a missing one for stable Drive-style folders such as `~/Hashtree`.

### Fixed

- Fixed `htree mount` path handling by rejecting filesystem-like targets that previously triggered ambiguous local publish behavior, and by refusing explicit non-empty mount directories that would otherwise hide user files behind the FUSE mount.

## 0.2.24 - 2026-04-04

Changes since the `0.2.23` crates.io release.

### Improved

- Improved `htree mount` path handling so missing absolute mount paths are created automatically and long-lived mounts warn when they are placed under temporary directories.

### Fixed

- Fixed mounted FUSE filesystems on macOS so Finder writes succeed more reliably and `statfs` now reports usable disk and inode availability instead of a zero-capacity filesystem.
- Fixed `hashtree-cli` test coverage for non-`fuse` builds by keeping fuse-only test imports gated behind the `fuse` feature.

## 0.2.23 - 2026-04-03

Changes since the `0.2.22` crates.io release.

### Improved

- Improved mount lifecycle behavior so `htree mount` waits for a live FUSE session before advertising, republishing mounted roots preserves sibling entries, and remounting stale targets recovers more predictably.
- Improved Linux release engineering by building FUSE-enabled artifacts and smoke coverage inside privileged Docker, which matches the shipped Linux release environment more closely.

### Fixed

- Fixed nested Git ref export in `git-remote-htree`, so published `.git` trees materialize branch paths correctly for viewers and dumb-HTTP clones.
- Fixed CI and non-`fuse` test coverage so `hashtree-cli` keeps fuse-only imports gated correctly and relayless mesh integration tests no longer pick up unrelated multicast peers from parallel jobs.

## 0.2.22 - 2026-04-03

Changes since the `0.2.20` crates.io release.

### Improved

- Improved `htree mount` ergonomics: mountpoints can be derived from targets automatically, owner aliases or hex pubkeys are normalized to `npub` targets before resolution, and mounted-root publishing preserves sibling entries while reducing redundant publishes.
- Added `htree mounts` plus an active-mount registry so running mounts can be listed from the CLI in human or JSON form.
- Kept `fuse` optional for crate consumers while still wiring release binaries and CI to build the mount-capable binaries explicitly, and split oversized server and git-remote helper modules into smaller internal components.

### Fixed

- Fixed the FUSE adapter for current `fuser` callback signatures so mkdir, unlink, rmdir, rename, and write operations dispatch cleanly on newer builds.
- Fixed the embedded daemon and non-`p2p` build path so `hashtree-cli` continues to work with `--no-default-features` after the FUSE-defaults change.
- Added FUSE smoke coverage and active-mount lifecycle cleanup so mounted sessions are registered only while live and stale mount records are pruned automatically.

## 0.2.20 - 2026-04-01

Changes since the `0.2.18` crates.io release.

### Improved

- Extracted the shared mesh routing core into the Rust networking crates and aligned the CLI, simulation, and TypeScript interop paths around the same signaling model.
- Improved `git-remote-htree` and `hashtree-cli` pull-request interoperability, including better published-repo handling and PR listing coverage.
- Improved Iris release defaults on supported platforms so Bluetooth-enabled builds and app release packaging behave more consistently.

### Fixed

- Fixed Iris Android release networking and Zapstore publishing regressions that were blocking the release pipeline.
- Fixed several mobile Bluetooth startup and interoperability issues across the Rust networking stack.

## 0.2.18 - 2026-03-31

Changes since the `0.2.17` crates.io release.

### Improved

- Unified the shared mesh signaling path across `hashtree-cli`, `hashtree-sim`, and the TypeScript interop tests, so production and simulation now exercise the same router-layer protocol and hedged retrieval scheduling.
- Renamed the reusable networking crate from `hashtree-webrtc` to `hashtree-network`, which better matches its scope: mesh routing, signaling, peer links, and store composition rather than just transport bindings.

### Fixed

- Fixed Rust ignored integration and doctest coverage so the full workspace, including network-gated tests and cross-language WebRTC checks, passes from the merged `master` tip.

## 0.2.17 - 2026-03-31

Changes since the `0.2.16` crates.io release.

### Fixed

- Fixed GitHub CI by refreshing the shared TypeScript lockfile and removing lint failures that had started failing the `ts` workflow.
- Fixed GitHub Iris desktop release builds by removing the cross-app `apps/iris` import on `iris-files` source-only TypeScript config and assets.
- Fixed flaky Rust workspace failures in multicast root queries and embedded daemon integration tests, so the GitHub Rust and release workflows complete reliably.

## 0.2.16 - 2026-03-31

Changes since the `0.2.15` crates.io release.

### Improved

- Unified slash-containing mutable tree paths across the Rust server, service-worker-facing helpers, and release publishing flow, so repo releases and encoded `htree` paths resolve consistently.
- Improved embedded daemon and background Nostr service behavior with cleaner shutdown, better default Blossom fallback handling, and broader profile-index/social-graph coverage.
- Improved the native Iris shell transport stack with more robust Bluetooth session handling, origin-isolated `htree` child webviews, and tighter user-facing deep-link/PWA path handling.

### Fixed

- Fixed release publishing defaults to use repo-scoped `releases/<repo>` trees and removed the obsolete standalone `hashtree-nostr-bridge` crate by merging its crawler into `hashtree-nostr`.
- Fixed Rust test hangs caused by embedded daemon background services outliving Tokio runtime shutdown.

## 0.2.15 - 2026-03-31

Changes since the `0.2.14` crates.io release.

### Added

- Added signed tree snapshot permalinks in the Nostr stack, giving published trees a stable signed snapshot path for linking and sharing.
- Added the `cashu-service` crate to carry the shared Cashu helper and wallet primitives used by `htree` and `htree-cashu`.
- Added dumb-HTTP Git metadata export in `git-remote-htree`, so static HTTP gateways can serve cloneable taps and repositories from published `.git` trees.

### Improved

- Bulk-built Nostr event indexes and improved steady-state ingest behavior in `hashtree-nostr`, reducing indexing overhead on larger relay or mirror workloads.
- Expanded social-graph tooling in `htree` with profile-index rebuild support and author allowlist URL input for indexing jobs.
- Restored Bluetooth/Nostr publish receipts, capped receipt logs, and cleaned up BLE polling and routing behavior in the daemon transport path.
- Automated Homebrew tap publication from the Rust release flow, with an explicit opt-in path for chaining crates.io publishing from the same release command.

## 0.2.14 - 2026-03-28

Changes since the `0.2.13` crates.io release.

### Added

- Added the new `hashtree-merge` crate with deterministic path-based merge primitives and wired it into the publish chain.
- Added `htree repos` and improved repo listing/source-link handling for hashtree-first repositories.
- Added offline LAN multicast signaling, Bluetooth mesh transport work, Wi-Fi Aware nearby-bus scaffolding, and transport usage tracking in the daemon/CLI stack.

### Improved

- Switched the local Nostr relay to B-tree-backed event indexes, split trusted public and ambient indexes, and added faster planning for `ids`, authors, kinds, replaceables, parameterized replaceables, and tag queries.
- Improved Nostr relay correctness coverage for filter matching, limits, `COUNT`, replaceables, `since`/`until`, and search behavior.
- Batched Nostr ingest writes through buffered store flushes and LMDB batch commits, substantially reducing publish-side write amplification.
- Improved cold root resolution, daemon root handling, filesystem blob sharding, and LMDB quota/default-store behavior.
- Tightened git publish ordering so roots are published after blob upload and improved progress/reporting in `git-remote-htree`.

### Fixed

- Fixed publish blockers in the Rust crate graph and aligned published repository/homepage links with the current hashtree remote.
- Fixed several Bluetooth/native relay startup and htree loading issues in the Rust networking stack.
- Fixed Nostr manifest/index handling around by-id compatibility transitions and relay query edge cases found by the new tests.
