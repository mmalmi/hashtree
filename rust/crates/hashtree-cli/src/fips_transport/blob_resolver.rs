use std::sync::Arc;

use super::peer_budget::{PeerResourceBudget, UploadAdmission};
use hashtree_core::{BlobReply, BlobRequest, BlobRoute, BlobRouteContext, StoreError};
use hashtree_fips_transport::current_inbound_blob_peer;
use hashtree_network::{BlobRouteCost, BlobRouter};

// StorageRouter can synchronously fall back to S3. Use the existing bounded
// storage queue so a preferred store cannot block mesh hedges or their timers.
pub(crate) struct BlockingStoreRoute(pub(crate) Arc<dyn BlobRoute>);

#[async_trait::async_trait]
impl BlobRoute for BlockingStoreRoute {
    async fn route(&self, request: BlobRequest) -> Result<BlobReply, StoreError> {
        let inner = self.0.clone();
        crate::server::run_blob_read(move || futures::executor::block_on(inner.route(request)))
            .await
            .map_err(|error| StoreError::Other(error.to_string()))?
    }
}

/// Serves a peer's request from the daemon's router. A peer's request never
/// reaches a paid route: the daemon does not buy blobs for others.
/// When `peer_budget` is enabled, enforces bounded background concurrency,
/// forwarding, and upload rates per peer tier (baseline vs mutually helpful vs paying).
pub(super) struct DaemonInboundBlobRoute {
    router: Arc<BlobRouter>,
    peer_budget: Arc<PeerResourceBudget>,
}

impl DaemonInboundBlobRoute {
    pub(super) fn new(router: Arc<BlobRouter>, peer_budget: Arc<PeerResourceBudget>) -> Self {
        Self {
            router,
            peer_budget,
        }
    }

    async fn serve(
        &self,
        mut request: BlobRequest,
        context: Option<BlobRouteContext>,
    ) -> Result<BlobReply, StoreError> {
        let inbound_peer = self
            .peer_budget
            .is_enabled()
            .then(current_inbound_blob_peer)
            .flatten();
        let permit = match inbound_peer {
            Some(peer) => {
                let Some(permit) = self.peer_budget.try_acquire_inbound(peer) else {
                    return Ok(BlobReply::NoResult);
                };
                if !permit.allow_forwarding() && request.htl > 0 {
                    request.htl = 0;
                    self.peer_budget.note_forwarding_clamped();
                }
                Some((peer, permit))
            }
            None => None,
        };

        let reply = read_daemon_blob(&self.router, request, context).await?;
        let BlobReply::Data(data) = reply else {
            return Ok(reply);
        };

        if let Some((peer, permit)) = permit {
            match self
                .peer_budget
                .consume_upload_budget(peer, permit.tier(), data.len())
            {
                UploadAdmission::Allow => {}
                UploadAdmission::Delay(wait) => {
                    tokio::time::sleep(wait).await;
                }
                UploadAdmission::DropOverBudget => {
                    return Ok(BlobReply::NoResult);
                }
            }
        }

        Ok(BlobReply::Data(data))
    }
}

#[async_trait::async_trait]
impl BlobRoute for DaemonInboundBlobRoute {
    async fn route(&self, request: BlobRequest) -> Result<BlobReply, StoreError> {
        self.serve(request, None).await
    }

    async fn route_with_context(
        &self,
        request: BlobRequest,
        context: BlobRouteContext,
    ) -> Result<BlobReply, StoreError> {
        self.serve(request, Some(context)).await
    }
}

/// The free blob service of a paying-only provider: nothing for anyone.
pub(super) struct NoFreeBlobs;

#[async_trait::async_trait]
impl BlobRoute for NoFreeBlobs {
    async fn route(&self, _request: BlobRequest) -> Result<BlobReply, StoreError> {
        Ok(BlobReply::NoResult)
    }
}

/// Read through the free routes of the daemon's router. It never spends
/// money, whoever asks.
pub(crate) async fn read_daemon_blob(
    resolver: &BlobRouter,
    request: BlobRequest,
    context: Option<BlobRouteContext>,
) -> Result<BlobReply, StoreError> {
    Ok(
        match resolver
            .get_request_at_cost(
                request,
                Some(&["configured-store".into()]),
                context,
                BlobRouteCost::Free,
            )
            .await?
        {
            Some(data) => BlobReply::Data(data),
            None => BlobReply::NoResult,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use hashtree_core::{sha256, MemoryStore, Store, StoreBlobRoute};
    use hashtree_network::{BlobRouteEntry, BlobRouterConfig};
    use std::sync::{mpsc, Mutex};
    use std::time::{Duration, Instant};
    use tokio::sync::Notify;

    struct BlockedStore {
        release: Mutex<mpsc::Receiver<()>>,
        finished: Arc<Notify>,
    }

    #[async_trait::async_trait]
    impl BlobRoute for BlockedStore {
        async fn route(&self, _request: BlobRequest) -> Result<BlobReply, StoreError> {
            let _ = self
                .release
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(2));
            self.finished.notify_one();
            Err(StoreError::Other("store read failed".into()))
        }
    }

    #[tokio::test]
    async fn preferred_blocking_store_does_not_delay_healthy_mesh_hedge() {
        let data = b"healthy mesh while storage is blocked".to_vec();
        let hash = sha256(&data);
        let source = Arc::new(MemoryStore::new());
        source.put(hash, data.clone()).await.unwrap();
        let (release, receiver) = mpsc::channel();
        let finished = Arc::new(Notify::new());
        let router = BlobRouter::new(
            vec![
                BlobRouteEntry::new(
                    "configured-store",
                    Arc::new(BlockingStoreRoute(Arc::new(BlockedStore {
                        release: Mutex::new(receiver),
                        finished: finished.clone(),
                    }))),
                ),
                BlobRouteEntry::new("mesh", Arc::new(StoreBlobRoute::new(source))),
            ],
            None,
            BlobRouterConfig {
                hedge_delay: Duration::from_millis(5),
                request_timeout: Duration::from_secs(1),
                ..Default::default()
            },
        )
        .unwrap();
        let started = Instant::now();
        let result = tokio::time::timeout(
            Duration::from_millis(500),
            read_daemon_blob(&router, BlobRequest { hash, htl: 3 }, None),
        )
        .await;
        // Release the blocking closure even when an assertion below fails.
        let _ = release.send(());
        tokio::time::timeout(Duration::from_secs(1), finished.notified())
            .await
            .unwrap();
        assert_eq!(result.unwrap().unwrap(), BlobReply::Data(data));
        assert!(started.elapsed() < Duration::from_millis(500));
    }

    #[tokio::test]
    async fn a_peers_request_never_reaches_a_paid_route() {
        let data = b"only the paid provider has it".to_vec();
        let hash = sha256(&data);
        let paid_store = Arc::new(MemoryStore::new());
        paid_store.put(hash, data.clone()).await.unwrap();
        let router = Arc::new(
            BlobRouter::new(
                vec![
                    BlobRouteEntry::new(
                        "configured-store",
                        Arc::new(StoreBlobRoute::new(Arc::new(MemoryStore::new()))),
                    ),
                    BlobRouteEntry::paid("paid:archive", Arc::new(StoreBlobRoute::new(paid_store))),
                ],
                None,
                BlobRouterConfig::default(),
            )
            .unwrap(),
        );
        let request = BlobRequest { hash, htl: 3 };

        let for_a_peer = DaemonInboundBlobRoute::new(
            router.clone(),
            Arc::new(PeerResourceBudget::new(Default::default())),
        )
        .route(request)
        .await;
        assert_eq!(for_a_peer.unwrap(), BlobReply::NoResult);
        assert_eq!(
            NoFreeBlobs.route(request).await.unwrap(),
            BlobReply::NoResult
        );

        let free = read_daemon_blob(&router, request, None).await;
        assert_eq!(free.unwrap(), BlobReply::NoResult);
        // Only an explicit search of the paid tier reaches it.
        let bought = router
            .get_request_at_cost(request, None, None, BlobRouteCost::Paid)
            .await;
        assert_eq!(bought.unwrap(), Some(data));
    }

    #[tokio::test]
    async fn inbound_preference_preserves_deadline_and_failure_semantics() {
        let (release, receiver) = mpsc::channel();
        let finished = Arc::new(Notify::new());
        let router = Arc::new(
            BlobRouter::new(
                vec![BlobRouteEntry::new(
                    "configured-store",
                    Arc::new(BlockingStoreRoute(Arc::new(BlockedStore {
                        release: Mutex::new(receiver),
                        finished: finished.clone(),
                    }))),
                )],
                None,
                BlobRouterConfig::default(),
            )
            .unwrap(),
        );
        let route = DaemonInboundBlobRoute::new(
            router,
            Arc::new(PeerResourceBudget::new(Default::default())),
        );
        let result = route
            .route_with_context(
                BlobRequest {
                    hash: sha256(b"unavailable"),
                    htl: 3,
                },
                BlobRouteContext {
                    deadline: Instant::now() + Duration::from_millis(20),
                    attempt_budget: 1,
                },
            )
            .await;
        let _ = release.send(());
        tokio::time::timeout(Duration::from_secs(1), finished.notified())
            .await
            .unwrap();
        assert!(result.unwrap_err().to_string().contains("deadline"));
    }
}
