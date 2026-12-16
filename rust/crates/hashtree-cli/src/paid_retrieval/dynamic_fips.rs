//! Dynamic paid retrieval across connected FIPS peers (`hashtree.paid-blob/1`).
//!
//! Mirrors `iris-torrents` web's `fetchPaidBlobFromPeers`: after free routes and any
//! explicitly configured `[paid_retrieval.client.providers]` return `NoResult`, this
//! route queries currently connected FIPS peers (plus same-host advertised paid
//! providers) within the daemon's `ClientPolicy`, trusted mints, and `SpendingLimit`.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use hashtree_core::{BlobReply, BlobRequest, BlobRoute, BlobRouteContext, Hash, StoreError};
use hashtree_fips_transport::{FipsEndpoint, PeerIdentity};
use hashtree_network::RootBloomTable;
use hashtree_paid_retrieval::{
    discovered_paid_providers, ClientPolicy, FileAccountStore, FipsPaidTransportFactory,
    PaidBlobRoute, RetrievalWallet,
};

const PEER_FAILURE_COOLDOWN: Duration = Duration::from_secs(120);
const MAX_DYNAMIC_PEERS: usize = 64;

pub(crate) struct DynamicFipsPaidRoute {
    endpoint: Arc<FipsEndpoint>,
    factory: FipsPaidTransportFactory,
    wallet: Arc<dyn RetrievalWallet>,
    policy: ClientPolicy,
    accounts_dir: PathBuf,
    excluded_npubs: HashSet<String>,
    root_bloom: Option<Arc<RootBloomTable>>,
    routes: Mutex<HashMap<String, PaidBlobRoute>>,
    cooldowns: Mutex<HashMap<String, Instant>>,
}

impl DynamicFipsPaidRoute {
    pub(crate) fn new(
        endpoint: Arc<FipsEndpoint>,
        factory: FipsPaidTransportFactory,
        wallet: Arc<dyn RetrievalWallet>,
        policy: ClientPolicy,
        accounts_dir: PathBuf,
        excluded_npubs: HashSet<String>,
        root_bloom: Option<Arc<RootBloomTable>>,
    ) -> Self {
        Self {
            endpoint,
            factory,
            wallet,
            policy,
            accounts_dir,
            excluded_npubs,
            root_bloom,
            routes: Mutex::new(HashMap::new()),
            cooldowns: Mutex::new(HashMap::new()),
        }
    }

    pub(crate) fn snapshot_routes(&self) -> Vec<(String, PaidBlobRoute)> {
        self.routes
            .lock()
            .unwrap()
            .iter()
            .map(|(npub, route)| (npub.clone(), route.clone()))
            .collect()
    }

    async fn candidate_peers(&self, hash: &Hash) -> Vec<PeerIdentity> {
        let mut seen = HashSet::new();
        let own = self.endpoint.npub().to_string();
        let now = Instant::now();
        let mut out = Vec::new();

        // 1. Same-host peers explicitly advertising `hashtree.paid-blob/1` first.
        if let Ok(local) = discovered_paid_providers(&self.endpoint) {
            for peer in local {
                let npub = peer.npub();
                if npub != own && !self.excluded_npubs.contains(&npub) && seen.insert(npub) {
                    out.push(peer);
                }
            }
        }

        // 2. Currently connected FIPS peers.
        if let Ok(peers) = self.endpoint.peers().await {
            for p in peers {
                if !p.connected || p.npub == own || self.excluded_npubs.contains(&p.npub) {
                    continue;
                }
                if seen.insert(p.npub.clone()) {
                    out.push(p.identity);
                }
            }
        }

        // Filter out peers in failure cooldown.
        {
            let cooldowns = self.cooldowns.lock().unwrap();
            out.retain(|peer| {
                cooldowns
                    .get(&peer.npub())
                    .is_none_or(|until| *until <= now)
            });
        }
        // Steer cold lookups toward peers whose neighbor Bloom filter hints `hash`.
        if let Some(bloom) = &self.root_bloom {
            if out.len() > 1 {
                let npubs: Vec<String> = out.iter().map(|p| p.npub()).collect();
                let order = bloom.rank_indices(hash, &npubs);
                out = order.into_iter().map(|i| out[i]).collect();
            }
        }
        out
    }

    fn route_for_peer(&self, peer: PeerIdentity) -> Option<PaidBlobRoute> {
        let npub = peer.npub();
        let mut routes = self.routes.lock().unwrap();
        if let Some(existing) = routes.get(&npub) {
            return Some(existing.clone());
        }
        if routes.len() >= MAX_DYNAMIC_PEERS {
            return None;
        }
        let store = FileAccountStore::new(self.accounts_dir.join(format!("{npub}.account")));
        let account = store.load().ok().flatten().unwrap_or_default();
        let transport = Arc::new(self.factory.transport_to(peer));
        let route = PaidBlobRoute::with_store(
            format!("fips:{npub}"),
            transport,
            Arc::clone(&self.wallet),
            self.policy.clone(),
            account,
            Arc::new(store),
        );
        routes.insert(npub, route.clone());
        Some(route)
    }

    fn mark_cooldown(&self, npub: String) {
        self.cooldowns
            .lock()
            .unwrap()
            .insert(npub, Instant::now() + PEER_FAILURE_COOLDOWN);
    }

    pub(crate) async fn settle_all(&self) -> Vec<(String, Result<(), StoreError>)> {
        let snap = self.snapshot_routes();
        let mut out = Vec::with_capacity(snap.len());
        for (npub, route) in snap {
            out.push((format!("fips:{npub}"), route.settle().await));
        }
        out
    }
}

#[async_trait]
impl BlobRoute for DynamicFipsPaidRoute {
    async fn route(&self, request: BlobRequest) -> Result<BlobReply, StoreError> {
        let peers = self.candidate_peers(&request.hash).await;
        for peer in peers {
            let npub = peer.npub();
            let Some(route) = self.route_for_peer(peer) else {
                continue;
            };
            match route.route(request).await {
                Ok(BlobReply::Data(bytes)) => return Ok(BlobReply::Data(bytes)),
                Ok(BlobReply::NoResult) => continue,
                Err(_) => {
                    self.mark_cooldown(npub);
                }
            }
        }
        Ok(BlobReply::NoResult)
    }

    async fn route_with_context(
        &self,
        request: BlobRequest,
        context: BlobRouteContext,
    ) -> Result<BlobReply, StoreError> {
        let peers = self.candidate_peers(&request.hash).await;
        for peer in peers {
            let rem = context.deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                break;
            }
            let npub = peer.npub();
            let Some(route) = self.route_for_peer(peer) else {
                continue;
            };
            match tokio::time::timeout(rem, route.route_with_context(request, context.clone()))
                .await
            {
                Ok(Ok(BlobReply::Data(bytes))) => return Ok(BlobReply::Data(bytes)),
                Ok(Ok(BlobReply::NoResult)) => continue,
                Ok(Err(_)) | Err(_) => {
                    self.mark_cooldown(npub);
                }
            }
        }
        Ok(BlobReply::NoResult)
    }
}
