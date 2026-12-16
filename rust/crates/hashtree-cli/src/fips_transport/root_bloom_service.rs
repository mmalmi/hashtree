//! Live FIPS `hashtree.bloom/1` (port 39022) neighbor root-hash Bloom filter
//! exchange service.
//!
//! Periodically (and on-demand via `notify_changed()`) exchanges split-horizon
//! merged [`RootBloomFilter`]s with directly connected FIPS peers so cold HTL
//! blob lookups steer toward seedboxes privately without public Nostr inventory
//! announcements.

use std::sync::Arc;
use std::time::Duration;

use hashtree_fips_transport::FipsEndpoint;
use hashtree_network::{
    RootBloomFilter, RootBloomTable, DEFAULT_MAX_MERGE_HOPS, DEFAULT_ROOT_BLOOM_BITS,
    ROOT_BLOOM_SERVICE_PORT,
};
use hashtree_paid_retrieval::{FipsPaidBlobService, FipsPaidConfig, PaidBlobTransport};
use tokio::sync::Notify;
use tokio::task::JoinHandle;

const BLOOM_SYNC_INTERVAL: Duration = Duration::from_secs(20);
const BLOOM_EXCHANGE_TIMEOUT: Duration = Duration::from_secs(4);
const MAX_PEERS_PER_SYNC_ROUND: usize = 32;

pub struct DaemonRootBloomService {
    table: Arc<RootBloomTable>,
    notify: Arc<Notify>,
    service: tokio::sync::Mutex<Option<FipsPaidBlobService>>,
    sync_task: JoinHandle<()>,
}

impl DaemonRootBloomService {
    pub async fn start(endpoint: Arc<FipsEndpoint>) -> anyhow::Result<Self> {
        Self::start_with_table(endpoint, Arc::new(RootBloomTable::new(DEFAULT_ROOT_BLOOM_BITS)))
            .await
    }

    pub async fn start_with_table(
        endpoint: Arc<FipsEndpoint>,
        table: Arc<RootBloomTable>,
    ) -> anyhow::Result<Self> {
        let handler_table = Arc::clone(&table);
        let handler = Arc::new(move |peer: hashtree_fips_transport::PeerIdentity, req: &[u8]| {
            let peer_npub = peer.npub();
            if let Ok((filter, depth)) = RootBloomFilter::decode(req) {
                handler_table.update_neighbor(peer_npub.clone(), filter, depth);
            }
            let (reply_filter, reply_depth) =
                handler_table.advertised_for(Some(&peer_npub), DEFAULT_MAX_MERGE_HOPS);
            reply_filter.encode(reply_depth)
        });
        let service = FipsPaidBlobService::raw_service(
            Arc::clone(&endpoint),
            ROOT_BLOOM_SERVICE_PORT,
            handler,
            FipsPaidConfig {
                idle_timeout: Duration::from_secs(15),
            },
        )
        .await
        .map_err(|err| anyhow::anyhow!("bind hashtree.bloom/1 on port {ROOT_BLOOM_SERVICE_PORT}: {err}"))?;

        let factory = service.transport_factory();
        let notify = Arc::new(Notify::new());
        let task_table = Arc::clone(&table);
        let task_notify = Arc::clone(&notify);
        let task_endpoint = Arc::clone(&endpoint);

        let sync_task = tokio::spawn(async move {
            let mut interval = tokio::time::interval(BLOOM_SYNC_INTERVAL);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = interval.tick() => {}
                    _ = task_notify.notified() => {}
                }
                task_table.prune_expired();
                sync_connected_peers(&task_endpoint, &factory, &task_table).await;
            }
        });

        Ok(Self {
            table,
            notify,
            service: tokio::sync::Mutex::new(Some(service)),
            sync_task,
        })
    }

    pub fn table(&self) -> Arc<RootBloomTable> {
        Arc::clone(&self.table)
    }

    /// Wake the background sync task immediately (e.g. after indexing a new torrent).
    pub fn notify_changed(&self) {
        self.notify.notify_one();
    }

    /// Perform one immediate synchronous gossip round with currently connected peers.
    pub async fn sync_now(&self, endpoint: &FipsEndpoint) {
        let factory = {
            let guard = self.service.lock().await;
            guard.as_ref().map(|s| s.transport_factory())
        };
        if let Some(factory) = factory {
            sync_connected_peers(endpoint, &factory, &self.table).await;
        }
    }

    pub async fn shutdown(&self) {
        self.sync_task.abort();
        if let Some(svc) = self.service.lock().await.take() {
            if let Err(err) = svc.shutdown().await {
                tracing::debug!("Root Bloom service shutdown: {err}");
            }
        }
    }
}

impl Drop for DaemonRootBloomService {
    fn drop(&mut self) {
        self.sync_task.abort();
    }
}

async fn sync_connected_peers(
    endpoint: &FipsEndpoint,
    factory: &hashtree_paid_retrieval::FipsPaidTransportFactory,
    table: &RootBloomTable,
) {
    let Ok(peers) = endpoint.peers().await else {
        return;
    };
    let own = endpoint.npub().to_string();
    for peer in peers
        .into_iter()
        .filter(|p| p.connected && p.npub != own)
        .take(MAX_PEERS_PER_SYNC_ROUND)
    {
        let (adv, depth) = table.advertised_for(Some(&peer.npub), DEFAULT_MAX_MERGE_HOPS);
        let wire = adv.encode(depth);
        let transport = factory.transport_to(peer.identity);
        if let Ok(Ok(reply)) =
            tokio::time::timeout(BLOOM_EXCHANGE_TIMEOUT, transport.exchange(wire)).await
        {
            if let Ok((remote_filter, remote_depth)) = RootBloomFilter::decode(&reply) {
                table.update_neighbor(peer.npub, remote_filter, remote_depth);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hashtree_core::sha256;
    use hashtree_fips_transport::{
        bind_fips_endpoint, set_fips_peer_configs, FipsEndpointOptions, FipsPeerConfig,
    };
    use nostr::nips::nip19::ToBech32;

    async fn udp_node(scope: &str) -> (Arc<FipsEndpoint>, String) {
        let keys = nostr::Keys::generate();
        let mut opts = FipsEndpointOptions::new(keys.secret_key().to_bech32().unwrap());
        opts.discovery_scope = scope.to_string();
        opts.enable_udp = true;
        opts.udp_bind_addr = Some("127.0.0.1:0".to_string());
        opts.enable_webrtc = false;
        opts.enable_local_rendezvous = false;
        opts.enable_lan_discovery = false;
        opts.share_local_candidates = false;
        let bound = bind_fips_endpoint(opts).await.unwrap();
        let addrs = bound.native_endpoint.bound_udp_listen_addrs().await.unwrap();
        (bound.native_endpoint, addrs[0].to_string())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn live_fips_three_node_bloom_gossip_steers_buyer_to_correct_branch() {
        // Topology: A connected to B1 (dead branch) and B2 (relay to seedbox C).
        // C seeds root H. After Bloom gossip over real FIPS UDP+TCP port 39022:
        // - B2 learns H from C (hop 0)
        // - A learns H from B2 (hop 1) and NOT from B1
        // - A.rank_peers(H, [B1, B2]) puts B2 FIRST!
        let scope = format!("bloom-gossip-{}", uuid::Uuid::new_v4());
        let (ep_a, addr_a) = udp_node(&scope).await;
        let (ep_b1, addr_b1) = udp_node(&scope).await;
        let (ep_b2, addr_b2) = udp_node(&scope).await;
        let (ep_c, addr_c) = udp_node(&scope).await;

        let link = |ep: &FipsEndpoint, addr: &str| FipsPeerConfig {
            npub: ep.npub().to_string(),
            udp_addresses: vec![addr.to_string()],
        };
        set_fips_peer_configs(&ep_a, vec![link(&ep_b1, &addr_b1), link(&ep_b2, &addr_b2)])
            .await
            .unwrap();
        set_fips_peer_configs(&ep_b1, vec![link(&ep_a, &addr_a)])
            .await
            .unwrap();
        set_fips_peer_configs(&ep_b2, vec![link(&ep_a, &addr_a), link(&ep_c, &addr_c)])
            .await
            .unwrap();
        set_fips_peer_configs(&ep_c, vec![link(&ep_b2, &addr_b2)])
            .await
            .unwrap();

        let svc_a = DaemonRootBloomService::start(ep_a.clone()).await.unwrap();
        let svc_b1 = DaemonRootBloomService::start(ep_b1.clone()).await.unwrap();
        let svc_b2 = DaemonRootBloomService::start(ep_b2.clone()).await.unwrap();
        let svc_c = DaemonRootBloomService::start(ep_c.clone()).await.unwrap();

        let root_h = sha256(b"popular-ubuntu-iso-root");
        svc_c.table().insert_local(root_h);

        // Wait for links to come up.
        let wait_links = |ep: Arc<FipsEndpoint>, expected: usize| async move {
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let connected = ep
                        .peers()
                        .await
                        .unwrap()
                        .into_iter()
                        .filter(|p| p.connected)
                        .count();
                    if connected >= expected {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            })
            .await
            .expect("links did not converge");
        };
        wait_links(ep_a.clone(), 2).await;
        wait_links(ep_b2.clone(), 2).await;

        // Two gossip rounds propagate C -> B2 -> A over real FIPS port 39022!
        svc_b2.sync_now(&ep_b2).await;
        svc_a.sync_now(&ep_a).await;

        assert!(svc_b2.table().any_neighbor_hints(&root_h));
        assert!(svc_a.table().any_neighbor_hints(&root_h));

        let ranked = svc_a.table().rank_peers(
            &root_h,
            &[ep_b1.npub().to_string(), ep_b2.npub().to_string()],
        );
        assert_eq!(
            ranked[0],
            ep_b2.npub(),
            "Bloom steering must put B2 (branch to C) ahead of dead branch B1"
        );

        svc_a.shutdown().await;
        svc_b1.shutdown().await;
        svc_b2.shutdown().await;
        svc_c.shutdown().await;
        let _ = ep_a.shutdown().await;
        let _ = ep_b1.shutdown().await;
        let _ = ep_b2.shutdown().await;
        let _ = ep_c.shutdown().await;
    }
}
