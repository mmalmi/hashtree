//! Hashtree glue for the selling side: blobs from a source `BlobRoute`.

use std::collections::HashSet;
use std::io;
use std::sync::{Arc, Mutex};

use hashtree_core::{sha256, BlobReply, BlobRequest, BlobRoute, Hash, BLOB_MAX_BYTES};

use crate::ledger::AccountBalance;
use crate::message::{AccountId, ContentHash, Credit, ErrorCode, Payment, Quote, Reply, Request};
use crate::seller::{account_for_peer, PaidSeller, PaymentReceiver, ProviderConfig, Sale};
use crate::store::LedgerStore;

/// Optional metadata probe returning the authorized byte size of a blob before
/// loading its body bytes (so unfunded probes quote without reading 16 MiB and
/// private blobs return `NoResult` without touching the backing store).
pub type BlobSizeProbe = Arc<dyn Fn(&Hash) -> Option<u64> + Send + Sync>;

/// Answers paid-retrieval requests for Hashtree blobs. Cheap to clone.
///
/// `source` must return hash-verified data, as `StoreBlobRoute` does.
#[derive(Clone)]
pub struct PaidBlobProvider {
    source: Arc<dyn BlobRoute>,
    seller: PaidSeller,
    /// Accounts bound to transport-authenticated peers; unauthenticated
    /// requests may never reference them by explicit bearer id.
    peer_accounts: Arc<Mutex<HashSet<AccountId>>>,
    size_probe: Option<BlobSizeProbe>,
}

impl PaidBlobProvider {
    /// A provider whose accounts live in memory only.
    pub fn new(
        source: Arc<dyn BlobRoute>,
        receiver: Arc<dyn PaymentReceiver>,
        config: ProviderConfig,
    ) -> Self {
        Self {
            source,
            seller: PaidSeller::new(receiver, config),
            peer_accounts: Arc::new(Mutex::new(HashSet::new())),
            size_probe: None,
        }
    }

    /// A provider whose accounts, credited payments and tokens are kept in
    /// `store` and restored from it.
    pub fn open(
        source: Arc<dyn BlobRoute>,
        receiver: Arc<dyn PaymentReceiver>,
        config: ProviderConfig,
        store: Arc<dyn LedgerStore>,
    ) -> io::Result<Self> {
        Ok(Self {
            source,
            seller: PaidSeller::open(receiver, config, store)?,
            peer_accounts: Arc::new(Mutex::new(HashSet::new())),
            size_probe: None,
        })
    }

    /// Attach a metadata size probe so missing/unauthorized hashes return
    /// `NoResult` and unfunded probes return `Quote` without reading the blob body.
    pub fn with_size_probe(mut self, probe: BlobSizeProbe) -> Self {
        self.size_probe = Some(probe);
        self
    }

    /// The accounts and payment handling behind this provider.
    pub fn seller(&self) -> &PaidSeller {
        &self.seller
    }

    /// Every account as it stands now.
    pub fn accounts(&self) -> Vec<AccountBalance> {
        self.seller.accounts()
    }

    /// Load accounts into a provider that has no store.
    pub fn restore_accounts(&self, accounts: &[AccountBalance]) {
        self.seller.restore_accounts(accounts);
    }

    /// Write charges that are not in the store yet; see [`PaidSeller::flush`].
    pub fn flush(&self) -> io::Result<()> {
        self.seller.flush()
    }

    /// Answer one encoded request with one encoded reply. `peer` is the
    /// transport-authenticated identity of the sender, if there is one; a
    /// request that names no account is charged to that identity.
    pub async fn handle(&self, peer: Option<&str>, request: &[u8]) -> Vec<u8> {
        let reply = match Request::decode(request) {
            Err(error) => Reply::error(ErrorCode::Bad, error.0),
            Ok(Request::Get {
                hash,
                account,
                max_msat,
                htl,
                payment,
            }) => match self.resolve_account(account, peer) {
                Ok(account) => self.get(peer, hash, account, max_msat, htl, payment).await,
                Err(reply) => reply,
            },
            Ok(Request::Pay { account, payment }) => match self.resolve_account(account, peer) {
                Ok(account) => self.seller.pay(account, payment).await,
                Err(reply) => reply,
            },
        };
        reply.encode()
    }

    fn resolve_account(
        &self,
        account: Option<AccountId>,
        peer: Option<&str>,
    ) -> Result<AccountId, Reply> {
        if let Some(peer) = peer {
            let derived = match account {
                None => account_for_peer(peer),
                Some(explicit) => {
                    let default_id = account_for_peer(peer);
                    if explicit == default_id {
                        default_id
                    } else {
                        account_for_peer_subaccount(peer, explicit)
                    }
                }
            };
            self.peer_accounts
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .insert(derived);
            return Ok(derived);
        }
        let Some(explicit) = account else {
            return Err(no_account());
        };
        if self
            .peer_accounts
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .contains(&explicit)
        {
            return Err(Reply::error(
                ErrorCode::Bad,
                "account belongs to an authenticated peer",
            ));
        }
        Ok(explicit)
    }

    async fn get(
        &self,
        peer: Option<&str>,
        content: ContentHash,
        account: AccountId,
        max_msat: u64,
        htl: u8,
        payment: Option<Payment>,
    ) -> Reply {
        // Hashtree blobs are addressed by SHA-256 only.
        let Some(hash) = content.sha256() else {
            return Reply::NoResult { hash: content };
        };
        if let Some(probe) = &self.size_probe {
            let Some(size) = probe(&hash) else {
                return Reply::NoResult { hash: content };
            };
            if size as usize > BLOB_MAX_BYTES {
                return Reply::NoResult { hash: content };
            }
            if payment.is_none()
                && !self
                    .seller
                    .can_cover(&account, peer, &content, size, max_msat)
            {
                return match self.seller.charge(&account, peer, content, size, max_msat) {
                    Sale::Quote(quote) => Reply::Quote(quote),
                    Sale::Full => Reply::error(ErrorCode::Full, "no room for another account"),
                    Sale::Charged { .. } => {
                        unreachable!("can_cover was false")
                    }
                };
            }
        }
        let data = match self.source.route(BlobRequest { hash, htl }).await {
            Ok(BlobReply::Data(data)) if data.len() <= BLOB_MAX_BYTES => data,
            Ok(_) => return Reply::NoResult { hash: content },
            Err(_) => return Reply::error(ErrorCode::Retry, "the blob source failed"),
        };
        // A carried payment is credited first, so that it can pay for this
        // blob. A payment that fails answers the whole request.
        let credit = match payment {
            None => None,
            Some(payment) => match self.seller.pay(account, payment).await {
                Reply::Paid {
                    payment,
                    credited_msat,
                    ..
                } => Some(Credit {
                    payment,
                    credited_msat,
                }),
                refused => return refused,
            },
        };
        match self
            .seller
            .charge(&account, peer, content, data.len() as u64, max_msat)
        {
            Sale::Charged {
                charged_msat,
                balance_msat,
                duplicate,
            } => Reply::Data {
                hash: content,
                charged_msat,
                balance_msat,
                duplicate,
                credit,
                data,
            },
            Sale::Quote(quote) => Reply::Quote(Quote { credit, ..quote }),
            Sale::Full => Reply::error(ErrorCode::Full, "no room for another account"),
        }
    }
}

fn account_for_peer_subaccount(peer: &str, explicit: AccountId) -> AccountId {
    const DOMAIN: &[u8] = b"hashtree-paid-retrieval-peer-subaccount-v1\0";
    let mut input = Vec::with_capacity(DOMAIN.len() + peer.len() + 1 + explicit.len());
    input.extend_from_slice(DOMAIN);
    input.extend_from_slice(peer.as_bytes());
    input.push(0);
    input.extend_from_slice(&explicit);
    sha256(&input)
}

fn no_account() -> Reply {
    Reply::error(ErrorCode::Bad, "an account is needed on this carrier")
}
