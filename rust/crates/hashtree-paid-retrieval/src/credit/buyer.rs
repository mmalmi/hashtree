use super::*;
use crate::PaidBlobTransport;
use async_trait::async_trait;
use hashtree_core::{
    sha256, BlobReply, BlobRequest, BlobRoute, BlobRouteContext, Store, BLOB_MAX_BYTES,
};
use peer_payments::{sign_message, Controller, PurchaseIntent, WireMessage};
use std::collections::HashMap;
use std::time::{Duration, Instant};

const MAX_CACHED_OFFERS: usize = 256;
const CACHED_OFFER_TTL: Duration = Duration::from_secs(60);

struct CachedOffer {
    offer: Signed<Agreement>,
    created_at: u64,
    expires_at: Instant,
}

/// Register as an optional paid route of the local reader, after free sources.
/// A signed receipt always follows a hash match for the exact requested blob.
#[derive(Clone)]
pub struct CreditBlobRoute {
    account: CreditAccount,
    provider: String,
    transport: Arc<dyn PaidBlobTransport>,
    max_sat: u64,
    cache: Arc<dyn Store>,
    cached_offers: Arc<Mutex<HashMap<Hash, CachedOffer>>>,
}

impl CreditBlobRoute {
    pub fn new(
        account: CreditAccount,
        provider: String,
        transport: Arc<dyn PaidBlobTransport>,
        max_sat: u64,
        cache: Arc<dyn Store>,
    ) -> Result<Self, StoreError> {
        if !transport.authenticates_peer() || max_sat == 0 || provider == account.owner {
            return Err(failed(
                "expected an authenticated provider and positive budget",
            ));
        }
        Ok(Self {
            account,
            provider,
            transport,
            max_sat,
            cache,
            cached_offers: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    pub fn provider_pubkey(&self) -> &str {
        &self.provider
    }

    pub fn max_sat(&self) -> u64 {
        self.max_sat
    }

    async fn send(&self, request: &Request) -> Result<Vec<u8>, StoreError> {
        self.transport.exchange(encode(REQUEST, request)?).await
    }

    async fn finish(&self, hash: Hash, receipt: Signed<Receipt>) -> Result<(), StoreError> {
        let expected = receipt.payload.clone();
        let response = self.send(&Request::Receipt { hash, receipt }).await?;
        let Reply::Ack(ack) = decode(CONTROL, &response)? else {
            return Err(failed("receipt rejected"));
        };
        if ack.payload != expected {
            return Err(failed("wrong acknowledgement"));
        }
        self.account
            .with(move |db, key| Controller::new(db, key)?.acknowledge(&ack))
            .await
    }

    /// Retry a receipt after a lost reply or restart. Never signs new usage.
    pub async fn reconcile(&self, hash: Hash) -> Result<bool, StoreError> {
        let id = id(&self.account.owner, &self.provider, &hash);
        let receipt = self
            .account
            .with(move |db, key| {
                let Some(r) = db.book().buyer().authorized_receipt(&id).cloned() else {
                    return Ok(None);
                };
                let signature = sign_message(key, &WireMessage::Receipt(r.clone()))?;
                Ok(Some(Signed {
                    payload: r,
                    signature,
                }))
            })
            .await?;
        if let Some(r) = receipt {
            self.finish(hash, r).await?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// Replay already-authorized final receipts to this configured provider.
    /// Other services and identities continue to use their own meter.
    pub async fn reconcile_pending(&self) -> Result<(), StoreError> {
        let provider = self.provider.clone();
        let hashes = self
            .account
            .with(move |db, _| {
                let buyer = db.book().buyer();
                let mut hashes = Vec::new();
                for receipt in buyer.pending_receipts().filter(|r| r.provider == provider) {
                    let a = buyer
                        .agreement(&receipt.agreement_id)
                        .ok_or(Error::Unknown)?;
                    if a.service == SERVICE {
                        let bytes =
                            hex::decode(&a.resource).map_err(|_| Error::Invalid("blob hash"))?;
                        hashes.push(bytes.try_into().map_err(|_| Error::Invalid("blob hash"))?);
                    }
                }
                Ok(hashes)
            })
            .await?;
        for hash in hashes {
            self.reconcile(hash).await?;
        }
        Ok(())
    }

    async fn request_quote(
        &self,
        hash: Hash,
        htl: u8,
        max_sat: u64,
    ) -> Result<Option<(Signed<Agreement>, u64)>, StoreError> {
        let id = id(&self.account.owner, &self.provider, &hash);
        let existing = self
            .account
            .with(move |db, _| Ok(db.book().buyer().agreement(&id).cloned()))
            .await?;
        // A lost or concurrent request cannot turn into another purchase.
        let created_at = existing.as_ref().map(|a| a.created_at).unwrap_or(now()?);
        let response = self
            .send(&Request::Quote {
                hash,
                created_at,
                htl,
                max_sat: (htl > 0).then_some(max_sat),
            })
            .await?;
        let offer = match decode(CONTROL, &response)? {
            Reply::Miss => return Ok(None),
            Reply::Offer(offer) => offer,
            _ => return Err(failed("quote declined")),
        };
        let a = &offer.payload;
        let expected = terms(
            &self.account.owner,
            &self.provider,
            &hash,
            created_at,
            a.price_sat,
        )?;
        if a != &expected || a.price_sat > max_sat {
            return Err(failed("quote outside local intent"));
        }
        Ok(Some((offer, created_at)))
    }

    fn take_cached_offer(&self, hash: &Hash, max_sat: u64) -> Option<(Signed<Agreement>, u64)> {
        let mut guard = self
            .cached_offers
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let now = Instant::now();
        let entry = guard.remove(hash)?;
        if entry.expires_at > now && entry.offer.payload.price_sat <= max_sat {
            Some((entry.offer, entry.created_at))
        } else {
            None
        }
    }

    fn store_cached_offer(&self, hash: Hash, offer: Signed<Agreement>, created_at: u64) {
        let mut guard = self
            .cached_offers
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let now = Instant::now();
        if guard.len() >= MAX_CACHED_OFFERS {
            guard.retain(|_, v| v.expires_at > now);
            if guard.len() >= MAX_CACHED_OFFERS {
                if let Some(oldest_key) = guard
                    .iter()
                    .min_by_key(|(_, v)| v.expires_at)
                    .map(|(k, _)| *k)
                {
                    guard.remove(&oldest_key);
                }
            }
        }
        guard.insert(
            hash,
            CachedOffer {
                offer,
                created_at,
                expires_at: now + CACHED_OFFER_TTL,
            },
        );
    }

    async fn fetch(
        &self,
        hash: Hash,
        htl: u8,
        max_sat_override: Option<u64>,
    ) -> Result<BlobReply, StoreError> {
        if let Some(cached) = self.cache.get(&hash).await? {
            if cached.len() <= BLOB_MAX_BYTES && sha256(&cached) == hash {
                return Ok(BlobReply::Data(cached));
            }
            return Err(failed("invalid cached blob"));
        }
        let max = max_sat_override
            .map_or(self.max_sat, |m| m.min(self.max_sat));
        if max == 0 {
            return Ok(BlobReply::NoResult);
        }
        let (offer, created_at) = match self.take_cached_offer(&hash, max) {
            Some(cached) => cached,
            None => match self.request_quote(hash, htl, max).await? {
                Some(quoted) => quoted,
                None => return Ok(BlobReply::NoResult),
            },
        };
        let expected = terms(
            &self.account.owner,
            &self.provider,
            &hash,
            created_at,
            offer.payload.price_sat,
        )?;
        let to_accept = offer.clone();
        let now = now()?;
        let accepted = self
            .account
            .with(move |db, key| {
                let intent = PurchaseIntent {
                    provider: &expected.provider,
                    service: SERVICE,
                    resource: &expected.resource,
                    units: 1,
                    max_price_sat: max,
                    price_per_units: 1,
                    max_amount_sat: max,
                    max_duration_secs: TTL,
                };
                Controller::new(db, key)?.accept_offer(&to_accept, &intent, now)
            })
            .await?;
        let agreement_id = offer.payload.id.clone();
        let mut bytes = self
            .send(&Request::Fetch {
                hash,
                offer,
                accepted,
            })
            .await?;
        let blob = bytes
            .strip_suffix(DATA)
            .ok_or_else(|| failed("delivery refused or already reserved"))?;
        if blob.len() > BLOB_MAX_BYTES || sha256(blob) != hash {
            return Err(failed("invalid blob delivery"));
        }
        let receipt = self
            .account
            .with(move |db, key| Controller::new(db, key)?.receipt(&agreement_id, 1, true))
            .await?;
        bytes.truncate(bytes.len() - DATA.len());
        // Once the signed receipt is durable, preserve the verified delivery
        // across a lost acknowledgement. Its exact receipt can be replayed.
        self.cache.put(hash, bytes.clone()).await?;
        self.finish(hash, receipt).await?;
        Ok(BlobReply::Data(bytes))
    }
}

#[async_trait]
impl CreditForwardRoute for CreditBlobRoute {
    async fn quote_upstream(
        &self,
        hash: Hash,
        htl: u8,
        max_sat: u64,
    ) -> Result<Option<u64>, StoreError> {
        if let Some(cached) = self.cache.get(&hash).await? {
            if cached.len() <= BLOB_MAX_BYTES && sha256(&cached) == hash {
                return Ok(Some(0));
            }
        }
        let max = max_sat.min(self.max_sat);
        if max == 0 {
            return Ok(None);
        }
        match self.request_quote(hash, htl, max).await? {
            Some((offer, created_at)) => {
                let price = offer.payload.price_sat;
                self.store_cached_offer(hash, offer, created_at);
                Ok(Some(price))
            }
            None => Ok(None),
        }
    }

    async fn fetch_upstream(
        &self,
        hash: Hash,
        htl: u8,
        max_sat: u64,
    ) -> Result<BlobReply, StoreError> {
        self.fetch(hash, htl, Some(max_sat)).await
    }
}

#[async_trait]
impl BlobRoute for CreditBlobRoute {
    async fn route(&self, request: BlobRequest) -> Result<BlobReply, StoreError> {
        self.fetch(request.hash, request.htl, None).await
    }
    async fn route_with_context(
        &self,
        request: BlobRequest,
        context: BlobRouteContext,
    ) -> Result<BlobReply, StoreError> {
        tokio::time::timeout_at(
            context.deadline.into(),
            self.fetch(request.hash, request.htl, None),
        )
        .await
        .map_err(failed)?
    }
}
