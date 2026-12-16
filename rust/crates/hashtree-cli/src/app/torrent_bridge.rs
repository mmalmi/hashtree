//! Hashtree/FIPS-first torrent discovery, trustless verification, and NIP-35 bridging for `htree torrent`.

use std::{collections::HashSet, io::Write, path::Path, sync::Arc, time::Duration};

use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use futures::stream::{self, TryStreamExt};
use hashtree_bittorrent::{
    build_nip35_hint_tags, encode_v1_edge_blob, fetch_verified_v1_info, fetch_verified_v2_info,
    is_magnet_or_infohash, materialize_v2_all_to_hashtree, materialize_v2_file_to_hashtree,
    parse_magnet, parse_nip35_hint_tags, parse_torrent_bytes, rank_and_filter_hints,
    read_v2_file_range, read_verified_v1_file_range, sha256_bytes, store_v1_info,
    store_v2_file_from_snapshot, store_v2_info, store_v2_torrent_from_cid, verify_v1_first_piece,
    HintTrustSignal, PureMetadata, Snapshot, TorrentFileHint, TorrentHint, V1MirrorSource,
    DEFAULT_MAX_HINT_CANDIDATES, MAX_TORRENT_FILE_BYTES,
};
use hashtree_cli::{
    config::{ensure_keys, Config},
    socialgraph::{open_social_graph_store, SocialGraphBackend, SocialGraphStore},
    FetchConfig, Fetcher, HashtreeStore,
};
use hashtree_core::{
    nhash_decode, nhash_encode, nhash_encode_full, to_hex, Cid, DirEntry, Hash, HashTree,
    HashTreeConfig, LinkType, NHashData, Store, StoreError,
};
use nostr::{Alphabet, EventBuilder, Filter, Kind, SingleLetterTag, Tag};
use std::io::Read as _;

const NIP35_TORRENT_KIND: u16 = 2003;
const HINT_RELAY_TIMEOUT: Duration = Duration::from_secs(4);
/// Must exceed the daemon's default free-FIPS query timeout (5.5s) so local
/// `htree torrent` reads wait for paid/peer-credit fallback routes to complete.
const BLOB_FETCH_TIMEOUT: Duration = Duration::from_secs(12);

/// Read-through `Store` checking local `HashtreeStore` first, then the local `htree` daemon
/// (which serves FIPS mesh + paid retrieval blobs) and configured Blossom read servers.
pub(crate) struct ReadThroughStore {
    local: Arc<HashtreeStore>,
    fetcher: Option<Fetcher>,
}

impl ReadThroughStore {
    pub(crate) fn new(local: Arc<HashtreeStore>, remote_enabled: bool) -> Self {
        let fetcher = if remote_enabled {
            let f = Fetcher::new(FetchConfig {
                blossom_timeout: BLOB_FETCH_TIMEOUT,
            });
            if f.blossom().read_servers().is_empty() {
                None
            } else {
                Some(f)
            }
        } else {
            None
        };
        Self { local, fetcher }
    }
}

#[async_trait]
impl Store for ReadThroughStore {
    async fn put(&self, hash: Hash, data: Vec<u8>) -> Result<bool, StoreError> {
        self.local.store_arc().put(hash, data).await
    }

    async fn get(&self, hash: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        if let Some(bytes) = self.local.store_arc().get(hash).await? {
            return Ok(Some(bytes));
        }
        let Some(ref fetcher) = self.fetcher else {
            return Ok(None);
        };
        match fetcher.fetch_chunk(&to_hex(hash)).await {
            Ok(bytes) => {
                if &sha256_bytes(&bytes) != hash {
                    return Ok(None);
                }
                let _ = self.local.put_cached_blob(&bytes);
                Ok(Some(bytes))
            }
            Err(_) => Ok(None),
        }
    }

    async fn has(&self, hash: &Hash) -> Result<bool, StoreError> {
        self.local.store_arc().has(hash).await
    }

    async fn delete(&self, hash: &Hash) -> Result<bool, StoreError> {
        self.local.store_arc().delete(hash).await
    }
}

pub(crate) struct BridgeIndexResult {
    pub btinfo_sha256: Option<[u8; 32]>,
    pub edge_blob_sha256: Option<[u8; 32]>,
    pub v2_indexed: bool,
}

/// Format a `Cid` as a canonical `nhash1...` string (including decrypt key when encrypted).
pub(crate) fn encode_cid_nhash(cid: &Cid) -> Result<String> {
    if let Some(key) = cid.key {
        Ok(nhash_encode_full(&NHashData {
            hash: cid.hash,
            decrypt_key: Some(key),
        })?)
    } else {
        Ok(nhash_encode(&cid.hash)?)
    }
}

/// Populate local deterministic BEP 52 v2 raw blobs (for v2/hybrid) or `btinfo` + optional
/// boundary `edge_blob` (for v1) after importing or exporting a torrent.
pub(crate) async fn index_bridge_after_import(
    store: Arc<HashtreeStore>,
    meta: &PureMetadata,
    cid: &Cid,
    single_file_index: Option<usize>,
    v1_edge_bytes: Option<(Vec<u8>, Vec<u8>)>,
    allow_plaintext: bool,
) -> Result<BridgeIndexResult> {
    let raw_store = store.store_arc();
    if meta.is_v2_or_hybrid() {
        let info_hash = store_v2_info(raw_store.as_ref(), meta).await?;
        if let Some(fidx) = single_file_index {
            let file = meta.file(fidx)?;
            if file.length > 0 {
                let leaf_name = file.path.rsplit('/').next().unwrap_or(&file.path);
                let snap =
                    Snapshot::new(raw_store.clone(), cid.clone(), leaf_name, allow_plaintext)
                        .await?;
                store_v2_file_from_snapshot(raw_store.as_ref(), &snap, 0, file.pieces_root).await?;
            }
        } else {
            store_v2_torrent_from_cid(raw_store, cid, meta, allow_plaintext).await?;
        }
        return Ok(BridgeIndexResult {
            btinfo_sha256: Some(info_hash),
            edge_blob_sha256: None,
            v2_indexed: true,
        });
    }

    let btinfo_hash = store_v1_info(raw_store.as_ref(), meta).await?;
    let edge_hash = if let Some((prefix, suffix)) = v1_edge_bytes {
        if !prefix.is_empty() || !suffix.is_empty() {
            let blob = encode_v1_edge_blob(&prefix, &suffix)?;
            let h = sha256_bytes(&blob);
            raw_store.put(h, blob).await?;
            Some(h)
        } else {
            None
        }
    } else {
        None
    };

    Ok(BridgeIndexResult {
        btinfo_sha256: Some(btinfo_hash),
        edge_blob_sha256: edge_hash,
        v2_indexed: false,
    })
}

/// Publish an interoperable NIP-35 `kind: 2003` event announcing a torrent and its Hashtree
/// mirror (`x`, `btmh`, `btinfo`, `htree:<nhash>`, or partial `htree-file`).
pub(crate) async fn publish_nip35_announcement(
    meta: &PureMetadata,
    cid: &Cid,
    single_file_index: Option<usize>,
    indexed: &BridgeIndexResult,
) -> Result<usize> {
    let config = Config::load().unwrap_or_default();
    if config.nostr.relays.is_empty() {
        bail!("No Nostr relays configured; cannot publish NIP-35 announcement");
    }
    let (keys, _) = ensure_keys()?;
    let nhash = encode_cid_nhash(cid)?;

    let (root_nhash, file_hints) = if let Some(fidx) = single_file_index {
        let f = meta.file(fidx)?;
        let rel = f
            .path
            .strip_prefix(&format!("{}/", meta.name))
            .unwrap_or(&f.path);
        (
            None,
            vec![TorrentFileHint {
                path: rel.to_string(),
                nhash,
                size: f.length,
                edge_blob_sha256: indexed.edge_blob_sha256,
            }],
        )
    } else {
        (Some(nhash), Vec::new())
    };

    let raw_tags = build_nip35_hint_tags(
        meta,
        indexed.btinfo_sha256,
        root_nhash.as_deref(),
        &file_hints,
    );
    let mut nostr_tags = Vec::with_capacity(raw_tags.len());
    for t in raw_tags {
        if let Ok(parsed) = Tag::parse(t) {
            nostr_tags.push(parsed);
        }
    }
    let event = EventBuilder::new(Kind::Custom(NIP35_TORRENT_KIND), "")
        .tags(nostr_tags)
        .sign_with_keys(&keys)
        .context("Failed to sign NIP-35 kind:2003 event")?;

    let client = nostr_sdk::Client::default();
    let mut added = 0usize;
    for url in &config.nostr.relays {
        if client.add_relay(url).await.is_ok() {
            added += 1;
        }
    }
    if added == 0 {
        bail!("No valid Nostr relays configured for NIP-35 publish");
    }
    client.connect().await;
    let output = tokio::time::timeout(Duration::from_secs(6), client.send_event(&event)).await;
    let _ = client.disconnect().await;
    match output {
        Ok(Ok(res)) => Ok(res.success.len()),
        Ok(Err(e)) => bail!("Failed publishing NIP-35 event: {e}"),
        Err(_) => bail!("Timed out publishing NIP-35 event"),
    }
}

fn open_optional_social_graph(data_dir: &Path) -> Option<Arc<SocialGraphStore>> {
    if !data_dir.join("socialgraph").exists() {
        return None;
    }
    open_social_graph_store(data_dir).ok()
}

fn score_pubkey_wot(graph: Option<&SocialGraphStore>, pk: &[u8; 32]) -> HintTrustSignal {
    let Some(g) = graph else {
        return HintTrustSignal::default();
    };
    if g.is_overmuted_user(pk, 1.0).unwrap_or(false) {
        return HintTrustSignal {
            wot_score: -10,
            connected_fips_peer: false,
        };
    }
    let score = match g.follow_distance(pk).ok().flatten() {
        Some(0) => 10,
        Some(1) => 6,
        Some(2) => 3,
        Some(3) => 1,
        _ => 0,
    };
    HintTrustSignal {
        wot_score: score,
        connected_fips_peer: false,
    }
}

async fn query_nip35_hints(relays: &[String], btih: [u8; 20]) -> Vec<TorrentHint> {
    if relays.is_empty() {
        return Vec::new();
    }
    let client = nostr_sdk::Client::default();
    let mut added = 0usize;
    for url in relays {
        if client.add_relay(url).await.is_ok() {
            added += 1;
        }
    }
    if added == 0 {
        return Vec::new();
    }
    client.connect().await;
    let filter = Filter::new()
        .kind(Kind::Custom(NIP35_TORRENT_KIND))
        .custom_tag(SingleLetterTag::lowercase(Alphabet::X), hex::encode(btih))
        .limit(40);
    let events = client
        .fetch_events(filter, HINT_RELAY_TIMEOUT)
        .await
        .ok()
        .map(|set| set.into_iter().collect::<Vec<_>>())
        .unwrap_or_default();
    let _ = client.disconnect().await;

    let mut hints = Vec::new();
    for ev in events {
        if ev.kind != Kind::Custom(NIP35_TORRENT_KIND) {
            continue;
        }
        if ev.content.len() > 64 * 1024 || ev.tags.len() > 2048 {
            continue;
        }
        if ev.verify().is_err() {
            continue;
        }
        let raw_tags: Vec<Vec<String>> = ev.tags.iter().map(|t| t.as_slice().to_vec()).collect();
        let eid: [u8; 32] = ev.id.to_bytes();
        let pk: [u8; 32] = ev.pubkey.to_bytes();
        if let Some(hint) = parse_nip35_hint_tags(eid, pk, ev.created_at.as_secs(), &raw_tags) {
            if hint.info_hash_v1 == btih {
                hints.push(hint);
            }
        }
    }
    hints
}

fn read_local_torrent_file(path: &Path) -> Result<PureMetadata> {
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(MAX_TORRENT_FILE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    Ok(parse_torrent_bytes(&bytes)?)
}

fn parse_source_hashes(
    source: &str,
) -> Result<(Option<PureMetadata>, Option<[u8; 20]>, Option<[u8; 32]>)> {
    if is_magnet_or_infohash(source) {
        let m = parse_magnet(source)?;
        Ok((None, m.info_hash_v1, m.info_hash_v2))
    } else {
        let meta = read_local_torrent_file(Path::new(source))?;
        let v1 = meta.info_hash_v1;
        let v2 = meta.info_hash_v2;
        Ok((Some(meta), v1, v2))
    }
}

fn resolve_file_index_by_name_or_num(metadata: &PureMetadata, input: &str) -> Result<usize> {
    if let Some(file) = metadata.files.iter().find(|f| f.path == input) {
        return Ok(file.index);
    }
    let strip_prefix = format!("{}/", metadata.name);
    if let Some(file) = metadata
        .files
        .iter()
        .find(|f| f.path.strip_prefix(&strip_prefix).unwrap_or(&f.path) == input)
    {
        return Ok(file.index);
    }
    let index: usize = input
        .parse()
        .context("file must be an exact torrent path or index")?;
    metadata.file(index)?;
    Ok(index)
}

fn decode_nhash_to_cid(nh: &str) -> Option<Cid> {
    let d = nhash_decode(nh).ok()?;
    Some(Cid {
        hash: d.hash,
        key: d.decrypt_key,
    })
}

fn pick_v1_source_for_file(
    meta: &PureMetadata,
    file_index: usize,
    hint: &TorrentHint,
) -> Option<V1MirrorSource> {
    let file = meta.files.get(file_index)?;
    let rel = file
        .path
        .strip_prefix(&format!("{}/", meta.name))
        .unwrap_or(&file.path);
    if let Some(fh) = hint
        .file_hints
        .iter()
        .find(|fh| (fh.path == rel || fh.path == file.path) && fh.size == file.length)
    {
        if let Some(file_cid) = decode_nhash_to_cid(&fh.nhash) {
            return Some(V1MirrorSource::SingleFile {
                file_cid,
                edge_blob_sha256: fh.edge_blob_sha256,
            });
        }
    }
    if let Some(ref nh) = hint.root_nhash {
        if let Some(root_cid) = decode_nhash_to_cid(nh) {
            return Some(V1MirrorSource::FullTree { root_cid });
        }
    }
    None
}

async fn resolve_v1_ranked_hints(
    data_dir: &Path,
    btih: [u8; 20],
    remote_enabled: bool,
) -> Vec<TorrentHint> {
    if !remote_enabled {
        return Vec::new();
    }
    let config = Config::load().unwrap_or_default();
    let raw = query_nip35_hints(&config.nostr.relays, btih).await;
    if raw.is_empty() {
        return Vec::new();
    }
    let graph = open_optional_social_graph(data_dir);
    rank_and_filter_hints(
        &raw,
        |pk| score_pubkey_wot(graph.as_deref(), pk),
        &HashSet::new(),
        &HashSet::new(),
        DEFAULT_MAX_HINT_CANDIDATES,
    )
}

/// Try to inspect a magnet (or `.torrent`) over Hashtree/FIPS before falling back to BitTorrent.
pub(crate) async fn try_hashtree_inspect(
    data_dir: &Path,
    source: &str,
    remote_enabled: bool,
) -> Result<Option<PureMetadata>> {
    let (local_meta, v1_opt, v2_opt) = parse_source_hashes(source)?;
    if let Some(meta) = local_meta {
        return Ok(Some(meta));
    }
    let store = Arc::new(HashtreeStore::new(data_dir)?);
    let rt_store = Arc::new(ReadThroughStore::new(store, remote_enabled));

    // 1. v2 or hybrid magnet -> deterministic raw blob fetch at `info_hash_v2` (zero relays!).
    if let Some(v2) = v2_opt {
        if let Ok(Some(meta)) = fetch_verified_v2_info(rt_store.as_ref(), v2).await {
            return Ok(Some(meta));
        }
    }

    // 2. v1-only magnet -> WoT-ranked NIP-35 hints with verified `SHA1(btinfo) == btih`.
    if let Some(btih) = v1_opt {
        let hints = resolve_v1_ranked_hints(data_dir, btih, remote_enabled).await;
        for hint in hints {
            let Some(btinfo) = hint.btinfo_sha256 else {
                continue;
            };
            if let Ok(Some(meta)) = fetch_verified_v1_info(rt_store.as_ref(), btih, btinfo).await {
                return Ok(Some(meta));
            }
        }
    }

    Ok(None)
}

async fn write_v2_range_to_sink<S: Store>(
    store: &S,
    pieces_root: [u8; 32],
    file_length: u64,
    mut offset: u64,
    mut length: u64,
    out: &mut impl Write,
) -> Result<bool> {
    if length == 0 {
        return Ok(true);
    }
    // Probe first chunk before writing anything to stdout/file so clean misses can fall back.
    let first_len = length.min(2 * 1024 * 1024);
    let Some(first) = read_v2_file_range(
        store,
        pieces_root,
        file_length,
        offset,
        offset + first_len - 1,
    )
    .await?
    else {
        return Ok(false);
    };
    out.write_all(&first)?;
    offset += first_len;
    length -= first_len;

    while length > 0 {
        let take = length.min(2 * 1024 * 1024);
        let Some(bytes) =
            read_v2_file_range(store, pieces_root, file_length, offset, offset + take - 1).await?
        else {
            return Ok(false);
        };
        out.write_all(&bytes)?;
        offset += take;
        length -= take;
    }
    Ok(true)
}

async fn write_v1_range_to_sink<S: Store>(
    store: Arc<S>,
    meta: &PureMetadata,
    file_index: usize,
    source: &V1MirrorSource,
    mut offset: u64,
    mut length: u64,
    out: &mut impl Write,
) -> Result<bool> {
    if length == 0 {
        return Ok(true);
    }
    while length > 0 {
        let take = length.min(2 * 1024 * 1024);
        let Some(bytes) = read_verified_v1_file_range(
            store.clone(),
            meta,
            file_index,
            source,
            offset,
            offset + take - 1,
        )
        .await?
        else {
            return Ok(false);
        };
        out.write_all(&bytes)?;
        offset += take;
        length -= take;
    }
    Ok(true)
}

/// Try to fulfill `htree torrent get` directly from verified Hashtree/FIPS blobs.
/// Returns `Ok(true)` if completely satisfied and written to `output` (or stdout),
/// `Ok(false)` on a clean miss so caller falls back to BitTorrent.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn try_hashtree_get(
    data_dir: &Path,
    source: &str,
    file_arg: &str,
    offset: u64,
    length_opt: Option<u64>,
    output: Option<&Path>,
    remote_enabled: bool,
) -> Result<bool> {
    let (local_meta, v1_opt, v2_opt) = parse_source_hashes(source)?;
    let store = Arc::new(HashtreeStore::new(data_dir)?);
    let rt_store = Arc::new(ReadThroughStore::new(store, remote_enabled));

    // Resolve v2/hybrid metadata (either local `.torrent` or deterministic `info_hash_v2` blob)
    let mut v2_meta = local_meta.as_ref().filter(|m| m.is_v2_or_hybrid()).cloned();
    if v2_meta.is_none() {
        if let Some(v2) = v2_opt {
            if let Ok(Some(m)) = fetch_verified_v2_info(rt_store.as_ref(), v2).await {
                if m.is_v2_or_hybrid() {
                    v2_meta = Some(m);
                }
            }
        }
    }

    if let Some(ref meta) = v2_meta {
        let index = resolve_file_index_by_name_or_num(meta, file_arg)?;
        let f = meta.file(index)?;
        let length = length_opt.unwrap_or_else(|| f.length.saturating_sub(offset));
        if offset > f.length || length > f.length - offset {
            bail!("range exceeds file size");
        }
        if let Some(root) = f.pieces_root {
            // Buffer into temp file when writing to file, or buffer small first chunk before stdout.
            if let Some(out_path) = output {
                let parent = out_path
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or(Path::new("."));
                let mut temp = tempfile::NamedTempFile::new_in(parent)?;
                let ok = write_v2_range_to_sink(
                    rt_store.as_ref(),
                    root,
                    f.length,
                    offset,
                    length,
                    temp.as_file_mut(),
                )
                .await
                .unwrap_or(false);
                if ok {
                    temp.as_file().sync_all()?;
                    temp.persist_noclobber(out_path)
                        .map_err(|e| e.error)
                        .context("output already exists or could not be saved")?;
                    eprintln!("Served verified BEP 52 v2 content from Hashtree.");
                    return Ok(true);
                }
            } else {
                // Verify all requested chunks into temp buffer or stream if complete
                let mut buf = Vec::new();
                let ok = write_v2_range_to_sink(
                    rt_store.as_ref(),
                    root,
                    f.length,
                    offset,
                    length,
                    &mut buf,
                )
                .await
                .unwrap_or(false);
                if ok {
                    let mut stdout = std::io::stdout().lock();
                    stdout.write_all(&buf)?;
                    stdout.flush()?;
                    return Ok(true);
                }
            }
        }
    }

    // v1-only (or v2 fallback via NIP-35 hints)
    let Some(btih) = v1_opt else {
        return Ok(false);
    };
    let hints = resolve_v1_ranked_hints(data_dir, btih, remote_enabled).await;
    for hint in hints {
        let meta = if let Some(ref lm) = local_meta {
            lm.clone()
        } else if let Some(btinfo) = hint.btinfo_sha256 {
            match fetch_verified_v1_info(rt_store.as_ref(), btih, btinfo).await {
                Ok(Some(m)) => m,
                _ => continue,
            }
        } else {
            continue;
        };

        let Ok(index) = resolve_file_index_by_name_or_num(&meta, file_arg) else {
            continue;
        };
        let f = meta.file(index)?;
        let length = length_opt.unwrap_or_else(|| f.length.saturating_sub(offset));
        if offset > f.length || length > f.length - offset {
            bail!("range exceeds file size");
        }

        // Hybrid auto-upgrade: if a v1-only magnet's verified `btinfo` turns out to be hybrid!
        if meta.is_v2_or_hybrid() {
            if let Some(root) = f.pieces_root {
                let mut buf = Vec::new();
                if write_v2_range_to_sink(
                    rt_store.as_ref(),
                    root,
                    f.length,
                    offset,
                    length,
                    &mut buf,
                )
                .await
                .unwrap_or(false)
                {
                    if let Some(out_path) = output {
                        let parent = out_path
                            .parent()
                            .filter(|p| !p.as_os_str().is_empty())
                            .unwrap_or(Path::new("."));
                        let mut temp = tempfile::NamedTempFile::new_in(parent)?;
                        temp.write_all(&buf)?;
                        temp.as_file().sync_all()?;
                        temp.persist_noclobber(out_path)
                            .map_err(|e| e.error)
                            .context("output already exists or could not be saved")?;
                    } else {
                        let mut stdout = std::io::stdout().lock();
                        stdout.write_all(&buf)?;
                        stdout.flush()?;
                    }
                    eprintln!("Auto-upgraded hybrid torrent and served verified BEP 52 v2 content from Hashtree.");
                    return Ok(true);
                }
            }
        }

        let Some(v1_src) = pick_v1_source_for_file(&meta, index, &hint) else {
            continue;
        };
        if !verify_v1_first_piece(rt_store.clone(), &meta, index, &v1_src)
            .await
            .unwrap_or(false)
        {
            continue;
        }
        if let Some(out_path) = output {
            let parent = out_path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            let mut temp = tempfile::NamedTempFile::new_in(parent)?;
            let ok = write_v1_range_to_sink(
                rt_store.clone(),
                &meta,
                index,
                &v1_src,
                offset,
                length,
                temp.as_file_mut(),
            )
            .await
            .unwrap_or(false);
            if ok {
                temp.as_file().sync_all()?;
                temp.persist_noclobber(out_path)
                    .map_err(|e| e.error)
                    .context("output already exists or could not be saved")?;
                eprintln!("Served SHA-1 verified v1 mirror from Hashtree.");
                return Ok(true);
            }
        } else {
            let mut buf = Vec::new();
            let ok = write_v1_range_to_sink(
                rt_store.clone(),
                &meta,
                index,
                &v1_src,
                offset,
                length,
                &mut buf,
            )
            .await
            .unwrap_or(false);
            if ok {
                let mut stdout = std::io::stdout().lock();
                stdout.write_all(&buf)?;
                stdout.flush()?;
                return Ok(true);
            }
        }
    }

    Ok(false)
}

async fn materialize_verified_v1_file_into<R: Store + Send + Sync + 'static, W: Store>(
    read_store: Arc<R>,
    meta: PureMetadata,
    file_index: usize,
    source: V1MirrorSource,
    tree: &HashTree<W>,
) -> Result<Option<(Cid, u64)>> {
    let f_len = meta.file(file_index)?.length;
    if f_len == 0 {
        let (cid, size) = tree.put_file(&[]).await?;
        return Ok(Some((cid, size)));
    }
    if !verify_v1_first_piece(read_store.clone(), &meta, file_index, &source)
        .await
        .unwrap_or(false)
    {
        return Ok(None);
    }
    let chunk_size: u64 = 1024 * 1024;
    let failed_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let failed_clone = failed_flag.clone();
    let s = stream::try_unfold(0u64, move |offset| {
        let store = read_store.clone();
        let meta = meta.clone();
        let source = source.clone();
        let failed = failed_clone.clone();
        async move {
            if offset >= f_len {
                return Ok::<_, std::io::Error>(None);
            }
            let end = (offset + chunk_size - 1).min(f_len - 1);
            match read_verified_v1_file_range(store, &meta, file_index, &source, offset, end).await
            {
                Ok(Some(bytes)) => Ok(Some((bytes, end + 1))),
                _ => {
                    failed.store(true, std::sync::atomic::Ordering::Relaxed);
                    Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "v1 piece missing or failed SHA-1 verification",
                    ))
                }
            }
        }
    })
    .into_async_read();
    futures::pin_mut!(s);
    match tree.put_stream(s).await {
        Ok((cid, size)) => Ok(Some((cid, size))),
        Err(_) if failed_flag.load(std::sync::atomic::Ordering::Relaxed) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

async fn materialize_verified_v1_all_into<R: Store + Send + Sync + 'static, W: Store>(
    read_store: Arc<R>,
    meta: &PureMetadata,
    root_cid: Cid,
    tree: &HashTree<W>,
) -> Result<Option<(Cid, u64)>> {
    let source = V1MirrorSource::FullTree { root_cid };
    if !meta.is_multi_file && meta.files.len() == 1 {
        return materialize_verified_v1_file_into(read_store, meta.clone(), 0, source, tree).await;
    }
    let mut entries = Vec::new();
    let mut total = 0u64;
    let strip_prefix = format!("{}/", meta.name);
    for f in &meta.files {
        let Some((cid, size)) = materialize_verified_v1_file_into(
            read_store.clone(),
            meta.clone(),
            f.index,
            source.clone(),
            tree,
        )
        .await?
        else {
            return Ok(None);
        };
        total += size;
        let rel = f.path.strip_prefix(&strip_prefix).unwrap_or(&f.path);
        let name = rel.rsplit('/').next().unwrap_or(rel).to_string();
        entries.push(
            DirEntry::from_cid(name, &cid)
                .with_size(size)
                .with_link_type(LinkType::File),
        );
    }
    let dir_cid = tree.put_directory(entries).await?;
    Ok(Some((dir_cid, total)))
}

/// Try to fulfill `htree torrent import` / `share` directly from verified Hashtree/FIPS blobs
/// (zero BitTorrent peers, zero `nvpn` cost!).
pub(crate) async fn try_hashtree_import(
    data_dir: &Path,
    source: &str,
    file_arg: Option<&str>,
    unencrypted: bool,
    remote_enabled: bool,
) -> Result<Option<(Cid, u64, PureMetadata)>> {
    let (local_meta, v1_opt, v2_opt) = parse_source_hashes(source)?;
    let store = Arc::new(HashtreeStore::new(data_dir)?);
    let rt_store = Arc::new(ReadThroughStore::new(store.clone(), remote_enabled));
    let make_write_cfg = || {
        let cfg = HashTreeConfig::new(store.store_arc());
        if unencrypted {
            cfg.public()
        } else {
            cfg
        }
    };

    // 1. v2 / hybrid deterministic zero-mapper import
    let mut v2_meta = local_meta.as_ref().filter(|m| m.is_v2_or_hybrid()).cloned();
    if v2_meta.is_none() {
        if let Some(v2) = v2_opt {
            if let Ok(Some(m)) = fetch_verified_v2_info(rt_store.as_ref(), v2).await {
                if m.is_v2_or_hybrid() {
                    v2_meta = Some(m);
                }
            }
        }
    }
    if let Some(meta) = v2_meta {
        let mat = match file_arg {
            Some(f_arg) => {
                let idx = resolve_file_index_by_name_or_num(&meta, f_arg)?;
                let f = meta.file(idx)?;
                if f.length == 0 {
                    let tree = HashTree::new(make_write_cfg());
                    Some(tree.put_file(&[]).await?)
                } else if let Some(root) = f.pieces_root {
                    materialize_v2_file_to_hashtree(
                        rt_store.clone(),
                        root,
                        f.length,
                        make_write_cfg(),
                    )
                    .await
                    .ok()
                    .flatten()
                } else {
                    None
                }
            }
            None => materialize_v2_all_to_hashtree(rt_store.clone(), &meta, make_write_cfg())
                .await
                .ok()
                .flatten(),
        };
        if let Some((cid, size)) = mat {
            eprintln!("Imported verified BEP 52 v2 content directly from Hashtree.");
            return Ok(Some((cid, size, meta)));
        }
    }

    // 2. v1-only WoT-ranked hints with strict SHA-1 piece verification
    let Some(btih) = v1_opt else {
        return Ok(None);
    };
    let hints = resolve_v1_ranked_hints(data_dir, btih, remote_enabled).await;
    for hint in hints {
        let meta = if let Some(ref lm) = local_meta {
            lm.clone()
        } else if let Some(btinfo) = hint.btinfo_sha256 {
            match fetch_verified_v1_info(rt_store.as_ref(), btih, btinfo).await {
                Ok(Some(m)) => m,
                _ => continue,
            }
        } else {
            continue;
        };

        // Hybrid auto-upgrade if verified btinfo turns out to be hybrid!
        if meta.is_v2_or_hybrid() {
            let mat = match file_arg {
                Some(f_arg) => {
                    let Ok(idx) = resolve_file_index_by_name_or_num(&meta, f_arg) else {
                        continue;
                    };
                    let f = meta.file(idx)?;
                    if let Some(root) = f.pieces_root {
                        materialize_v2_file_to_hashtree(
                            rt_store.clone(),
                            root,
                            f.length,
                            make_write_cfg(),
                        )
                        .await
                        .ok()
                        .flatten()
                    } else {
                        None
                    }
                }
                None => materialize_v2_all_to_hashtree(rt_store.clone(), &meta, make_write_cfg())
                    .await
                    .ok()
                    .flatten(),
            };
            if let Some((cid, size)) = mat {
                eprintln!("Auto-upgraded hybrid torrent and imported verified BEP 52 v2 content from Hashtree.");
                return Ok(Some((cid, size, meta)));
            }
        }

        let tree = HashTree::new(make_write_cfg());
        let mat = match file_arg {
            Some(f_arg) => {
                let Ok(idx) = resolve_file_index_by_name_or_num(&meta, f_arg) else {
                    continue;
                };
                let Some(src) = pick_v1_source_for_file(&meta, idx, &hint) else {
                    continue;
                };
                materialize_verified_v1_file_into(rt_store.clone(), meta.clone(), idx, src, &tree)
                    .await
                    .ok()
                    .flatten()
            }
            None => {
                let Some(ref nh) = hint.root_nhash else {
                    continue;
                };
                let Some(root_cid) = decode_nhash_to_cid(nh) else {
                    continue;
                };
                materialize_verified_v1_all_into(rt_store.clone(), &meta, root_cid, &tree)
                    .await
                    .ok()
                    .flatten()
            }
        };
        if let Some((cid, size)) = mat {
            eprintln!("Imported SHA-1 verified v1 mirror from Hashtree.");
            return Ok(Some((cid, size, meta)));
        }
    }

    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hashtree_bittorrent::{create_torrent_from_snapshot, PureFormat};
    use tempfile::tempdir;

    #[tokio::test]
    async fn torrent_cli_hybrid_export_populates_v2_raw_blobs_and_imports_without_bittorrent() {
        let dir = tempdir().unwrap();
        let store = Arc::new(HashtreeStore::new(dir.path()).unwrap());
        let tree = HashTree::new(HashTreeConfig::new(store.store_arc()).public());

        let payload: Vec<u8> = (0..45_000usize)
            .map(|i| ((i * 29 + (i >> 8) * 11 + 7) & 0xff) as u8)
            .collect();
        let (orig_cid, _) = tree.put_file(&payload).await.unwrap();

        let snap = Snapshot::new(store.store_arc(), orig_cid.clone(), "clip.bin", false)
            .await
            .unwrap();
        let meta = create_torrent_from_snapshot(&snap, PureFormat::Hybrid, 16 * 1024)
            .await
            .unwrap();
        assert!(meta.is_v2_or_hybrid());

        let indexed = index_bridge_after_import(store.clone(), &meta, &orig_cid, None, None, false)
            .await
            .unwrap();
        assert!(indexed.v2_indexed);
        drop(store);

        // Inspect, get, and import from ONLY the btmh magnet URI — zero peers, zero relays!
        let btmh_magnet = format!(
            "magnet:?xt=urn:btmh:1220{}",
            to_hex(&meta.info_hash_v2.unwrap())
        );
        let inspected = try_hashtree_inspect(dir.path(), &btmh_magnet, false)
            .await
            .unwrap()
            .expect("inspected from v2 raw blob");
        assert_eq!(inspected.files.len(), 1);
        assert_eq!(inspected.files[0].length, payload.len() as u64);

        let out_file = dir.path().join("out.bin");
        let got_ok = try_hashtree_get(
            dir.path(),
            &btmh_magnet,
            "0",
            10_000,
            Some(20_000),
            Some(&out_file),
            false,
        )
        .await
        .unwrap();
        assert!(got_ok);
        assert_eq!(std::fs::read(&out_file).unwrap(), payload[10_000..30_000]);

        let (imp_cid, imp_size, _) =
            try_hashtree_import(dir.path(), &btmh_magnet, None, true, false)
                .await
                .unwrap()
                .expect("imported from v2 raw blobs");
        assert_eq!(imp_size, payload.len() as u64);
        assert_eq!(imp_cid.hash, orig_cid.hash);
    }
}
