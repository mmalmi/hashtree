# BitTorrent adapter & Nostr VPN exit engine

Hashtree ships a **pure-Rust BitTorrent v1/v2/hybrid engine over userspace Nostr VPN paid exits** enabled by default (zero C++ dependencies, zero root/TUN), paired with Hashtree's native pay-to-retrieve sharing (`hashtree.paid-blob/1` over FIPS). An optional native `libtorrent` 2.1 adapter remains available behind `--features bittorrent` for direct-socket BitTorrent seeding and BEP 10 `ht_pay`.

## Default Nostr VPN exit engine (`htree torrent`)

Default `htree` binaries include pure-Rust BitTorrent inspection, export, range reads, directory/file import into Hashtree, and pay-to-retrieve sharing over the Hashtree FIPS network:

```sh
# Discover and rank live Nostr VPN paid exit nodes (kind 37196 + kind 7368 ratings)
htree torrent exits

# Inspect a local .torrent offline, or fetch magnet metadata via Nostr VPN exits
htree torrent inspect collection.torrent
htree torrent inspect 'magnet:?xt=urn:btih:...' --via-nvpn

# Download a file/range or import an entire torrent tree into Hashtree via Nostr VPN exits
htree torrent get 'magnet:?xt=urn:btih:...' 0 --via-nvpn --output file.bin
htree torrent import 'magnet:?xt=urn:btih:...' --via-nvpn --publish my-release

# Hybrid bridge + pay-to-retrieve sharing on the Hashtree FIPS network (similar to web)
htree torrent import 'magnet:?xt=urn:btih:...' --via-nvpn --share-paid
htree torrent share 'magnet:?xt=urn:btih:...' --via-nvpn --paying-only

# Reclaim unspent Cashu Spilman exit channel change into htree-cashu
htree torrent reclaim
```

Userspace exit tunnels use ephemeral FIPS identities, `NVPN-FIPS-CTRL` (port 7370), Cashu Spilman channels (`output_version = 2` / protocol `"5"`, funded via `htree-cashu` or `--cashu-token`), multi-exit pooling (`--exits 2` default in auto mode, `--exit <npub>` for explicit sellers), and durable reclaim records under `<data_dir>/nvpn-exit/reclaims.json`.

## Optional native `libtorrent` feature (direct BT seeding & `ht_pay`)

The default CLI features remain `["lmdb", "git-remote-wrapper"]`. Default builds do not link C++ `libtorrent-rasterbar` or include `htree torrent seed`. Building `--features bittorrent` adds native `libtorrent` 2.1 seeding and BEP 10 `ht_pay`, without changing `htree start`.

Install libtorrent-rasterbar **2.1.x**, its development headers, a C++17 compiler and pkg-config. On macOS:

```sh
brew install libtorrent-rasterbar pkg-config
cd rust
cargo build --release -p hashtree-cli --bin htree --features bittorrent
```

The resulting optional binary requires the matching libtorrent shared library at runtime. Other platforms need libtorrent 2.1.x available through pkg-config; use `BOOST_ROOT` when Boost headers are outside the compiler search path. This is an optional native desktop/server integration, not a browser transport.

The registry release supports explicit installation with the same native prerequisites:

```sh
cargo install hashtree-cli --version 0.2.157 --locked --features bittorrent
```

Ordinary installs omit this feature. Library users can add `hashtree-bittorrent`
0.1.0 with its `libtorrent` feature independently of the CLI.

## Export and seed

Export uses an immutable `nhash` or raw blob hash. Give the torrent an explicit public name. The content must already be locally available; load it through normal hashtree tools first if necessary.

```sh
htree torrent export <nhash> --name collection --output collection.torrent
htree torrent seed <nhash> --name collection --listen 0.0.0.0:6881
```

Encrypted roots or descendants require `--allow-plaintext`. This publishes their decrypted file bytes to torrent peers. The adapter never places hashtree decryption keys or read capabilities in the torrent metadata or magnet. Without the flag, a public parent cannot silently expose an encrypted child. A keyless ciphertext blob can instead be exported as an opaque file.

Hybrid export and seeding use [Packing Standard v1.1](https://github.com/pirateface/pirateface_cli/blob/main/docs/PACKING_SPEC.md) by default. To reproduce an Iris Torrents release, use the same folder name, relative paths and file bytes. For a pinned repository, pass `--name org/repo@<commit>` with a 40-digit commit ID or its first 12 hex digits. The root becomes `org--repo@<first-12>`. This names the snapshot without fetching or verifying a remote revision.

Every hybrid uses a folder layout, even with one file. Local snapshots include all files except reserved top-level `.pad` entries. The builder sorts UTF-8 path components, chooses a piece size from 256 KiB to 256 MiB using the unpadded size, and numbers padding entries in multi-file sets. Check the selected files before sharing. Explicit `--piece-size` uses the previous layout for rebuilding existing torrents. The separate `--format v1` and `--format v2` modes retain the 256 KiB default.

`seed` pins and indexes the selected snapshot before opening its session. Existing pins and tree metadata are preserved. Stopping a seed does not unpin content. Each new immutable snapshot produces its own torrent. A snapshot consisting entirely of empty files is not a valid export; empty files inside nonempty torrents are supported.

A seed prints a magnet and its listening port and runs until Ctrl-C. `--output <file.torrent>` also saves metadata. Output files are created atomically without overwriting existing files. Seed bandwidth can be capped with `--upload-limit <bytes-per-second>`.

## Read and import

Inspecting a local torrent opens no network sockets and does not spawn the CLI background updater:

```sh
htree torrent inspect collection.torrent
htree torrent get collection.torrent 'collection/file.bin' --peer <address:port> --offset 1024 --length 4096 --output part.bin
htree torrent import collection.torrent 'collection/file.bin' --peer <address:port>
```

Use the exact listed path or file index. `get` downloads only the pieces overlapping the requested range; v1 pieces may also contain adjacent file bytes. Omit the output path to write bytes to stdout. Import streams one selected file into normal hashtree storage, encrypts it by default, pins it, and prints its real immutable CID. `--unencrypted` explicitly selects public hashtree storage. Import files individually when only a subset of a directory is needed.

`get` and `import` also accept a quoted magnet URI. Metadata is obtained from peers and checked against the magnet's infohash before exposing file information. No placeholder hashtree hashes are invented from torrent metadata. Both v1 and v2 imports compute actual hashtree hashes from verified bytes.

## Discovery and limits

All listeners bind to `127.0.0.1:0` unless explicitly overridden. Outgoing TCP peers can still be reached. For public seeding, DHT, UDP trackers or uTP outside the local machine, select a suitable interface with `--listen 0.0.0.0:0` (IPv4) or `--listen '[::]:0'` (IPv6); UDP traffic uses this socket for outgoing connections too. Choose a fixed port when other peers need a stable address. There is no automatic UPnP, NAT-PMP, local-service discovery or DNS bootstrap.

- `--peer <numeric-address:port>` provides an initial peer, including IPv6 addresses in brackets.
- `--dht --bootstrap <numeric-address:port>` enables trackerless discovery with explicit bootstrap nodes. The session retains discovery while running. Built-in DNS bootstrap and torrent-supplied bootstrap nodes are not used.
- `--trackers` permits tracker URLs from the supplied torrent or magnet. Trackers are off by default. Web seeds are not used.
- `--cache-bytes` bounds downloaded piece storage, defaulting to 64 MiB. The cache must hold at least one torrent piece. It is memory-only and disappears when the session closes.
- `--timeout` bounds each range/metadata operation, defaulting to 60 seconds. Timeouts and cancellations are errors, never evidence that content does not exist.
- `--connections`, `--upload-limit` and `--download-limit` bound network work and bandwidth.

On cache eviction, the adapter drains and replaces the torrent handle before dropping pieces, so peers never receive a stale availability bitfield. Verified cached pieces and known peers are retained across that transition. Cancellation can interrupt and resume the transition safely; incomplete pieces are fetched again. Range reads keep useful peer connections open between requests. Concurrent reads share a serialized session and its verified piece cache.

The piece cache limit excludes libtorrent metadata/network buffers and the caller's returned range. Seeding reuses up to four 2 MiB plaintext windows to avoid re-reading/decrypting a large hashtree chunk for every 16 KiB peer request. Metadata and individual reads are limited to 16 MiB, piece sizes to 16 KiB–16 MiB, file count to 100,000 (including torrent padding), and piece count to 1,000,000. Symlink torrents and unsafe or non-UTF-8 paths are rejected. These limits are deliberate resource bounds.

## Paid retrieval (BEP 10 `ht_pay`)

Paid BitTorrent interoperability is opt-in on both the seeder and the downloader and reuses `PaidSeller`, `PaidBuyer`, spending caps (`ClientPolicy`, `SpendingLimit`/`LimitedWallet`), and the unmodified `hashtree-paid-retrieval` bencode payment messages (`Request`/`Reply`). Torrents, infohashes, and the free transfer path remain unchanged: ordinary v1, v2, and hybrid clients continue to interoperate without payment messages.

### Wire behavior and security properties

- **Opt-in BEP 10 negotiation**: Paid sessions advertise `m["ht_pay"]` in the BEP 10 extended handshake. Payment frames are sent only after the remote peer advertises `ht_pay`, using the extension id chosen by that peer. Free sessions do not advertise or send `ht_pay`.
- **Protected payment channel**: Before any bearer `AccountId` or Cashu token crosses TCP, buyer and seller run a forward-secret, seller-authenticated X25519 (`ee + es`) + HKDF-SHA256 + AES-256-GCM handshake inside `ht_pay` extended messages. The transcript and AEAD associated data bind the channel to the torrent's canonical infohash(es) and the seller's static X25519 key (`SellerIdentity` / `SellerPublicKey`), with strictly monotonic per-direction sequence numbers.
- **Zero grace for strangers**: BitTorrent peers are not authenticated by peer id alone. `PaidSeedConfig` rejects non-zero `grace_msat`, `PaidSeller::charge` is always invoked with `peer = None`, and `htree torrent seed --paid` always forces `grace_msat = 0` even if `[paid_retrieval.provider]` configures grace for authenticated FIPS peers.
- **Per-unit gating after unchoking**: Paid seeders start with zero upload slots (`unchoke_slots_limit = 0`, `allowed_fast_set_size = 0`, local peer class unchoke-slot bypass disabled). By default (`paying_only = true`), unpaid and legacy peers stay choked. With `--allow-free-peers` (`with_paying_only(false)`), legacy peers without `ht_pay` are unchoked and served freely while `ht_pay` peers stay gated. Authorizing a purchased piece or block records its exact coordinates on that connection and unchokes the peer, yet the libtorrent plugin continues gating every incoming native `request` and rejects unpurchased pieces/blocks with BEP 6 `reject_request`.
- **Native transfer and attribution**: Actual payload bytes travel in standard BitTorrent `request` and `piece` messages. Buyers try free peers with the piece first before spending.
  - **v1 (and hybrid by default)**: Purchases one complete v1 piece from a single seller, verifies SHA-1 against the torrent metadata, and attributes the debit (or hash failure and loss blocking) unambiguously to that seller.
  - **v2 (and hybrid with `--prefer-v2-blocks`)**: Purchases individual verified 16 KiB BEP 52 leaf blocks (or shorter final file tail blocks) verified by SHA-256. The expected leaf hash is authenticated *before paying* from the file's trusted `pieces root` (single-block files `<= 16 KiB`), verified `piece layers` (`piece_length == 16 KiB`), or an on-demand BEP 52 Merkle proof verified against `pieces root` (including `piece_length > 16 KiB` and v2 magnets without piece layers).
- **Retry with one debit**: Lost `Paid` replies recover through `PaidBuyer` payment-id idempotency; lost `Allow` replies recover through `PaidSeller`'s redelivery window without a second debit.

### Explicit supported formats and limitations

- **Supported**: v1 whole-piece paid transfer, v2 16 KiB verified-leaf paid transfer (from `.torrent` files or v2 magnets), hybrid torrents (v1 whole-piece by default, or v2 verified-leaf via `--prefer-v2-blocks`), mixed swarms with ordinary free clients, seller key pinning (`--seller-key`), and persistent per-seller accounts/ledgers/spending limits.
- **Limitations**:
  - `ht_pay` implements gate-mode authorization for native BitTorrent `request`/`piece` transfers; it does not serve arbitrary non-torrent hashtree blobs over `ht_pay`.
  - A paid v1 piece is bought as one whole piece from one seller rather than striped across sellers, so SHA-1 failure attributes cleanly.
  - v2 verified-leaf purchases require an authenticated `pieces root` in torrent/magnet metadata and a `ht_pay` seller able to serve BEP 52 Merkle proofs when `piece_length > 16 KiB` or piece layers are absent.
  - Paid BitTorrent state (`bittorrent-seller.key` mode `0600`, `bittorrent-ledger/`, `bittorrent-accounts/`, `bittorrent-spent`) is stored under `<data_dir>/paid-retrieval/` separately from the daemon's FIPS/HTTP paid-retrieval ledger and accounts; CLI invocations require the `htree-cashu` wallet helper (library callers may inject any `RetrievalWallet` / `PaymentReceiver`).

### Paid CLI usage

Seed a local snapshot for `ht_pay` buyers only (prints the magnet on stdout and `Seller key: <64-hex>` plus listening port on stderr):

```sh
htree torrent seed <nhash> --name collection --allow-plaintext --listen 127.0.0.1:6881 \
  --paid --mint https://mint.example --price-msat 1 --price-per-bytes 10240 --min-price-msat 10
```

Add `--allow-free-peers` to serve ordinary non-`ht_pay` BitTorrent clients freely on the same seeder while `ht_pay` peers negotiate and pay.

Download a range or import a file with opt-in payment, seller key pinning, and explicit spending caps:

```sh
htree torrent get collection.torrent 'collection/file.bin' --peer 127.0.0.1:6881 \
  --offset 0 --length 65536 --output part.bin \
  --pay --seller-key <64-hex-seller-key> --mint https://mint.example \
  --topup-sat 10 --max-prepaid-msat 21000 --spending-limit-sat 100

htree torrent import collection.torrent 'collection/file.bin' --peer 127.0.0.1:6881 \
  --pay --seller-key <64-hex-seller-key> --prefer-v2-blocks
```

Without `--paid` or `--pay`, `htree torrent seed`, `get`, and `import` behave identically to the free adapter.

## Library integration

The bridge exchanges standard torrent pieces with ordinary clients and implements the opt-in BEP 10 `ht_pay` extension described in the [paid retrieval design](paid-retrieval.md#bittorrent-interoperability).

`hashtree-bittorrent` has no default features. Enable its `libtorrent` feature to use `Metadata`, `Torrent`, `Seed`, `TorrentRoute`, and the paid entry points (`Seed::start_paid`, `Torrent::open_paid`, `Torrent::magnet_paid`, `PaidSeedConfig`, `PaidClientConfig`, `PaidPeerStats`, `SellerIdentity`, `SellerPublicKey`). `Snapshot` validates hashtree content and plaintext-export permission independently of the native engine.

`TorrentRoute` implements the existing opaque `BlobRoute` interface. Applications explicitly supply `BlobMapping` entries from a hashtree hash to a torrent file/range and register the route alongside other providers. Every returned range must match the requested hashtree SHA-256, in addition to libtorrent's piece verification. Absent mappings return `NoResult`; network failures and expired deadlines return errors. No daemon route is registered automatically, and public HTTP behavior is unchanged.

The adapter does not discover arbitrary hashtree hashes in the BitTorrent DHT. Nor are torrent infohashes, v2 file roots and hashtree roots interchangeable. The source mapping is necessary even though v2 uses SHA-256.

## Verification

The optional gate is `rust/scripts/test_bittorrent_adapter.sh`. It requires the libtorrent Python binding for the separate ordinary-client fixture; select its interpreter with `HASHTREE_BITTORRENT_PYTHON`.

Tests use local peers and servers and cover all three torrent formats in both directions, nested directories, empty files, cross-piece/file boundaries, byte-range selectivity, bounded-cache eviction and re-fetching, magnets, normal encrypted hashtree materialization, SHA-256 rejection, timeout/cancellation recovery, encrypted-descendant consent, corrupted/missing source blobs, and feature-gated CLI parsing. Embedded tracker and web-seed URLs stay inactive by default; a positive control checks explicit tracker activation. The ordinary-client fixture uses libtorrent's filesystem storage independently of the adapter's custom storage.

The command-line integration gate additionally exercises export, seed, range get and pinned import against fresh local stores. It verifies output-file preservation and rejection of accidental plaintext export. Default dependency-tree and command-parsing checks prove the adapter remains opt-in.

Paid BitTorrent verification (`tests/paid.rs`, `src/paid/wire_tests.rs`, and CLI `torrent_paid` tests) runs real loopback swarms with a test mint/wallet (`FakeMint`/`FakeWallet`/`FakeReceiver`) covering:

- Mixed loopback swarm: two `ht_pay` peers negotiate, transfer, and SHA-1 verify a paid v1 piece, drop a `Paid` reply over a live TCP proxy and recover with a single wallet debit, and a stock Python libtorrent client completes a free transfer concurrently without payment messages.
- Paid-only seeding (`paying_only = true`) leaving legacy peers choked while paid buyers succeed.
- Adversarial wire checks on live TCP sockets: zero `unchoke` before authorization, per-piece gating even after unchoking (unpurchased piece rejected with BEP 6 `reject_request`), mismatched hash binding rejected without charge, bearer `AccountId`/Cashu tokens never appearing in plaintext on TCP, corrupt paid bytes rejected and blocking the cheating seller, and forged v2 Merkle proofs rejected before paying.
- v2 and hybrid verified-leaf 16 KiB block purchases (multi-block Merkle proofs, single-block `pieces root`, 16 KiB piece layer, v2 magnets without piece layers, hybrid v1 and `--prefer-v2-blocks` modes).
- Zero-grace enforcement, seller key pinning, `max_tariff` and `SpendingLimit` caps, free-first peer preference, lost `Allow` reply redelivery with one debit, and `FileAccountStore` persistence across restarts.
