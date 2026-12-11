//! Verified public Hashtree reads, sharing an existing daemon when available.
//! No daemon database is opened and no background service is started.

mod config;
mod store;
pub use config::ClientConfig;
pub use store::BlobStore;

use anyhow::{ensure, Context, Result};
pub use hashtree_core::Cid;
use hashtree_core::{Hash, HashTree, HashTreeConfig};
use hashtree_resolver::{
    nostr::{NostrResolverConfig, NostrRootResolver},
    RootResolver,
};
use nostr::{nips::nip19::ToBech32, PublicKey};
use percent_encoding::percent_decode_str;
use std::{
    collections::HashMap,
    path::Path,
    sync::{Arc, Mutex},
};
use tokio::sync::OnceCell;

const MAX_ROOT_READ_SERVER_ENTRIES: usize = 64;

/// A public mutable tree reference. The first path segment is the tree name;
/// percent-encoded slashes belong to that name. Later segments select a directory.
#[derive(Clone, Debug)]
pub struct Reference {
    pub key: String,
    pub path: String,
}

impl Reference {
    pub fn parse(value: &str) -> Result<Self> {
        let url = reqwest::Url::parse(value)?;
        ensure!(
            url.scheme() == "htree"
                && url.username().is_empty()
                && url.password().is_none()
                && url.port().is_none()
                && url.query().is_none()
                && url.fragment().is_none(),
            "expected a public htree:// publisher/tree URL"
        );
        let author = PublicKey::parse(url.host_str().context("missing publisher")?)?.to_bech32()?;
        let mut parts = url.path().trim_start_matches('/').splitn(2, '/');
        let tree = percent_decode_str(parts.next().unwrap_or_default()).decode_utf8()?;
        ensure!(!tree.is_empty(), "missing Hashtree tree name");
        let path = percent_decode_str(parts.next().unwrap_or_default())
            .decode_utf8()?
            .into_owned();
        ensure!(
            !path
                .split('/')
                .any(|s| s == "." || s == ".." || s.contains('\\') || s.contains('\0')),
            "invalid directory path"
        );
        Ok(Self {
            key: format!("{author}/{tree}"),
            path,
        })
    }
}

pub struct Client {
    config: ClientConfig,
    store: Arc<BlobStore>,
    daemon: OnceCell<Option<String>>,
    root_read_servers: Mutex<HashMap<Hash, Vec<String>>>,
    allow_loopback_author_servers: bool,
}

impl Client {
    pub fn new(config: ClientConfig, cache: &Path) -> Result<Self> {
        let store = Arc::new(BlobStore::new(cache, config.clone())?);
        Ok(Self {
            config,
            store,
            daemon: OnceCell::new(),
            root_read_servers: Mutex::new(HashMap::new()),
            allow_loopback_author_servers: false,
        })
    }

    /// Allow loopback HTTP/HTTPS URLs in author BUD-03 kind 10063 lists (for local tests only).
    pub fn with_allow_loopback_author_servers(mut self, allow: bool) -> Self {
        self.allow_loopback_author_servers = allow;
        self
    }

    pub fn store(&self) -> Arc<BlobStore> {
        self.store.clone()
    }

    /// Return a blob store scoped to `root`, including any read-only BUD-03 Blossom servers
    /// discovered for the author when `root` was resolved.
    pub fn store_for_root(&self, root: &Cid) -> Arc<BlobStore> {
        let extra = self
            .root_read_servers
            .lock()
            .ok()
            .and_then(|map| map.get(&root.hash).cloned())
            .unwrap_or_default();
        if extra.is_empty() {
            self.store.clone()
        } else {
            Arc::new(self.store.with_additional_read_servers(&extra))
        }
    }

    fn record_root_read_servers(&self, root: &Cid, servers: &[String]) {
        if servers.is_empty() {
            return;
        }
        if let Ok(mut map) = self.root_read_servers.lock() {
            if map.len() >= MAX_ROOT_READ_SERVER_ENTRIES && !map.contains_key(&root.hash) {
                map.clear();
            }
            map.insert(root.hash, servers.to_vec());
        }
    }

    pub async fn daemon_url(&self) -> Option<&str> {
        self.daemon
            .get_or_init(|| async {
                let url = self.config.daemon_url.as_ref()?;
                let response = self
                    .store
                    .http
                    .get(format!("{url}/health"))
                    .timeout(std::time::Duration::from_millis(500))
                    .send()
                    .await
                    .ok()?;
                response.status().is_success().then(|| url.clone())
            })
            .await
            .as_deref()
    }

    async fn observe(&self, key: &str, relays: Vec<String>) -> Result<(Cid, Vec<String>)> {
        let resolver = NostrRootResolver::new(NostrResolverConfig {
            relays,
            resolve_timeout: self.config.resolve_window,
            secret_key: None,
        })
        .await?;
        let (result, author_servers) =
            if self.config.discover_author_servers && !self.config.local_only {
                let (root_res, blossom_res) = tokio::join!(
                    resolver.resolve_open(key, self.config.resolve_window),
                    resolver.resolve_author_blossom_servers_with_options(
                        key,
                        self.config.resolve_window,
                        self.allow_loopback_author_servers,
                    ),
                );
                (root_res, blossom_res.unwrap_or_default())
            } else {
                (
                    resolver.resolve_open(key, self.config.resolve_window).await,
                    Vec::new(),
                )
            };
        resolver.stop().await?;
        Ok((result?, author_servers))
    }

    /// Observe signed roots for the configured window, including after EOSE.
    /// A quiet/failed local subscription falls back to configured relays unless
    /// local-daemon-only was explicitly requested. Absence is reported as timeout.
    pub async fn resolve(&self, reference: &Reference) -> Result<Cid> {
        let local_result = if let Some(daemon) = self.daemon_url().await {
            let mut url = reqwest::Url::parse(daemon)?;
            // Ask the daemon's existing event provider/peers to discover the
            // root and cache its signed event. The returned CID is only a hint:
            // authentication still happens through the signed relay event below.
            // Older daemons may not implement this endpoint.
            let (publisher, name) = reference
                .key
                .split_once('/')
                .context("invalid resolver key")?;
            let mut resolve_url = url.clone();
            resolve_url
                .path_segments_mut()
                .map_err(|_| anyhow::anyhow!("invalid daemon URL"))?
                .extend(["api", "nostr", "resolve", publisher, name]);
            resolve_url.set_query(Some("refresh=1"));
            let _ = self.store.http.get(resolve_url).send().await;
            url.set_scheme("ws")
                .map_err(|_| anyhow::anyhow!("invalid local daemon URL"))?;
            url.set_path("/ws");
            Some(self.observe(&reference.key, vec![url.to_string()]).await)
        } else {
            None
        };
        let (root, author_servers) = match local_result {
            Some(Ok((root, mut author_servers))) => {
                if author_servers.is_empty()
                    && self.config.discover_author_servers
                    && !self.config.local_only
                    && !self.config.relays.is_empty()
                {
                    if let Ok(resolver) = NostrRootResolver::new(NostrResolverConfig {
                        relays: self.config.relays.clone(),
                        resolve_timeout: self.config.resolve_window,
                        secret_key: None,
                    })
                    .await
                    {
                        author_servers = resolver
                            .resolve_author_blossom_servers_with_options(
                                &reference.key,
                                self.config.resolve_window,
                                self.allow_loopback_author_servers,
                            )
                            .await
                            .unwrap_or_default();
                        let _ = resolver.stop().await;
                    }
                }
                (root, author_servers)
            }
            Some(Err(error)) if self.config.local_only => return Err(error),
            None if self.config.local_only => {
                anyhow::bail!("HTREE_LOCAL_DAEMON_ONLY requires a running local htree daemon")
            }
            _ => {
                self.observe(&reference.key, self.config.relays.clone())
                    .await?
            }
        };
        self.record_root_read_servers(&root, &author_servers);
        if reference.path.is_empty() {
            return Ok(root);
        }
        let resolved = self
            .tree_for_root(&root)
            .resolve(&root, &reference.path)
            .await?
            .context("Hashtree directory is missing")?;
        self.record_root_read_servers(&resolved, &author_servers);
        Ok(resolved)
    }

    /// Return a usable signed root immediately; this does not promise the latest
    /// root across every relay. Use `resolve` when an observation window is needed.
    /// Local discovery and public relays run together; unsigned daemon responses
    /// never supply the result. Quiet lookups end at the configured deadline.
    pub async fn resolve_ready(&self, reference: &Reference) -> Result<Cid> {
        let mut relays = if self.config.local_only {
            Vec::new()
        } else {
            self.config.relays.clone()
        };
        let refresh_url = if let Some(daemon) = &self.config.daemon_url {
            let mut url = reqwest::Url::parse(daemon)?;
            let (publisher, name) = reference
                .key
                .split_once('/')
                .context("invalid resolver key")?;
            let mut refresh = url.clone();
            refresh
                .path_segments_mut()
                .map_err(|_| anyhow::anyhow!("invalid daemon URL"))?
                .extend(["api", "nostr", "resolve", publisher, name]);
            refresh.set_query(Some("refresh=1"));
            url.set_scheme("ws")
                .map_err(|_| anyhow::anyhow!("invalid local daemon URL"))?;
            url.set_path("/ws");
            relays.insert(0, url.to_string());
            Some(refresh)
        } else {
            ensure!(
                !self.config.local_only,
                "HTREE_LOCAL_DAEMON_ONLY requires a local htree daemon"
            );
            None
        };
        let resolver = NostrRootResolver::new(NostrResolverConfig {
            relays,
            resolve_timeout: self.config.resolve_window,
            secret_key: None,
        })
        .await?;
        let lookup = resolver.resolve_ready(&reference.key, self.config.resolve_window);
        let discover_author = self.config.discover_author_servers && !self.config.local_only;
        let author_timeout = self
            .config
            .resolve_window
            .min(std::time::Duration::from_millis(500));
        let author_lookup = async {
            if discover_author {
                resolver
                    .resolve_author_blossom_servers_with_options(
                        &reference.key,
                        author_timeout,
                        self.allow_loopback_author_servers,
                    )
                    .await
                    .unwrap_or_default()
            } else {
                Vec::new()
            }
        };
        let (result, author_servers) = tokio::join!(
            async {
                tokio::pin!(lookup);
                if let Some(url) = refresh_url {
                    tokio::select! {
                        result = &mut lookup => result,
                        _ = self.store.http.get(url).send() => lookup.await,
                    }
                } else {
                    lookup.await
                }
            },
            author_lookup,
        );
        resolver.stop().await?;
        let root = result?;
        self.record_root_read_servers(&root, &author_servers);
        if reference.path.is_empty() {
            return Ok(root);
        }
        let resolved = self
            .tree_for_root(&root)
            .resolve(&root, &reference.path)
            .await?
            .context("Hashtree directory is missing")?;
        self.record_root_read_servers(&resolved, &author_servers);
        Ok(resolved)
    }

    fn tree_for_root(&self, root: &Cid) -> HashTree<BlobStore> {
        HashTree::new(HashTreeConfig::new(self.store_for_root(root)))
    }

    /// Read a logical file from an immutable root, verifying every raw block.
    pub async fn read_file(&self, root: &Cid, path: &str, limit: usize) -> Result<Vec<u8>> {
        let tree = self.tree_for_root(root);
        let cid = tree
            .resolve(root, path)
            .await?
            .context("Hashtree file is missing")?;
        tree.get(&cid, Some(limit as u64))
            .await?
            .context("Hashtree file is unavailable")
    }
}
