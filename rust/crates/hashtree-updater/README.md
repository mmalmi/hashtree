# hashtree-updater

Release versions accept SemVer and calendar tags (`YYYY.M.D` or `YYYY.M.D.N`).
Same-day calendar revisions compare numerically: `.10` follows `.2`, and both
follow the base date. A later date follows every revision of the previous day.

Rust helpers for app updates published through hashtree.

With the `nostr-pubsub` feature, checks observe signed roots for the full update
window. Delivery that closes early or lags makes the check inconclusive;
authenticated roots remain rollback watermarks for later checks. Updater 0.2.88
requires nostr-pubsub 0.1.16 and supports Hashtree core 0.2.89.

Apps can point to either a unified Haps package reference:

```text
haps://npub1.../nostr-vpn
```

or a legacy Hashtree release tree reference:

```text
htree://npub1.../releases%2Fnostr-vpn/stable/latest
```

With `haps://<npub>/<package>[/<channel>]` (using `check_unified` or
`select_product_update_unified` / `select_product_update_with_fallback`), the
updater resolves signed Haps `kind 32267` (`haps.package-head.v1`) and
`kind 30078` (`haps.release.v1` + optional `haps/release-meta-v1`) releases
over `nostr-pubsub` and fetches public native Hashtree blocks directly through
Blossom and P2P peers (with legacy CHK `blobs/aa/bb/rest` fallback). Pure
unpacked `haps.files.v1` releases work without uploading duplicate archives.

For legacy `htree://` references, the first path segment after the `npub` is the mutable hashtree root name. Slashes
inside that root name are percent-encoded, so `releases%2Fnostr-vpn` resolves the
signed Nostr root `npub1.../releases/nostr-vpn`; the remaining segments are paths
inside the immutable release tree.

Release directories contain a `manifest.json`:

```json
{
  "schema": "hashtree.update.v1",
  "app": "nostr-vpn",
  "version": "1.2.3",
  "channel": "stable",
  "assets": [
    {
      "name": "nostr-vpn-aarch64-apple-darwin.tar.gz",
      "path": "assets/nostr-vpn-aarch64-apple-darwin.tar.gz",
      "targets": ["aarch64-apple-darwin"]
    }
  ]
}
```

The mutable root event is the update authority. Asset bytes are authenticated by
hashtree itself: the resolved root CID transitively pins every directory entry
and chunk, so reading an asset by CID already guarantees integrity. The manifest
therefore does not carry per-asset hashes or sizes. Extra binary signatures can
still be shipped as assets when an app wants them.

## Example

```rust,no_run
use hashtree_core::{HashTree, HashTreeConfig, MemoryStore};
use hashtree_resolver::nostr::{NostrResolverConfig, NostrRootResolver};
use hashtree_updater::{HashtreeUpdater, UpdateCheckOptions, UpdateRef, UpdateTarget};
use std::sync::Arc;

# async fn example() -> Result<(), Box<dyn std::error::Error>> {
let store = Arc::new(MemoryStore::new());
let tree = HashTree::new(HashTreeConfig::new(store));
let resolver = NostrRootResolver::new(NostrResolverConfig::default()).await?;
let updater = HashtreeUpdater::new(resolver, tree);

let check = updater
    .check(UpdateCheckOptions {
        reference: UpdateRef::parse("htree://npub1.../releases%2Fnostr-vpn/stable/latest")?,
        current_version: "1.1.0".to_string(),
        target: UpdateTarget::current(),
        ..UpdateCheckOptions::default()
    })
    .await?;

if check.update_available {
    let artifact = updater.download_asset(&check, None).await?;
    // App-specific code can now run an installer, unpack an archive, or hand the
    // bytes to a helper process that swaps the current executable after exit.
    println!("downloaded {} bytes", artifact.bytes.len());
}
# Ok(())
# }
```
