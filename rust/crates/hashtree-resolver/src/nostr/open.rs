use super::*;

impl NostrRootResolver {
    /// Observe a mutable root for a bounded window, keeping the subscription open
    /// after EOSE. Returns the newest usable signed root observed in that window;
    /// a quiet window is a timeout, not proof that the root does not exist.
    /// Unlike quick resolution, this does not use cached observations or a quorum
    /// shortcut. It closes only its own subscription before returning.
    pub async fn resolve_open(&self, key: &str, window: Duration) -> Result<Cid, ResolverError> {
        self.observe_roots(key, window, false, None).await
    }

    /// `resolve_open` for a link-visible root: the newest root's key is unmasked
    /// with `share_secret`, and a secret that does not fit is an error.
    pub async fn resolve_open_shared(
        &self,
        key: &str,
        share_secret: &[u8],
        window: Duration,
    ) -> Result<Cid, ResolverError> {
        self.observe_roots(key, window, false, Some(share_secret))
            .await
    }

    /// Return the first usable authenticated root without waiting for EOSE or
    /// a relay quorum. A quiet deadline is a timeout, never proof of absence.
    /// Closes this lookup's subscription before returning.
    pub async fn resolve_ready(&self, key: &str, timeout: Duration) -> Result<Cid, ResolverError> {
        self.observe_roots(key, timeout, true, None).await
    }

    async fn observe_roots(
        &self,
        key: &str,
        window: Duration,
        ready: bool,
        share_secret: Option<&[u8]>,
    ) -> Result<Cid, ResolverError> {
        let (pubkey, tree_name) = Self::parse_key(key)?;
        if self.config.relays.is_empty() {
            return Err(ResolverError::Network(
                "No active Nostr relays configured".into(),
            ));
        }
        let filter = Self::build_tree_filter(pubkey, &tree_name);
        let id = SubscriptionId::generate();
        // Register before REQ so even an immediate relay response is observed.
        let mut notifications = self.client.notifications();
        let mut latest: Option<(VerifiedEvent, Cid)> = None;
        let mut seen_ids: std::collections::HashSet<EventId> = std::collections::HashSet::new();
        let observed: Result<Result<(), ResolverError>, _> = tokio::time::timeout(window, async {
            self.client
                .subscribe_with_id(id.clone(), filter, None)
                .await
                .map_err(|error| ResolverError::Network(error.to_string()))?;
            loop {
                let notification = notifications
                    .recv()
                    .await
                    .map_err(|error| ResolverError::Network(error.to_string()))?;
                // Event notifications are globally deduplicated by the SDK. Raw
                // messages also cover a root already seen on another subscription.
                let RelayPoolNotification::Message {
                    message:
                        RelayMessage::Event {
                            subscription_id,
                            event,
                        },
                    ..
                } = notification
                else {
                    continue;
                };
                if subscription_id.as_ref() != &id {
                    continue;
                }
                let raw_event = event.into_owned();
                // Pre-filter duplicates, wrong pubkey/kind/d-tag/label, and stale
                // timestamps before running Schnorr verify or NIP-44 decryption.
                if !seen_ids.insert(raw_event.id)
                    || !is_matching_raw_tree_event_for(&raw_event, pubkey, &tree_name)
                {
                    continue;
                }
                if latest.as_ref().is_some_and(|(current, _)| {
                    !is_newer_event(&raw_event, current.created_at(), Some(current.id()))
                }) {
                    continue;
                }
                let Ok(event) = VerifiedEvent::try_from(raw_event) else {
                    continue;
                };
                let Some(cid) = self.cid_from_event(event.as_event()) else {
                    continue;
                };
                latest = Some((event, cid));
                if ready {
                    return Ok(());
                }
            }
        })
        .await;
        self.client.unsubscribe(&id).await;
        if let Ok(result) = observed {
            result?;
        }
        let (event, cid) = latest.ok_or_else(|| {
            ResolverError::Network(format!("Timed out waiting for a signed root for {key}"))
        })?;
        match share_secret {
            // This event already yielded a usable hash; only the key can differ.
            Some(secret) => {
                Ok(Self::cid_from_event_shared(event.as_event(), secret)?.unwrap_or(cid))
            }
            None => Ok(cid),
        }
    }
}
