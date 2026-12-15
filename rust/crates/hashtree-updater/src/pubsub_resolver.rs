use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use hashtree_core::Cid;
use hashtree_resolver::{nostr::NostrRootResolver, Event, ResolverError, RootResolver, ToBech32};
use nostr::Kind;
use nostr_pubsub::{
    EventSourceKind, NostrEventSubscriber, NostrEventSubscription, SubscriptionDeliveryStatus,
};
use tokio::sync::mpsc;

use crate::haps::{
    haps_payload_root, is_haps_resolver_key, verify_haps_package_head_event, HAPS_PACKAGE_HEAD_KIND,
};
use crate::reference::HAPS_TREE_PREFIX;
use crate::UpdateEventCache;

/// Update discovery through an application-owned live pubsub provider.
///
/// The provider must deliver fresh peer observations, not replay its own cache
/// with a historical peer source. For FIPS use `FipsPubsubClient::fresh_subscriber`.
/// Local-index deliveries may advance the rollback watermark but never confirm
/// a check. Quiet windows and stale peer responses are inconclusive errors.
/// This resolver never creates a client, opens sockets, or stops the provider.
/// Clones share observed roots, preserving the rollback watermark between checks.
#[derive(Clone)]
pub struct PubsubRootResolver {
    provider: Arc<dyn NostrEventSubscriber>,
    window: Duration,
    roots: Arc<Mutex<HashMap<String, UpdateEventCache>>>,
}

impl PubsubRootResolver {
    pub fn new(provider: Arc<dyn NostrEventSubscriber>, window: Duration) -> Self {
        Self {
            provider,
            window,
            roots: Arc::default(),
        }
    }

    /// Replace the live transport while retaining all observed root watermarks.
    pub fn with_provider(mut self, provider: Arc<dyn NostrEventSubscriber>) -> Self {
        self.provider = provider;
        self
    }

    /// Remember a signed announcement without treating it as a fresh check.
    /// Supports both Hashtree mutable root events (kind 30064) and Haps
    /// package-head events (kind 32267).
    pub async fn ingest_event(&self, event: Event) -> Result<bool, ResolverError> {
        let identifier = event
            .tags
            .iter()
            .find_map(|tag| {
                let values = tag.as_slice();
                (values.first().is_some_and(|name| name == "d"))
                    .then(|| values.get(1))
                    .flatten()
            })
            .ok_or_else(|| ResolverError::Other("event has no d identifier".into()))?;
        let npub = event.pubkey.to_bech32().map_err(network)?;
        let key = if event.kind == Kind::Custom(HAPS_PACKAGE_HEAD_KIND) {
            format!("{npub}/{HAPS_TREE_PREFIX}{identifier}")
        } else {
            format!("{npub}/{identifier}")
        };
        let mut roots = self.roots.lock().map_err(network)?;
        if !roots.contains_key(&key) {
            roots.insert(
                key.clone(),
                UpdateEventCache::for_key(key.clone()).map_err(network)?,
            );
        }
        roots
            .get_mut(&key)
            .unwrap()
            .ingest_event(event)
            .map_err(network)
    }

    /// The newest authenticated observation, suitable for durable rollback protection.
    pub async fn latest_event(&self, key: &str) -> Result<Option<Event>, ResolverError> {
        Ok(self
            .roots
            .lock()
            .map_err(network)?
            .get(key)
            .and_then(UpdateEventCache::latest)
            .map(|event| event.as_event().clone()))
    }

    /// Observe one key (`<npub>/<tree>` or `<npub>/haps:<pkg>`) for the full
    /// observation window and return its freshly observed verified event.
    pub async fn resolve_event(&self, key: &str) -> Result<Option<Event>, ResolverError> {
        let mut results = self.resolve_events(&[key.to_owned()]).await?;
        Ok(results.remove(key))
    }

    /// Observe multiple keys simultaneously within a single observation window
    /// (for example, a Haps `kind 32267` head and a legacy `kind 30064` release
    /// tree in parallel). Each key keeps its own monotonic rollback watermark.
    pub async fn resolve_events(
        &self,
        keys: &[String],
    ) -> Result<HashMap<String, Event>, ResolverError> {
        if keys.is_empty() {
            return Ok(HashMap::new());
        }
        let mut filters = Vec::with_capacity(keys.len());
        let mut unique_keys = Vec::with_capacity(keys.len());
        {
            let mut roots = self.roots.lock().map_err(network)?;
            for key in keys {
                if unique_keys.iter().any(|existing| existing == key) {
                    continue;
                }
                if !roots.contains_key(key) {
                    roots.insert(
                        key.clone(),
                        UpdateEventCache::for_key(key.clone()).map_err(network)?,
                    );
                }
                filters.push(roots.get(key).unwrap().filter().clone());
                unique_keys.push(key.clone());
            }
        }

        let observed: Arc<Mutex<HashMap<String, nostr::EventId>>> = Arc::default();
        let sink = observed.clone();
        let roots = self.roots.clone();
        let watched_keys = unique_keys.clone();
        let deadline = tokio::time::Instant::now() + self.window;
        let subscription = tokio::time::timeout_at(
            deadline,
            self.provider.subscribe(
                filters,
                Arc::new(move |incoming| {
                    let Ok(mut roots) = roots.lock() else { return };
                    let id = incoming.event.as_event().id;
                    for key in &watched_keys {
                        let Some(cache) = roots.get_mut(key) else {
                            continue;
                        };
                        cache.ingest(incoming.event.clone());
                        if incoming.source.kind != EventSourceKind::LocalIndex
                            && cache
                                .latest()
                                .is_some_and(|event| event.as_event().id == id)
                        {
                            if let Ok(mut observed) = sink.lock() {
                                observed.insert(key.clone(), id);
                            }
                        }
                    }
                }),
            ),
        )
        .await
        .map_err(network)?
        .map_err(network)?;
        let mut subscription = CloseOnDrop(Some(subscription));
        // Keep observing for the whole window: the first reply need not be the
        // newest release, and an early quiet interval says nothing about peers.
        tokio::time::sleep_until(deadline).await;
        let subscription = subscription.0.take().unwrap();
        // Snapshot before our own close so an orderly end to the window does
        // not look like premature delivery failure. Keep authenticated roots
        // as rollback watermarks even when this observation was incomplete.
        let delivery_status = subscription.delivery_status();
        subscription.close().await.map_err(network)?;
        if matches!(
            delivery_status,
            Some(SubscriptionDeliveryStatus::Closed | SubscriptionDeliveryStatus::Lagged)
        ) {
            return Err(ResolverError::Network(format!(
                "Update check inconclusive: peer observation interrupted for {}",
                unique_keys.join(", ")
            )));
        }
        let roots = self.roots.lock().map_err(network)?;
        let observed = observed.lock().map_err(network)?;
        let mut fresh = HashMap::new();
        for key in &unique_keys {
            if let Some(event) = roots.get(key).and_then(UpdateEventCache::latest) {
                if observed.get(key) == Some(&event.as_event().id) {
                    fresh.insert(key.clone(), event.as_event().clone());
                }
            }
        }
        if fresh.is_empty() {
            return Err(ResolverError::Network(format!(
                "Update check inconclusive: no current peer observation for {}",
                unique_keys.join(", ")
            )));
        }
        Ok(fresh)
    }
}

#[async_trait]
impl RootResolver for PubsubRootResolver {
    async fn resolve(&self, key: &str) -> Result<Option<Cid>, ResolverError> {
        let Some(event) = self.resolve_event(key).await? else {
            return Ok(None);
        };
        if is_haps_resolver_key(key) {
            let head = verify_haps_package_head_event(&event, key).map_err(network)?;
            let root = haps_payload_root(&head).map_err(network)?;
            Ok(Some(root))
        } else {
            NostrRootResolver::root_from_event(key, &event)
        }
    }

    async fn subscribe(&self, _key: &str) -> Result<mpsc::Receiver<Option<Cid>>, ResolverError> {
        Err(ResolverError::Other(
            "Use the shared pubsub provider for continuous subscriptions".into(),
        ))
    }
}

fn network(error: impl std::fmt::Display) -> ResolverError {
    ResolverError::Network(error.to_string())
}

struct CloseOnDrop(Option<Box<dyn NostrEventSubscription>>);

impl Drop for CloseOnDrop {
    fn drop(&mut self) {
        if let Some(subscription) = self.0.take() {
            tokio::spawn(async move {
                let _ = subscription.close().await;
            });
        }
    }
}
