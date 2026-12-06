use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use anyhow::{bail, Context, Result};
use hashtree_cli::{Config, HashtreeStore};
use hashtree_core::{Cid, Hash, HashTree, HashTreeConfig, LinkType};
use serde_json::json;

#[cfg(feature = "lmdb")]
use hashtree_lmdb::{NvmeBlobCache, NvmeBlobCacheConfig};

use super::nostr_index::parse_root_text;

pub(crate) struct WarmTreeOptions {
    pub root: Option<String>,
    pub state_file: Option<PathBuf>,
    pub cache_dir: PathBuf,
    pub cache_gib: u16,
    pub max_depth: Option<usize>,
    pub wave_size: usize,
    pub max_item_kib: usize,
}

#[cfg(not(feature = "lmdb"))]
pub(crate) async fn run_warm_tree(_data_dir: &Path, _opts: WarmTreeOptions) -> Result<()> {
    bail!("storage cache warm-tree requires the `lmdb` feature");
}

#[cfg(feature = "lmdb")]
pub(crate) async fn run_warm_tree(data_dir: &Path, opts: WarmTreeOptions) -> Result<()> {
    let root_text = match (opts.root, opts.state_file) {
        (Some(root), None) => root,
        (None, Some(path)) => {
            let bytes = std::fs::read(&path)
                .with_context(|| format!("read state file {}", path.display()))?;
            let state: serde_json::Value = serde_json::from_slice(&bytes)
                .with_context(|| format!("parse state file {}", path.display()))?;
            state
                .get("root")
                .and_then(|v| v.as_str())
                .map(str::to_owned)
                .with_context(|| {
                    format!("state file {} has no string `root` field", path.display())
                })?
        }
        (Some(_), Some(_)) => bail!("specify either --root or --state-file, not both"),
        (None, None) => bail!("specify either --root <nhash> or --state-file <catchup-state.json>"),
    };
    let root_cid = parse_root_text(&root_text).context("parse warm-tree root")?;
    let wave_size = opts.wave_size.clamp(64, 524_288);
    let max_bytes = u64::from(opts.cache_gib.max(1)) * 1024 * 1024 * 1024;
    let max_item_bytes = opts.max_item_kib.max(1) * 1024;

    let config = Config::load()?;
    let store = Arc::new(
        HashtreeStore::with_options(
            data_dir,
            config.storage.s3.as_ref(),
            config.storage.max_size_gb * 1024 * 1024 * 1024,
        )
        .context("open backing storage for warm-tree")?,
    );
    let cache = Arc::new(
        NvmeBlobCache::open_or_reset(
            store.store_arc(),
            NvmeBlobCacheConfig::new(&opts.cache_dir, max_bytes)
                .with_max_item_bytes(max_item_bytes),
        )
        .context("open NVMe blob cache")?,
    );
    let tree = HashTree::new(HashTreeConfig::new(Arc::clone(&cache)));

    let started = Instant::now();
    let mut frontier: Vec<Cid> = vec![root_cid];
    let mut depth: usize = 0;
    let mut total_nodes: u64 = 0;
    let mut total_already_cached: u64 = 0;
    let mut total_fetched: u64 = 0;

    while !frontier.is_empty() {
        let level_started = Instant::now();
        // Sort the entire depth frontier by content hash so multi-wave walks
        // sweep LMDB key-space monotonically once instead of re-scanning all
        // key prefixes on every wave.
        if frontier.len() > 1 {
            frontier.sort_unstable_by_key(|cid| cid.hash);
        }
        let level_count = frontier.len();
        let mut level_cached = 0u64;
        let mut level_fetched = 0u64;
        let mut next_frontier: Vec<Cid> = Vec::new();
        let mut seen_next: HashSet<Hash> = HashSet::new();
        let descend = opts.max_depth.map(|limit| depth < limit).unwrap_or(true);

        for chunk in frontier.chunks(wave_size) {
            let hashes: Vec<Hash> = chunk.iter().map(|c| c.hash).collect();
            let cached_flags = cache
                .has_many_cached_sync(&hashes)
                .context("check cached hashes")?;
            let chunk_cached = cached_flags.iter().filter(|&&b| b).count() as u64;
            let chunk_missing = chunk.len() as u64 - chunk_cached;
            level_cached += chunk_cached;
            level_fetched += chunk_missing;

            if descend {
                let entries_batch = tree
                    .list_directories_batch(chunk, true)
                    .await
                    .with_context(|| format!("warm-tree depth {depth} list_directories_batch"))?;
                for entries in entries_batch {
                    for entry in entries {
                        if matches!(entry.link_type, LinkType::Dir | LinkType::Fanout)
                            && seen_next.insert(entry.hash)
                        {
                            next_frontier.push(Cid {
                                hash: entry.hash,
                                key: entry.key,
                            });
                        }
                    }
                }
            } else if chunk_missing > 0 {
                // At max_depth: only fetch missing nodes into cache without decoding children.
                let missing_hashes: Vec<Hash> = hashes
                    .into_iter()
                    .zip(cached_flags)
                    .filter_map(|(h, cached)| (!cached).then_some(h))
                    .collect();
                let _ = hashtree_core::Store::get_many(cache.as_ref(), &missing_hashes)
                    .await
                    .with_context(|| format!("warm-tree depth {depth} fetch"))?;
            }
        }

        total_nodes += level_count as u64;
        total_already_cached += level_cached;
        total_fetched += level_fetched;
        let stats = cache.cache_stats();
        eprintln!(
            "warm-tree depth={depth}: nodes={level_count} cached={level_cached} fetched={level_fetched} next_level={} active_mib={} warm_mib={} elapsed_ms={}",
            next_frontier.len(),
            stats.active_bytes / (1024 * 1024),
            stats.warm_bytes / (1024 * 1024),
            level_started.elapsed().as_millis(),
        );
        frontier = next_frontier;
        depth += 1;
    }

    let stats = cache.cache_stats();
    let report = json!({
        "cache_dir": opts.cache_dir,
        "depths_walked": depth,
        "total_nodes": total_nodes,
        "already_cached_nodes": total_already_cached,
        "fetched_nodes": total_fetched,
        "cache_hits": stats.hits,
        "cache_misses": stats.misses,
        "cache_writes": stats.writes,
        "cache_rotations": stats.rotations,
        "active_bytes": stats.active_bytes,
        "warm_bytes": stats.warm_bytes,
        "elapsed_ms": started.elapsed().as_millis(),
    });
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}
