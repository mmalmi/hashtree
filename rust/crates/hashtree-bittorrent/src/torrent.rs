pub use crate::ffi::Stats;
use crate::{
    ffi::{self, Native, RawMetadata},
    paid::{
        buyer::PaidBuyerRuntime, seller::PaidSeedRuntime, PaidClientConfig, PaidPeerStats,
        PaidSeedConfig, SellerPublicKey,
    },
    Error, File, NetworkOptions, Result, Snapshot, MAX_METADATA_BYTES, MAX_READ_BYTES,
};
use futures::TryStreamExt;
use hashtree_core::{Cid, HashTree, HashTreeConfig, Store};
use hashtree_paid_retrieval::PaidSeller;
use std::sync::{atomic::AtomicBool, Arc};
use std::time::Duration;
use tokio::sync::Mutex;

#[derive(Clone, Copy, Debug, Default)]
pub enum Format {
    V1,
    V2,
    #[default]
    Hybrid,
}

#[derive(Clone)]
pub struct Metadata {
    pub(crate) raw: Arc<RawMetadata>,
    files: Arc<Vec<File>>,
    snapshot: Option<Snapshot>,
}
impl Metadata {
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        if bytes.is_empty() || bytes.len() > MAX_METADATA_BYTES {
            return Err(Error::Invalid(
                "torrent metadata exceeds size limit or is empty".into(),
            ));
        }
        Self::from_raw(RawMetadata::parse(bytes)?, None)
    }
    fn from_raw(raw: RawMetadata, snapshot: Option<Snapshot>) -> Result<Self> {
        let files = Arc::new(raw.files()?);
        Ok(Self {
            raw: Arc::new(raw),
            files,
            snapshot,
        })
    }
    /// Hash a snapshot without opening network sockets or writing a second copy.
    pub async fn create(
        mut snapshot: Snapshot,
        format: Format,
        piece_length: impl Into<Option<usize>>,
    ) -> Result<Self> {
        let piece_length = piece_length.into();
        if matches!(format, Format::Hybrid) && piece_length.is_none() {
            let packed =
                crate::create_torrent_from_snapshot(&snapshot, crate::PureFormat::Hybrid, None)
                    .await?;
            let raw = RawMetadata::parse(packed.torrent_bytes()?)?;
            // libtorrent reads real files by their full path, even a lone file
            // inside a multi-file torrent. Keep the underlying source index.
            if snapshot.files().len() == 1 && !snapshot.files()[0].path.contains('/') {
                snapshot.set_single_path(&packed.files[0].path);
            }
            return Self::from_raw(raw, Some(snapshot));
        }
        let piece_length = piece_length.unwrap_or(262144);
        if !(16 * 1024..=MAX_READ_BYTES).contains(&piece_length) || !piece_length.is_power_of_two()
        {
            return Err(Error::Invalid(
                "piece size must be a power of two between 16 KiB and 16 MiB".into(),
            ));
        }
        let runtime = tokio::runtime::Handle::current();
        let cancel = Arc::new(AtomicBool::new(false));
        let _guard = ffi::CancelOnDrop(cancel.clone());
        tokio::task::spawn_blocking(move || {
            let format = match format {
                Format::V1 => 1,
                Format::V2 => 2,
                Format::Hybrid => 0,
            };
            let raw =
                RawMetadata::create(&snapshot, format, piece_length as i32, runtime, &cancel)?;
            Self::from_raw(raw, Some(snapshot))
        })
        .await?
    }
    pub fn files(&self) -> &[File] {
        &self.files
    }
    /// Magnet-discovered metadata may not yet contain every v2 piece layer.
    /// Use the original magnet until a complete torrent file is available.
    pub fn torrent_bytes(&self) -> Result<Vec<u8>> {
        let bytes = self.raw.bytes();
        if bytes.is_empty() {
            Err(Error::Invalid(
                "use the source magnet; complete torrent metadata is not available".into(),
            ))
        } else {
            Ok(bytes)
        }
    }
    pub fn magnet(&self) -> Result<String> {
        self.raw.magnet()
    }
    pub fn piece_length(&self) -> usize {
        self.raw.piece_length()
    }
    pub fn has_v1(&self) -> bool {
        self.raw.has_v1()
    }
    pub fn has_v2(&self) -> bool {
        self.raw.has_v2()
    }
    pub fn num_pieces(&self) -> usize {
        self.raw.num_pieces()
    }
    pub fn file(&self, index: usize) -> Result<&File> {
        if let Some(file) = self.files.get(index) {
            if file.index == index {
                return Ok(file);
            }
        }
        if let Ok(pos) = self.files.binary_search_by_key(&index, |f| f.index) {
            return Ok(&self.files[pos]);
        }
        self.files
            .iter()
            .find(|f| f.index == index)
            .ok_or_else(|| Error::Invalid("unknown torrent file".into()))
    }
}

/// A demand-driven reader. Only requested pieces are downloaded; memory is bounded
/// by the configured cache plus the current read and libtorrent's network buffers.
#[derive(Clone)]
pub struct Torrent {
    pub(crate) engine: Arc<Mutex<Native>>,
    metadata: Metadata,
    timeout_ms: u64,
    paid: Option<Arc<PaidBuyerRuntime>>,
}
impl Torrent {
    pub async fn open(metadata: Metadata, options: NetworkOptions) -> Result<Self> {
        options.validate()?;
        let runtime = tokio::runtime::Handle::current();
        let raw = metadata.raw.clone();
        let timeout_ms = options.timeout.as_millis() as u64;
        let engine = tokio::task::spawn_blocking(move || {
            Native::open(Some(&raw), None, None, &options, runtime)
        })
        .await??;
        Ok(Self {
            engine: Arc::new(Mutex::new(engine)),
            metadata,
            timeout_ms,
            paid: None,
        })
    }

    /// Open a torrent reader with opt-in BEP 10 `ht_pay` negotiation enabled.
    /// Free ordinary peers are still used first without spending funds; `ht_pay`
    /// sellers are paid only when needed within `paid.policy` and wallet caps.
    pub async fn open_paid(
        metadata: Metadata,
        options: NetworkOptions,
        paid: PaidClientConfig,
    ) -> Result<Self> {
        options.validate()?;
        let runtime = tokio::runtime::Handle::current();
        let raw = metadata.raw.clone();
        let timeout_ms = options.timeout.as_millis() as u64;
        let cache_bytes = options.cache_bytes;
        let discovery = options.dht || options.trackers;
        let (engine, bridge, events) = tokio::task::spawn_blocking(move || {
            Native::open_paid(Some(&raw), None, None, &options, runtime, false, false)
        })
        .await??;
        let paid_runtime = Arc::new(PaidBuyerRuntime::start(
            Some(&metadata),
            paid,
            cache_bytes,
            discovery,
            bridge,
            events,
        )?);
        Ok(Self {
            engine: Arc::new(Mutex::new(engine)),
            metadata,
            timeout_ms,
            paid: Some(paid_runtime),
        })
    }

    pub async fn magnet(magnet: &str, options: NetworkOptions) -> Result<Self> {
        if !magnet.starts_with("magnet:?") || magnet.len() > 64 * 1024 {
            return Err(Error::Invalid("invalid magnet URI".into()));
        }
        options.validate()?;
        let runtime = tokio::runtime::Handle::current();
        let magnet = magnet.to_owned();
        let timeout_ms = options.timeout.as_millis() as u64;
        let engine = tokio::task::spawn_blocking(move || {
            Native::open(None, Some(&magnet), None, &options, runtime)
        })
        .await??;
        let engine = Arc::new(Mutex::new(engine));
        let raw = ffi::invoke(engine.clone(), move |e, c| e.metadata(timeout_ms, c)).await?;
        Ok(Self {
            engine,
            metadata: Metadata::from_raw(raw, None)?,
            timeout_ms,
            paid: None,
        })
    }

    /// Open a magnet reader with opt-in BEP 10 `ht_pay` negotiation enabled.
    /// Metadata is first verified against the magnet's infohash before any
    /// `ht_pay` handshake or payment is initiated.
    pub async fn magnet_paid(
        magnet: &str,
        options: NetworkOptions,
        paid: PaidClientConfig,
    ) -> Result<Self> {
        if !magnet.starts_with("magnet:?") || magnet.len() > 64 * 1024 {
            return Err(Error::Invalid("invalid magnet URI".into()));
        }
        options.validate()?;
        let runtime = tokio::runtime::Handle::current();
        let magnet = magnet.to_owned();
        let timeout_ms = options.timeout.as_millis() as u64;
        let cache_bytes = options.cache_bytes;
        let discovery = options.dht || options.trackers;
        let (engine, bridge, events) = tokio::task::spawn_blocking(move || {
            Native::open_paid(None, Some(&magnet), None, &options, runtime, false, false)
        })
        .await??;
        let paid_runtime = Arc::new(PaidBuyerRuntime::start(
            None,
            paid,
            cache_bytes,
            discovery,
            bridge,
            events,
        )?);
        let engine = Arc::new(Mutex::new(engine));
        let raw = ffi::invoke(engine.clone(), move |e, c| e.metadata(timeout_ms, c)).await?;
        let metadata = Metadata::from_raw(raw, None)?;
        paid_runtime.set_metadata(&metadata)?;
        Ok(Self {
            engine,
            metadata,
            timeout_ms,
            paid: Some(paid_runtime),
        })
    }

    pub fn metadata(&self) -> &Metadata {
        &self.metadata
    }
    pub async fn connect(&self, peer: std::net::SocketAddr) -> Result<()> {
        ffi::invoke(self.engine.clone(), move |e, _| e.connect(peer)).await
    }
    pub async fn stats(&self) -> Result<Stats> {
        let mut stats = ffi::invoke(self.engine.clone(), |e, _| e.stats()).await?;
        if let Some(paid) = &self.paid {
            stats.cache_bytes = stats.cache_bytes.saturating_add(paid.cache_bytes());
        }
        Ok(stats)
    }
    /// Per-seller payment accounting (never exposes bearer ids or tokens).
    pub fn paid_stats(&self) -> Vec<PaidPeerStats> {
        self.paid.as_ref().map_or_else(Vec::new, |p| p.stats())
    }
    pub async fn read_range(&self, file: usize, offset: u64, len: usize) -> Result<Vec<u8>> {
        let size = self.metadata.file(file)?.size;
        if len > MAX_READ_BYTES || offset > size || len as u64 > size - offset {
            return Err(Error::Invalid("range exceeds file or read limit".into()));
        }
        if len == 0 {
            return Ok(Vec::new());
        }
        if let Some(paid) = &self.paid {
            return paid
                .read_range(
                    &self.engine,
                    &self.metadata,
                    file,
                    offset,
                    len,
                    Duration::from_millis(self.timeout_ms),
                )
                .await;
        }
        let timeout = self.timeout_ms;
        ffi::invoke(self.engine.clone(), move |e, c| {
            e.read(file, offset, len, timeout, c)
        })
        .await
    }
    /// Import one selected file using normal hashtree chunking and encryption.
    pub async fn materialize<S: Store>(
        &self,
        file: usize,
        config: HashTreeConfig<S>,
    ) -> Result<(Cid, u64)> {
        let size = self.metadata.file(file)?.size;
        let torrent = self.clone();
        let stream =
            futures::stream::try_unfold((torrent, 0u64), move |(torrent, offset)| async move {
                if offset == size {
                    return Ok::<_, std::io::Error>(None);
                }
                let len = (size - offset).min(2 * 1024 * 1024) as usize;
                let bytes = torrent
                    .read_range(file, offset, len)
                    .await
                    .map_err(std::io::Error::other)?;
                Ok(Some((bytes, (torrent, offset + len as u64))))
            })
            .into_async_read();
        futures::pin_mut!(stream);
        Ok(HashTree::new(config).put_stream(stream).await?)
    }
}

/// Seeding can only start with metadata hashed from an explicitly selected snapshot.
pub struct Seed {
    engine: Arc<Mutex<Native>>,
    metadata: Metadata,
    paid: Option<PaidSeedRuntime>,
}
impl Seed {
    pub async fn start(metadata: Metadata, options: NetworkOptions) -> Result<Self> {
        options.validate()?;
        let source = metadata.snapshot.clone().ok_or_else(|| {
            Error::Invalid("seeding requires metadata created from a verified snapshot".into())
        })?;
        let runtime = tokio::runtime::Handle::current();
        let raw = metadata.raw.clone();
        let native = tokio::task::spawn_blocking(move || {
            Native::open(Some(&raw), None, Some(source), &options, runtime)
        })
        .await??;
        Ok(Self {
            engine: Arc::new(Mutex::new(native)),
            metadata,
            paid: None,
        })
    }

    /// Start a seeder with opt-in BEP 10 `ht_pay` payment gating enabled.
    /// Zero grace is enforced for strangers; every purchased piece or v2 block
    /// is gated individually even after unchoking the peer.
    pub async fn start_paid(
        metadata: Metadata,
        options: NetworkOptions,
        paid: PaidSeedConfig,
    ) -> Result<Self> {
        options.validate()?;
        paid.validate()?;
        let source = metadata.snapshot.clone().ok_or_else(|| {
            Error::Invalid("seeding requires metadata created from a verified snapshot".into())
        })?;
        let runtime = tokio::runtime::Handle::current();
        let raw = metadata.raw.clone();
        let paying_only = paid.paying_only;
        let snapshot_for_paid = source.clone();
        let (native, bridge, events) = tokio::task::spawn_blocking(move || {
            Native::open_paid(
                Some(&raw),
                None,
                Some(source),
                &options,
                runtime,
                true,
                paying_only,
            )
        })
        .await??;
        let paid_runtime =
            PaidSeedRuntime::start(&metadata, snapshot_for_paid, paid, bridge, events)?;
        Ok(Self {
            engine: Arc::new(Mutex::new(native)),
            metadata,
            paid: Some(paid_runtime),
        })
    }

    pub fn metadata(&self) -> &Metadata {
        &self.metadata
    }
    pub fn seller_public_key(&self) -> Option<SellerPublicKey> {
        self.paid.as_ref().map(PaidSeedRuntime::public_key)
    }
    pub fn paid_seller(&self) -> Option<&PaidSeller> {
        self.paid.as_ref().map(PaidSeedRuntime::seller)
    }
    pub async fn stats(&self) -> Result<Stats> {
        ffi::invoke(self.engine.clone(), |e, _| e.stats()).await
    }
    pub async fn connect(&self, peer: std::net::SocketAddr) -> Result<()> {
        ffi::invoke(self.engine.clone(), move |e, _| e.connect(peer)).await
    }
}
