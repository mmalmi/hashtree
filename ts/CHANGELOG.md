# Changelog

## Unreleased

## TypeScript runtime 0.5.58 - 2026-12-02

- Nostr pubsub 0.1.14 stops waiting for index root announcements 500 ms after
  all relays but one have answered, so one relay that never sends EOSE no longer
  delays public index reads to the 5 s deadline. Later roots apply to the next
  read.

## TypeScript runtime 0.5.57 - 2026-12-02

- Nostr pubsub 0.1.13 adds a public runtime that automatically reads the default
  Hashtree event index alongside relays and follows signed root updates.
  Explicit relay scopes and cache-only reads keep their existing behavior.

## TypeScript runtime 0.5.56 - 2026-12-02

- Index 0.1.17 orders and routes B-tree keys in UTF-8 code-point order matching
  Rust (including supplementary Unicode scalar values above `U+FFFF`), adds
  zero-copy `findChild` and fast `escapeKey`/`unescapeKey`/`sortEntries` paths,
  skips discarded oversized `putDirectory` writes on splits, eliminates
  redundant reload reads and empty-node writes in `delete`, adds binary search
  to range/prefix scans, replaces sequential `merge`/`mergeLinks` loops with
  copy-on-write batch tree merges preserving unknown legacy counts, and adds
  bounded `Promise.all` concurrency to `build`, `buildLinks`, and ranked top-k
  block writes/root loads.

## TypeScript runtime 0.5.55 - 2026-12-01

- Core 0.4.3 verifies SHA-256 digests and enforces a 128-level recursion cap in
  `verifyTree`, bounds Blossom single and batch response sizes, validates
  32-byte hashes and 64-hex keys, checks decoded MessagePack nesting and tree
  node fields, and bounds BEP52 Merkle proof geometry.
- Index 0.1.16 caps acronym search expansion word length at 256 characters to
  prevent ReDoS on pathological queries.
- Git 0.1.11 rejects unsafe characters and traversal segments in `htree://`
  URIs and validates root encryption key hex lengths.
- Nostr 0.2.8 verifies Nostr event IDs and Schnorr signatures via `nostr-tools`
  across root resolvers and signed event snapshots, validates MessagePack text
  fields, and rejects unsafe permalink path segments.
- Worker 0.4.35 verifies relay root events before accepting or caching roots,
  validates Blossom hash hex and HTTP/loopback runtime server URLs, hardens
  `nostr-wasm` key/entropy/hex validation, and sanitizes downloaded media
  filenames.

## TypeScript runtime 0.5.54 - 2026-11-28

- FIPS transport 0.5.5 requires the corrected FIPS runtime 0.0.67 core and
  WebRTC peers. The cohort preserves active-peer replay protection when inactive
  history reaches its limit, and prevents overlapping offers or shutdown from
  creating extra WebRTC connections. Discovery retains the accepted 64-hop limit.
- Worker 0.4.34 and Nostr pubsub adapter 0.1.12 keep their existing runtime 0.5.53
  archives. Consumers must apply the complete FIPS cohort at root overrides so
  transitive TCP dependencies use the same corrected core.

## TypeScript runtime 0.5.53 - 2026-11-26

- FIPS transport 0.5.4 stops connection and stream work when its caller cancels,
  without interrupting independent requests. It retains bounded direct retries,
  per-lookup miss tracking, and hash verification before returning or caching bytes.
- Nostr pubsub adapter 0.1.12 stops an injected verifier when the query timer
  expires, even if the wall clock has not yet reached the deadline.
- FIPS transport uses FIPS runtime 0.0.66, including its 64-hop discovery budget
  and correction for malformed retained peer announcements. Transport, adapter,
  and worker 0.4.34 pin nostr-pubsub 0.5.42. Worker checks use social graph 4.2.6.

## TypeScript runtime 0.5.52 - 2026-11-22

- FIPS transport 0.5.3 uses the authenticated Nostr key to count peers reached
  over WebRTC and WebSocket. Losing one carrier keeps the peer available over
  its remaining carrier. Routes still expose the compressed key for dialing.
- Nostr pubsub 0.1.11 and worker 0.4.33 use nostr-pubsub 0.5.40 for signed
  reads when a peer's link and session report different compressed key prefixes.

## TypeScript runtime 0.5.51 - 2026-11-18

- Worker 0.4.32 keeps a fresh graph eligible for signed discovery on the next visit
  after an account switch, graph root change, or ignored event. Saved follow and
  mute lists keep their existing persistence behavior.
- The worker uses graph SDK 4.2.5 to skip repeat downloads of older signed lists
  when a mobile snapshot retains the newer timestamp without an event ID.

## TypeScript runtime 0.5.47 - 2026-11-16

- Worker 0.4.29 adds an opt-in IndexedDB relay event cache for browsing clients.
  It reads previous portable history and preserves pending publications while
  avoiding per-event rewrites of the portable search tree.

## TypeScript runtime 0.5.46 - 2026-11-16

- Dexie 0.1.15 tracks cached bytes as blocks are written and removed. Quota
  checks read a single counter. Eviction reads sizes and access times without
  loading block contents. Existing caches are indexed once on upgrade.

## TypeScript runtime 0.5.44 - 2026-11-11

- Worker 0.4.28 recomputes follow distances one second after follow-list
  changes stop arriving and then sends a `socialGraphVersion` message. Until now
  a change moved only the followed account itself, so accounts reached through
  it kept their old distance (or stayed reachable after an unfollow) until the
  graph was reloaded.
- Worker 0.4.28 answers `getSocialGraphSize` and `initSocialGraph` with the number of
  known users, as the protocol declares. They sent the graph library's size
  object, which pages comparing sizes always saw as changed.
- Worker 0.4.28 protocol types add the `fetchUserFollows` and `fetchUserFollowers`
  requests, the `ack` response and the `prefix` of `republishTrees`, all of
  which the worker already handled.
- Worker 0.4.28: `relay/worker.ts` is type-checked against the graph library's own
  types; the `any` stand-in for `nostr-social-graph` is gone.

## TypeScript runtime 0.5.43 - 2026-11-11

- Worker 0.4.27 answers `getFollowedByFriends` with the accounts the viewer
  follows that follow the given account. It called a method the social graph
  library does not have, so every request failed with an empty list and an
  error.

## TypeScript runtime 0.5.42 - 2026-11-11

- Core 0.4.2 reads the chunks of a file concurrently. `readFileRange` and
  whole-file reads keep up to 16 store reads in flight (at most 8 MiB of
  declared chunk bytes ahead of the reader) instead of one at a time, and
  return the same bytes in the same order. The `prefetch` option of
  `readFileStream` is unchanged.
- Worker 0.4.26 shares one in-flight read between concurrent requests for the
  same blob, so a block that several readers need at once is looked up and
  downloaded once. Every caller receives its own bytes, and a finished read,
  including a miss or an error, is never replayed to later callers.
- Worker 0.4.26 forwards relay events to the page before persisting tree
  roots. Root events that are repeated or older than the cached root no
  longer touch the store, the newest root per tree is reported once, and
  snapshot and root records are written in grouped transactions. Concurrent
  deliveries can no longer report or persist an older root after a newer one.
  A `treeRootUpdate` now follows the `event` message it came from instead of
  preceding it.
- Worker 0.4.26 uses nostr-pubsub 0.5.28 (from 0.5.20).
- Dexie store 0.1.14 adds `putMany`, which stores several blobs in one
  transaction.

## @hashtree/core 0.4.1 - 2026-11-10

- Hashing and encryption no longer copy each chunk before the WebCrypto
  call.

## TypeScript runtime 0.5.21 - 2026-10-08

- FIPS transport 0.4.22 uses TCP/FIPS 0.2.3, avoiding unnecessary retransmission
  on receiver buffer-space updates and resetting stale duplicate ACK counts.
- Update FIPS transport, Nostr pubsub adapter 0.1.8, and worker 0.4.12 to
  nostr-pubsub 0.5.15 so their packaged dependencies use the corrected transport.

## TypeScript runtime 0.5.17 - 2026-10-02

- FIPS transport 0.4.20 preserves explicitly configured blob routes when the
  same peer also passes automatic discovery. Local-only routes and requests
  remain local-only.
- Worker 0.4.9 adds explicit peer sharing for raw block writes without changing
  their content identifiers. Permission persists across restarts and applies
  only to the supplied, successfully verified blocks; ordinary cache writes
  remain private.

## TypeScript runtime 0.5.16 - 2026-10-02

- Worker 0.4.8 supports aggregate peer providers that own discovery, preserving
  cancellation and errors while a file request waits for an eligible provider.
- Add encrypted local-only files and privacy-checked peer reads with explicit
  source selection. Missing or denied content remains distinct from read errors.
- FIPS transport 0.4.19 supports authenticated inbound serving with the original
  hop limit and request deadline, plus response upload limits. Outgoing reads
  retain their local cache and selected peer sources.

## @hashtree/fips-transport 0.4.18 - 2026-10-02

- List explicit blob providers without waiting for unrelated capability probes.
  Fetches still await discovery to preserve their fallback providers.

## TypeScript runtime 0.5.12 - 2026-09-30

- Update the FIPS file transport to the shared runtime with authenticated
  browser reconnection recovery and size-aware signaling routes. Require
  compatible core and WebRTC peers and use the matching WebSocket transport.

## TypeScript runtime 0.5.11 - 2026-09-30

- Update the worker, indexed event adapter and browser peer transport to
  nostr-pubsub 0.5.13, using relay-compatible batches of at most 20 filters
  by default while preserving exact per-subscription event matching. Remove
  the worker override so it inherits the shared relay compatibility limit.

## TypeScript runtime 0.5.10 - 2026-09-30

- Update the worker, indexed event adapter and browser peer transport to
  nostr-pubsub 0.5.12, so completed history queries wait for all received
  events to finish admission before reporting completion.

## TypeScript runtime 0.5.9 - 2026-09-30

- Make repeated admission of the same signed event idempotent, preserving
  event indexes and retry metadata across worker restarts.
- Update nostr-pubsub to 0.5.11 for exact source evidence, truthful history,
  bounded subscription batching, peer admission, and delayed event responses.
- Let high-level workers resolve and watch roots through an app-owned runtime,
  preserving cached roots and subpaths without opening another relay connection.

## TypeScript runtime 0.5.8 - 2026-09-30

- Replace the worker's NDK networking/cache with the shared nostr-pubsub runtime,
  persistent Hashtree event indexes and a durable publication outbox.
- Share one browser FIPS node between event subscriptions, retained history and
  cached file serving; discover new file peers while probes are in flight.
- Preserve blocks shared by event and outbox indexes during replacement, so
  a queued update remains readable after reload.
- Expose explicit query completion and publication receipts through the worker,
  and coalesce relay subscriptions using nostr-pubsub 0.5.9.

## TypeScript runtime 0.5.7 - 2026-09-07

### Security

- Verify remote fallback blob hashes and size limits before returning data or
  writing it to the local cache, including responses arriving after a timeout.
  Corrupt responses no longer win against valid peers or poison later reads.
- Copy Node.js buffers into independent byte arrays before verifying them,
  preventing later mutations from changing already verified data.
- Publish core 0.3.2 and update dependent runtime packages to use the fixed
  core through the same immutable runtime bundle.

## TypeScript runtime 0.5.6 - 2026-09-05

### Added

- Let `@hashtree/nostr-pubsub` readers inject one cancellable asynchronous
  event-ID and signature-verification batch per replica query. Strict local
  verification remains the default; malformed verdicts and any invalid event
  retain corrupt replica failover semantics, and accepted events remain
  defensively copied and deeply frozen.
- Add worker extension message hooks and expose the attached worker runtime to
  application request handlers, including worker failure and closure callbacks.

### Fixed

- Clean up block-load subscriptions and abort listeners after synchronous
  delivery, store failures, and delivery while a read remains pending.
- Apply collection offsets once when a query has no explicit limit, and share
  filtering and pagination between plain and encrypted collection reads.
- Retry raw Blossom 404 responses once while bypassing negative caches before
  treating the response as a missing blob.

### Changed

- Share encrypted and plain core traversal helpers without changing encoded
  data or transport protocols.
- Run core tests in Node without redundant DOM emulation, and replace loader
  timing sleeps with deterministic timer control.
- Publish updated core and collection packages together with dependent runtime
  packages pinned to the same immutable bundle: core 0.3.1, index 0.1.13,
  collection 0.2.9, dexie 0.1.9, git 0.1.8, mesh 0.3.1, nostr 0.2.2,
  nostr-pubsub 0.1.2, worker 0.4.2, and fips-transport 0.4.9. The unchanged
  merge package remains 0.1.2.

## @hashtree/fips-transport 0.4.8 - 2026-08-18

### Fixed

- Apply browser peer admission at the authenticated TCP/FIPS blob-service
  boundary as well as WebRTC offer admission, preventing routed FIPS sessions
  from reading local blobs after an application revokes their identity.

## @hashtree/fips-transport 0.4.7 - 2026-08-18

### Fixed

- Let browser FIPS hosts pass an application admission callback through
  `createBrowserHashtreeFipsProvider(...)`, so unauthorized unsolicited WebRTC
  offers can be rejected before a peer connection or authenticated FIPS link is
  created.

## TypeScript runtime 0.5.5 - 2026-07-20

### Fixed

- Release `@hashtree/fips-transport@0.4.6` with the authenticated WebSocket
  first adjacency required by FIPS TypeScript 0.0.29. Browser WebRTC offers now
  travel over FSP port 257 after a real FIPS route exists instead of failing
  with `no route` immediately after Nostr peer discovery.

## TypeScript runtime 0.5.4 - 2026-07-20

### Changed

- Release `@hashtree/fips-transport@0.4.5` against FIPS TypeScript runtime
  0.0.29. Direct FSP records are now used only after both peers negotiate the
  Rust FIPS 0.4.19 session capability; upstream 0.4.1 and older peers retain
  established FSP-inside-FMP routing.
- Release Rust `hashtree-fips-transport` 0.4.10 with FIPS 0.4.19 as its
  minimum compatible core.

## TypeScript runtime 0.5.3 - 2026-07-18

### Changed

- Bound `@hashtree/nostr-pubsub` additive partition reads to configurable
  worker concurrency and incrementally retain only the global top-k events,
  preventing root-count-proportional in-flight I/O and event retention.

## TypeScript runtime 0.5.2 - 2026-07-18

### Added

- Add `@hashtree/nostr-pubsub`, a single multi-root Nostr event reader with
  additive partitions, replica failover, signature verification, cancellation,
  deterministic merging, and explicit incomplete-query diagnostics.

### Fixed

- Make strict Nostr event-index reads available to adapters, apply query limits
  after residual predicates, and support addressable events with an empty `d`
  tag value in `@hashtree/nostr` 0.2.1.

## TypeScript runtime 0.5.1 - 2026-07-17

### Changed

- Released `@hashtree/mesh@0.3.0` as the generic adaptive, read-only
  `BlobRouter` surface. `@hashtree/worker@0.4.1` keeps its explicit IndexedDB
  write destination and consumes the router without another write or peer
  selection layer.
- Released `@hashtree/nostr@0.2.0` without re-exporting blob routing. Nostr
  event resolution and distribution remain independent of the blob route
  graph.

### Removed

- Deleted the old `DataRequest`/`DataResponse` MessagePack framing, response
  fragmentation, private mesh pubsub messages, and the obsolete peer selector.
  The native-compatible `BlobRequest`/`BlobReply` contract and TCP/FIPS wire
  vectors are unchanged.

## TypeScript runtime 0.5.0 - 2026-07-16

### Added

- Added a reusable read-only `BlobRouter` to `@hashtree/mesh` and a terminal
  `StoreBlobRoute` adapter to `@hashtree/core`. Local stores and composite
  network providers now share one opaque route contract with stable identities,
  bounded route context, adaptive ordering, hedging, cooldown, and exploration.

### Changed

- Replaced the worker-only writable mesh router with explicit composition:
  IndexedDB owns writes, deletes, and local presence while `BlobRouter` owns
  reads across `idb`, composite `p2p`, and composite `blossom` routes. The
  worker no longer expands authenticated providers or Blossom servers into
  outer-router entries.
- Changed custom `BlobRoute.read(...)` implementations to receive an optional
  `BlobRouteContext` instead of a bare `AbortSignal`. The context carries the
  signal, absolute deadline, and bounded attempt budget used by nested routes.
- Released one immutable bundle containing `@hashtree/core@0.3.0`,
  `@hashtree/index@0.1.12`, `@hashtree/collection@0.2.8`,
  `@hashtree/dexie@0.1.8`, `@hashtree/git@0.1.7`,
  `@hashtree/merge@0.1.2`, `@hashtree/mesh@0.2.0`,
  `@hashtree/nostr@0.1.18`, `@hashtree/worker@0.4.0`, and
  `@hashtree/fips-transport@0.4.4` against FIPS TypeScript runtime 0.0.26.

### Fixed

- Kept the worker's composite P2P target backed by stable routes for the exact
  identities advertised by its configured provider. An empty roster performs
  no fetch, each request carries native HTL 10, and a corrupt or failed peer
  cannot prevent another peer from returning centrally verified data.
- Kept Blossom transport failures, timeouts, malformed batch replies, and hash
  mismatches as errors. Only explicit absence from every attempted server now
  returns `null`; poisoned bytes are never cached.
- Corrected Nostr replaceable/addressable storage, snapshots, and worker root
  tracking to use NIP-01's lexically lowest event ID when timestamps tie;
  ordinary chronological event ordering is unchanged.

## TypeScript runtime 0.4.4 - 2026-07-16

### Fixed

- Required the shared worker's main and relay entries to resolve exact P2P
  provider identities before creating blob routes. An enabled bridge with no
  listed provider remains Blossom-only instead of issuing an anonymous fetch;
  configured routes preserve native HTL 10 and central hash verification.

### Changed

- Consolidated peer-list caching and route construction into one shared helper,
  removing the duplicate and less strict worker implementations.

## TypeScript runtime 0.4.3 - 2026-07-16

### Fixed

- Enabled `@hashtree/worker@0.3.2` media reads to use the shared P2P bridge
  when an application configures one. Workers without that bridge remain
  Blossom-only; no connected-peer inference or product fallback was added.
- Persisted peer-share authorization for explicitly uploaded encrypted trees
  and raw blocks across worker restarts. Ordinary cached and remotely fetched
  blobs remain session-only and fail closed after restart; stale or malformed
  authorization metadata is pruned.
- Replayed the newest configured P2P provider state after both worker clients
  report ready, preventing startup or replacement races from dropping an
  enable or disable transition.

### Changed

- Updated `@hashtree/fips-transport@0.4.3` development and peer requirements
  to the immutable FIPS TypeScript runtime 0.0.25 (`@fips/core@0.0.25` and
  `@fips/transport-webrtc@0.0.41`). Blob wire and HTL semantics are unchanged.
- Updated worker integration tests to the immutable Iris Kit runtime 0.2.2
  (`ndk@0.2.1` and `ndk-cache@0.2.1`).

## TypeScript runtime 0.4.2 - 2026-07-16

### Fixed

- Included the TypeScript sources referenced by every emitted JavaScript and
  declaration source map. Consumer builds no longer warn about missing package
  sources.

### Changed

- Released one immutable bundle containing `@hashtree/core@0.2.1`,
  `@hashtree/index@0.1.11`, `@hashtree/collection@0.2.7`,
  `@hashtree/dexie@0.1.7`, `@hashtree/git@0.1.6`,
  `@hashtree/merge@0.1.2`, `@hashtree/mesh@0.1.5`,
  `@hashtree/nostr@0.1.17`, `@hashtree/worker@0.3.1`, and
  `@hashtree/fips-transport@0.4.2`.
- Removed the duplicate in-repository NDK and NDK cache trees. Worker tests now
  consume the immutable Iris Kit runtime artifacts, leaving one maintained NDK
  implementation instead of two 52,500-line copies.

## TypeScript runtime 0.4.0 - 2026-07-16

### Added

- Added the shared `BlobRequest` / `BlobReply` / `BlobRoute` contract to
  `@hashtree/core@0.2.0`, with the native-compatible HTL range and default of
  `0..10` / `10`.
- Added bounded, cancellable worker blob routes that preserve route-local
  misses, surface provider failures, and accept the first centrally
  hash-verified data reply.
- Added explicit FIPS provider routes and exact authenticated
  `hashtree.blob/1` + port `39018` capability filtering. Connected FIPS peers
  are no longer inferred to be Hashtree providers.

### Changed

- Released one immutable TypeScript bundle containing `@hashtree/core@0.2.0`,
  `@hashtree/index@0.1.10`, `@hashtree/collection@0.2.6`,
  `@hashtree/dexie@0.1.6`, `@hashtree/git@0.1.5`,
  `@hashtree/mesh@0.1.4`, `@hashtree/nostr@0.1.16`,
  `@hashtree/worker@0.3.0`, and `@hashtree/fips-transport@0.4.0`.
- Prepared the breaking `@hashtree/fips-transport@0.4.0` release around the
  reliable TCP/FIPS blob protocol. Removed the obsolete raw endpoint-datagram
  transport/store API and its `@hashtree/mesh` dependency while preserving the
  browser and worker providers on `TcpBlobTransport`. Worker request HTL is
  carried unchanged through the terminal adapter exactly once.
- Closed worker providers now reject reads instead of reporting a false content
  miss.
- Consolidated the two worker P2P bridges into one implementation and removed
  the parallel framing, timeout, and pending-request logic.
- Removed the legacy direct Hashtree WebRTC worker mesh, its kind-25050
  signaling/proxy API, and the `@hashtree/worker/p2p` export. Browser mesh
  traffic now enters both worker clients through the FIPS provider interface,
  with WebRTC owned by `@fips/transport-webrtc`.
- Removed the stale in-workspace `nostr-social-graph` source copy. The worker's
  optional integration now resolves the independently published package.

## 0.2.13 - 2026-06-22

Changes since the previous npm package publish.

### Changed

- Published `@hashtree/core@0.1.8`, `@hashtree/nostr@0.1.15`, and
  `@hashtree/worker@0.2.17`.
- Changed TypeScript hashtree root publishing to use Nostr kind `30064`, while
  readers and subscriptions query both `30064` and legacy `30078` roots.
- Upstreamed the browser Blossom batch-read/timeout knobs and worker media root
  retry behavior so app repos no longer need version-specific patches for
  those fixes.

## 0.2.12 - 2026-05-20

Changes since the previous npm package publish.

### Changed

- Prepared `@hashtree/index@0.1.9` and `@hashtree/collection@0.2.5` for npm
  publication.
- Added tracked build output for the package versions used by Iris Audio so
  they can be consumed directly from pinned Git subdirectory dependencies when
  npm publication is blocked.
- Added `BTree.countStoredLinks(...)` for no-scan stored link counts and
  `BTree.scanLinks(...)` for explicit full scans. `BTree.countLinks(...)`
  remains the backwards-compatible scanning count.
- Changed `@hashtree/collection` to depend on the counted B-tree writer so
  rebuilt collection indexes store subtree sizes for ordinal reads and random
  sampling.

## 0.2.11 - 2026-05-19

Changes since the previous npm package publish.

### Added

- Published `@hashtree/core@0.1.7`, `@hashtree/nostr@0.1.14`, and
  `@hashtree/worker@0.2.16`.
- Added `putBlock(...)` and `putBlocks(...)` to `@hashtree/worker/client` so
  callers can store raw content-addressed blocks, optionally upload them to
  Blossom, and share published raw blocks with peers.
- Added `createReplaceablePublishQueue()` to `@hashtree/nostr` so consumer apps
  can coalesce same-coordinate replaceable publishes, sign at send time, and
  avoid app-side future `created_at` drift.
- Added optional `watch(hash, callback)` to the `Store` interface so the tree
  layer can react to block arrivals without polling. `MemoryStore` implements
  it; existing stores remain compatible because the method is optional.
- Added `loadBlock(store, hash, signal?)` (re-exported from `@hashtree/core`).
  Resolves once data for `hash` is available, using `watch` when present and
  falling back to polling otherwise.

### Changed

- Changed `@hashtree/index` CID-link B-trees to store subtree link counts in
  internal directory entry sizes during `buildLinks(...)` and `insertLink(...)`,
  so `countLinks(...)`, `getLinkEntryAt(...)`, and `sampleLinks(...)` can avoid
  recursively counting every child on counted trees while still falling back for
  legacy roots.
- Changed `@hashtree/core` Blossom uploads to abort stalled `PUT /upload`
  requests instead of waiting indefinitely.
- Changed `listDirectory`, `resolvePath`, and `HashTree.listDirectory` /
  `HashTree.resolvePath` to wait for the directory block to load instead of
  returning `[]` / `null` when the data isn't local yet. They now accept an
  optional `signal: AbortSignal` for callers that want a bounded wait. `[]` from
  `listDirectory` and `null` from `resolvePath` again mean "the directory loaded
  and the entry isn't there", which lets callers drop ad-hoc grace timers around
  `'not found'` UI.

## 0.2.10 - 2026-05-06

Changes since the previous npm package publish.

### Added

- Published `@hashtree/mesh@0.1.3`, `@hashtree/nostr@0.1.13`, and `@hashtree/worker@0.2.15`.
- Added TypeScript wire support for the Rust-compatible pubsub messages `PubsubInterest`, `PubsubFrame`, `PubsubInventory`, and `PubsubWant`, including constants, creators, encoders, parsers, and Nostr re-exports.

### Changed

- Changed the worker WebRTC send queue to prioritize pubsub inventory and want frames alongside blob requests so small pull-control messages are not stuck behind bulk payload responses.

## 0.2.9 - 2026-04-24

Changes since the previous npm package publish.

### Changed

- Published `@hashtree/worker@0.2.14`.
- Changed worker WebRTC signaling to include authenticated NIP-59 seals inside the encrypted hashtree relay envelope, so receivers derive directed signaling identity from the verified seal signer instead of an unsigned payload field.

### Added

- Added TypeScript/Rust signaling interop coverage for authenticated directed WebRTC offers in both directions.

## 0.2.8 - 2026-04-24

Changes since the previous npm package publish.

### Changed

- Published `@hashtree/collection@0.2.4`.
- Changed `CollectionWriter.reindex(...)` / `rebuild(...)` to accept async entry streams, so large consumers can rebuild derived roots directly from async storage without first materializing every canonical item in memory.

## 0.2.7 - 2026-04-23

Changes since the previous npm package publish.

### Changed

- Published `@hashtree/collection@0.2.3`.
- Changed `@hashtree/collection` search index definitions so `searchIndexes[].terms(...)` now drives writer updates, deletes, and rebuilds instead of only query-side helpers.
- Added optional query-side term reuse to `CollectionSource` by allowing readers with the original definition to pass `new CollectionSource(store, manifest, definition)` and keep `search(...)` aligned with the same custom query expansion.
- Narrowed the new `CollectionSource` query-definition argument to the query-time search shape it actually consumes, so full collection definitions remain assignable in TypeScript consumers.

## 0.2.6 - 2026-04-22

Changes since the previous npm package publish.

### Changed

- Published `@hashtree/collection@0.2.1`.
- Changed `CollectionSource.count()` to use the manifest's published `itemCount` by default and added `exactCount()` for callers that need a full `by-id` walk. This removes unnecessary whole-tree scans in large collection consumers and snapshot validators.

## 0.2.5 - 2026-04-22

Changes since the previous npm package publish.

### Added

- Added `@hashtree/index@0.1.8` with pre-tokenized `searchTerms(...)` and `searchLinksTerms(...)` helpers plus explicit `scanLimit` control, so consumers can share ranking logic while still expanding their own query terms.
- Added explicit `replace(...)` helpers to `@hashtree/collection` in both TypeScript and Rust so indexed record replacement is a first-class operation instead of an options convention.

### Changed

- Published `@hashtree/collection@0.2.0` and changed indexed overwrite semantics to fail fast when callers try to replace an existing item without supplying the previous indexed snapshot. This removes a silent stale-index footgun and pushes full rebuilds/reindexing into the explicit path for cases where the old item is unavailable.

## 0.2.4 - 2026-04-17

Changes since the previous npm package publish.

### Fixed

- Stabilized `@hashtree/worker` media reads over WebRTC by retrying transient path misses and missing chunks, honoring startup range requests more robustly, and allowing apps to pass file-size hints for media streaming.
- Fixed peer blob serving in `@hashtree/worker` so encrypted blobs are only shared with peers after they are confirmed reachable from a shared read source instead of leaking local-only cache state.
- Fixed `@hashtree/worker/client` and the underlying mesh store to clone transferred byte buffers before handing them across worker boundaries, avoiding detached-buffer corruption during media fetches.

### Improved

- Improved `@hashtree/worker` Blossom and primary-store read behavior with bounded local/read timeouts so mesh fallback can recover sooner on stalled reads.

## 0.2.2 - 2026-04-11

Changes since the previous npm package publish.

### Fixed

- Repacked `@hashtree/worker` with both `dist/` and `src/` included in the npm tarball so published consumers resolve the built entrypoints and source maps correctly.

## 0.2.1 - 2026-04-11

Changes since the previous npm package publish.

### Fixed

- Included `src/` in the published `@hashtree/worker` tarball so the distributed source maps resolve correctly in consumer builds and dev servers.
- Normalized the npm package `repository` metadata to the object form expected by the registry tooling.

## 0.2.0 - 2026-04-11

Changes since the previous npm package publish.

### Changed

- Renamed the published relay-backed worker surface from `@hashtree/worker/iris-client` and `@hashtree/worker/iris-entry` to `@hashtree/worker/relay-client` and `@hashtree/worker/relay-entry`, and renamed the exported client/types to `RelayWorkerClient`, `RelayWorkerConfig`, `RelayWorkerRequest`, and `RelayWorkerResponse`.
- Renamed the package-internal `src/iris/*` runtime tree to neutral `src/relay/*` modules so the reusable worker package no longer carries Iris-branded source paths or symbols.
- Switched runtime launch parameter lookup from `iris_htree_server` / `iris_htree_canonical` to generic `htree_server` / `htree_canonical`, while continuing to support host-provided `window.__HTREE_SERVER_URL__` and `window.__HTREE_CANONICAL_URL__`.

### Improved

- Removed the package-owned Iris Blossom defaults so consumers must provide their own upstream Blossom server policy instead of inheriting app-specific service URLs implicitly.
- Removed `wss://temp.iris.to` from the built-in relay fallback lists used for root resolution and tree-root history lookups.

## 0.1.25 - 2026-04-11

Changes since the previous npm package publish.

### Added

- Added `@hashtree/worker/iris-client` with a reusable `IrisWorkerClient` wrapper for `iris-entry` workers, including tree-root metadata lookups, tree-root subscription helpers, and media-port registration.

### Improved

- Made it possible for Iris runtime hosts such as `iris-sites` to consume the published Iris worker client instead of carrying a repo-local duplicate of the message plumbing.

## 0.1.24 - 2026-04-11

Changes since the previous npm package publish.

### Added

- Added `@hashtree/worker/worker` with `attachHashtreeWorker(...)` so apps can embed the hashtree worker protocol inside a custom worker or a dedicated `MessagePort` instead of being forced to use the package-owned worker entrypoint.

### Changed

- Changed the default `@hashtree/worker/entry` bootstrap to use the same attachable worker adapter as custom embedded workers.

## 0.1.23 - 2026-04-11

Changes since the previous npm package publish.

### Added

- Added bulk `build(...)` and `buildLinks(...)` helpers to `@hashtree/index` so callers can construct B-tree roots from unsorted key/value and key/CID iterables in one pass.

### Fixed

- Fixed `@hashtree/worker` root watches to start immediately instead of blocking client startup on the first relay resolution, and emit the first resolved root through the normal update channel when it arrives.
- Fixed the published `@hashtree/worker` package manifest to depend on released `@hashtree/*` versions instead of leaking `workspace:*` ranges to npm consumers.

### Improved

- Improved `@hashtree/worker/client` root-watch behavior so delayed initial roots no longer produce a synthetic `null` callback before the first real update.

## 0.1.22 - 2026-04-10

Changes since the previous npm package publish.

### Added

- `@hashtree/collection@0.1.1`
- `@hashtree/nostr@0.1.7`

- Added `CollectionSource.count()` and `CollectionSource.queryById(...)` so callers can enumerate `by-id` entries and perform prefix-limited ID queries without reading internal index objects directly.
- Added shared `.collection-manifest.json` helpers in `@hashtree/collection` so collection roots can publish and reload `schemaVersion`, item/projection formats, and optional schema references in a cross-runtime format.
- Added `@hashtree/nostr` event-root publication of the shared collection manifest metadata plus TS/Rust interop coverage that compares the actual published metadata payloads.

## 0.1.20 - 2026-04-10

Changes since the previous npm package publish.

### Added

- Added `createHtreeRuntime(...)` plus runtime URL helpers so Iris-compatible apps can consistently resolve the active htree, relay, and Blossom endpoints and generate `/htree/...` request URLs with per-client scoping.
- Added worker diagnostics events and client listeners so apps can observe runtime/media issues without scraping console output.

### Improved

- Improved `@hashtree/worker` Blossom reads by deduplicating concurrent fetches for the same hash and limiting cross-hash read concurrency.
- Updated the package documentation to show the intended worker bootstrap and Iris-compatible runtime pattern.

### Changed

- Removed `wss://offchain.pub` from the default relay fallback lists used by root resolution and Iris tree-root subscriptions.

## 0.1.11 - 2026-04-01

Changes since the previous npm package publish.

### Improved

- Added the `@hashtree/worker/client` export and moved `ndk`, `ndk-cache`, and `nostr-social-graph` to optional peer dependencies so apps can provide those integrations explicitly.

### Fixed

- Fixed Blossom reads in `@hashtree/worker` to fetch the hashed `.bin` payload directly, verify it, and treat the cache write as a trusted backfill instead of blocking the response path.
- Fixed media file streaming in `@hashtree/worker` to resolve requested subpaths before streaming and to clone transferred chunk buffers so browsers do not trip over detached `ArrayBuffer` state.
