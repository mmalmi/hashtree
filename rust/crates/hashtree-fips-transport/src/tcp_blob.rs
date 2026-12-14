use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use crate::recent_requesters::RecentRequesters;
use async_trait::async_trait;
use fips_core::discovery::local::LocalInstanceCapability;
use fips_core::{FipsEndpoint, FipsEndpointError, NodeError, PeerIdentity};
use fips_tcp::{Config as TcpConfig, ConnectionId, StackError, State};
use fips_tcp_endpoint::{AdapterError, FipsTcpEndpoint};
use hashtree_core::{
    decode_blob_reply_header, decode_blob_request, encode_blob_reply_header, encode_blob_request,
    BlobCodecError, BlobReply, BlobReplyHeader, BlobRequest, BlobRoute, Hash, MemoryStore, Store,
    StoreBlobRoute, StoreError, BLOB_MAX_BYTES, BLOB_MAX_HTL, BLOB_REPLY_HEADER_BYTES,
    BLOB_REQUEST_BYTES,
};
use sha2::{Digest, Sha256};
use thiserror::Error;
use tokio::sync::{mpsc, oneshot};
use tokio::task::{AbortHandle, Id as TaskId, JoinError, JoinHandle, JoinSet};
use tokio::time::Instant;

/// Reserved discovery capability for this protocol.
///
/// Advertised binds couple this capability to the live FSP registration. That
/// coupling requires the corrected versioned FIPS/fips-tcp release.
pub const TCP_BLOB_CAPABILITY: &str = "hashtree.blob/1";
pub const TCP_BLOB_SERVICE_PORT: u16 = 39_018;
pub const TCP_BLOB_MAX_BYTES: usize = BLOB_MAX_BYTES;
const IO_CHUNK_BYTES: usize = 64 * 1024;
const MAX_QUEUED_COMMANDS: usize = 16;
const COMMAND_CHANNEL_CAPACITY: usize = MAX_QUEUED_COMMANDS / 2;
const PENDING_COMMAND_CAPACITY: usize = MAX_QUEUED_COMMANDS - COMMAND_CHANNEL_CAPACITY;
const MAX_TCP_CONNECTIONS: usize = 32;
const MAX_SERVER_CONNECTIONS: usize = 8;
pub(crate) const MAX_OUTBOUND_GETS: usize = 4;
const MAX_STORE_LOADS: usize = 4;
const ACTIVE_POLL_INTERVAL: Duration = Duration::from_millis(10);
const CONNECT_RETRY_DELAY_MS: u64 = 50;
const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_millis(5_500);
const MAX_IDLE_CONNS_PER_PEER: usize = MAX_OUTBOUND_GETS;
const MAX_TOTAL_IDLE_CONNS: usize = MAX_TCP_CONNECTIONS / 2;

static NEXT_ISN_SEED: AtomicU64 = AtomicU64::new(0x4854_5245_4554_4350);

tokio::task_local! {
    /// The authenticated previous hop while serving this hash on this task.
    pub(crate) static INBOUND_BLOB_PEER: (BlobRequest, PeerIdentity);
}

/// Authenticated peer currently requesting an inbound blob on this task, if any.
pub fn current_inbound_blob_peer() -> Option<PeerIdentity> {
    INBOUND_BLOB_PEER.try_with(|(_, peer)| *peer).ok()
}

/// Callback invoked after an outbound blob reply from `peer` passes SHA-256 verification.
pub type VerifiedDownloadCallback = Arc<dyn Fn(PeerIdentity, usize) + Send + Sync>;

/// Hash-verified Hashtree blobs carried by one bounded TCP/FIPS actor.
///
/// Each [`Self::get`] targets one explicit peer and caches verified remote
/// bytes in the supplied store. Ordinary binds preserve the general transport's
/// any-authenticated-peer behavior; same-host wrappers choose stricter inbound
/// policies when they bind it.
pub struct TcpBlobTransport<S: Store + ?Sized + 'static = MemoryStore> {
    store: Arc<S>,
    pub(crate) recent_requesters: Arc<RecentRequesters>,
    on_verified_download: Option<VerifiedDownloadCallback>,
    commands: mpsc::Sender<Command>,
    task: Option<JoinHandle<Result<(), TcpBlobTransportError>>>,
}

/// One authenticated peer exposed through the shared blob-routing contract.
pub struct TcpBlobPeerRoute<S: Store + ?Sized + 'static = MemoryStore> {
    transport: Arc<TcpBlobTransport<S>>,
    peer: PeerIdentity,
}

/// A non-owning peer route for compositions where the transport's inbound
/// route points back to the resolver that contains this route.
pub struct WeakTcpBlobPeerRoute<S: Store + ?Sized + 'static = MemoryStore> {
    transport: Weak<TcpBlobTransport<S>>,
    peer: PeerIdentity,
}

/// Synchronous admission policy evaluated for every authenticated inbound
/// blob session. Captured state may be updated by the owning application.
pub type InboundBlobPolicy = Arc<dyn Fn(PeerIdentity) -> bool + Send + Sync>;

fn allow_all_inbound() -> InboundBlobPolicy {
    Arc::new(|_| true)
}

fn deny_all_inbound() -> InboundBlobPolicy {
    Arc::new(|_| false)
}

/// Runtime limits for a TCP/FIPS blob service.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TcpBlobTransportConfig {
    /// Maximum time without application-level connection progress.
    /// Positive reads, writes, establishment, and store completion refresh it.
    pub idle_timeout: Duration,
}

impl Default for TcpBlobTransportConfig {
    fn default() -> Self {
        Self {
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
        }
    }
}

#[derive(Debug, Error)]
pub enum TcpBlobTransportError {
    #[error("TCP/FIPS blob transport is closed")]
    Closed,
    #[error("TCP/FIPS transport failed: {0}")]
    Transport(String),
    #[error("invalid TCP/FIPS blob protocol: {0}")]
    Protocol(&'static str),
    #[error("TCP/FIPS blob response size {0} exceeds the 16 MiB limit")]
    BlobTooLarge(usize),
    #[error("TCP/FIPS blob hash mismatch")]
    HashMismatch,
    #[error("TCP/FIPS blob request timed out")]
    Timeout,
    #[error("invalid TCP/FIPS blob transport config: {0}")]
    InvalidConfig(&'static str),
    #[error("store failed: {0}")]
    Store(#[from] StoreError),
    #[error("TCP/FIPS blob actor failed: {0}")]
    Task(#[from] JoinError),
}

impl TcpBlobTransport<MemoryStore> {
    pub async fn in_memory(endpoint: Arc<FipsEndpoint>) -> Result<Self, TcpBlobTransportError> {
        Self::bind(endpoint, Arc::new(MemoryStore::new())).await
    }
}

impl<S: Store + ?Sized + 'static> TcpBlobTransport<S> {
    pub async fn bind(
        endpoint: Arc<FipsEndpoint>,
        store: Arc<S>,
    ) -> Result<Self, TcpBlobTransportError> {
        Self::bind_with_config(endpoint, store, TcpBlobTransportConfig::default()).await
    }

    /// Bind the blob service with an explicit idle timeout.
    pub async fn bind_with_config(
        endpoint: Arc<FipsEndpoint>,
        store: Arc<S>,
        transport_config: TcpBlobTransportConfig,
    ) -> Result<Self, TcpBlobTransportError> {
        let route = Arc::new(StoreBlobRoute::new(store.clone()));
        Self::bind_internal(
            endpoint,
            store,
            route,
            transport_config,
            None,
            allow_all_inbound(),
            None,
        )
        .await
    }

    /// Bind a blob service backed by a route that may resolve beyond the local
    /// cache. The request, including its HTL, is passed to the route unchanged.
    pub async fn bind_route(
        endpoint: Arc<FipsEndpoint>,
        store: Arc<S>,
        route: Arc<dyn BlobRoute>,
    ) -> Result<Self, TcpBlobTransportError> {
        Self::bind_route_with_config(endpoint, store, route, TcpBlobTransportConfig::default())
            .await
    }

    /// Bind a route-backed blob service with an explicit idle timeout.
    pub async fn bind_route_with_config(
        endpoint: Arc<FipsEndpoint>,
        store: Arc<S>,
        route: Arc<dyn BlobRoute>,
        transport_config: TcpBlobTransportConfig,
    ) -> Result<Self, TcpBlobTransportError> {
        Self::bind_internal(
            endpoint,
            store,
            route,
            transport_config,
            None,
            allow_all_inbound(),
            None,
        )
        .await
    }

    /// Bind a route-backed service with caller-owned authenticated-peer
    /// admission. The policy is re-evaluated for each new inbound session.
    pub async fn bind_route_with_config_and_policy(
        endpoint: Arc<FipsEndpoint>,
        store: Arc<S>,
        route: Arc<dyn BlobRoute>,
        transport_config: TcpBlobTransportConfig,
        inbound_policy: InboundBlobPolicy,
    ) -> Result<Self, TcpBlobTransportError> {
        Self::bind_internal(
            endpoint,
            store,
            route,
            transport_config,
            None,
            inbound_policy,
            None,
        )
        .await
    }

    /// Bind a client-only transport that rejects every inbound TCP session.
    pub async fn bind_client_with_config(
        endpoint: Arc<FipsEndpoint>,
        store: Arc<S>,
        transport_config: TcpBlobTransportConfig,
    ) -> Result<Self, TcpBlobTransportError> {
        let route = Arc::new(StoreBlobRoute::new(store.clone()));
        Self::bind_internal(
            endpoint,
            store,
            route,
            transport_config,
            None,
            deny_all_inbound(),
            None,
        )
        .await
    }

    /// Bind and advertise this store as a reusable same-host blob service.
    pub async fn bind_advertised_with_config(
        endpoint: Arc<FipsEndpoint>,
        store: Arc<S>,
        transport_config: TcpBlobTransportConfig,
        priority: i16,
    ) -> Result<Self, TcpBlobTransportError> {
        let route = Arc::new(StoreBlobRoute::new(store.clone()));
        Self::bind_internal(
            endpoint,
            store,
            route,
            transport_config,
            Some(priority),
            allow_all_inbound(),
            None,
        )
        .await
    }

    /// Bind and advertise a route-backed reusable blob service.
    pub async fn bind_advertised_route_with_config(
        endpoint: Arc<FipsEndpoint>,
        store: Arc<S>,
        route: Arc<dyn BlobRoute>,
        transport_config: TcpBlobTransportConfig,
        priority: i16,
    ) -> Result<Self, TcpBlobTransportError> {
        Self::bind_internal(
            endpoint,
            store,
            route,
            transport_config,
            Some(priority),
            allow_all_inbound(),
            None,
        )
        .await
    }

    /// Bind and advertise a route-backed service with caller-owned
    /// authenticated-peer admission.
    pub async fn bind_advertised_route_with_config_and_policy(
        endpoint: Arc<FipsEndpoint>,
        store: Arc<S>,
        route: Arc<dyn BlobRoute>,
        transport_config: TcpBlobTransportConfig,
        priority: i16,
        inbound_policy: InboundBlobPolicy,
    ) -> Result<Self, TcpBlobTransportError> {
        Self::bind_internal(
            endpoint,
            store,
            route,
            transport_config,
            Some(priority),
            inbound_policy,
            None,
        )
        .await
    }

    /// Bind and advertise a route-backed service with optional inbound admission
    /// and a callback invoked whenever an outbound blob from a peer passes SHA-256 verification.
    pub async fn bind_advertised_route_with_observer(
        endpoint: Arc<FipsEndpoint>,
        store: Arc<S>,
        route: Arc<dyn BlobRoute>,
        transport_config: TcpBlobTransportConfig,
        priority: i16,
        inbound_policy: InboundBlobPolicy,
        on_verified_download: Option<VerifiedDownloadCallback>,
    ) -> Result<Self, TcpBlobTransportError> {
        Self::bind_internal(
            endpoint,
            store,
            route,
            transport_config,
            Some(priority),
            inbound_policy,
            on_verified_download,
        )
        .await
    }

    async fn bind_internal(
        endpoint: Arc<FipsEndpoint>,
        store: Arc<S>,
        route: Arc<dyn BlobRoute>,
        transport_config: TcpBlobTransportConfig,
        advertise_priority: Option<i16>,
        inbound_policy: InboundBlobPolicy,
        on_verified_download: Option<VerifiedDownloadCallback>,
    ) -> Result<Self, TcpBlobTransportError> {
        if transport_config.idle_timeout.is_zero() {
            return Err(TcpBlobTransportError::InvalidConfig(
                "idle timeout must be non-zero",
            ));
        }
        let config = TcpConfig {
            max_connections: MAX_TCP_CONNECTIONS,
            time_wait_ms: 1_000,
            ..TcpConfig::default()
        };
        let isn_seed = NEXT_ISN_SEED.fetch_add(0x9e37_79b9_7f4a_7c15, Ordering::Relaxed);
        let tcp = match advertise_priority {
            Some(priority) => {
                let capability =
                    LocalInstanceCapability::service(TCP_BLOB_CAPABILITY, TCP_BLOB_SERVICE_PORT)
                        .with_priority(priority);
                FipsTcpEndpoint::bind_with_capability(endpoint, capability, config, isn_seed)
                    .await
                    .map_err(transport_error)?
            }
            None => FipsTcpEndpoint::bind(endpoint, TCP_BLOB_SERVICE_PORT, config, isn_seed)
                .await
                .map_err(transport_error)?,
        };
        let (commands, command_rx) = mpsc::channel(COMMAND_CHANNEL_CAPACITY);
        let recent_requesters = Arc::new(RecentRequesters::default());
        let actor = TcpBlobActor {
            recent_requesters: recent_requesters.clone(),
            tcp,
            inbound_policy,
            route,
            commands: command_rx,
            pending_commands: VecDeque::with_capacity(PENDING_COMMAND_CAPACITY),
            active_gets: Vec::with_capacity(MAX_OUTBOUND_GETS),
            idle_connections: HashMap::new(),
            idle_connection_count: 0,
            servers: HashMap::with_capacity(MAX_SERVER_CONNECTIONS),
            store_loads: JoinSet::new(),
            store_load_connections: HashMap::new(),
            started: Instant::now(),
            idle_timeout_ms: duration_ms(transport_config.idle_timeout),
        };
        let task = tokio::spawn(actor.run());
        Ok(Self {
            store,
            recent_requesters,
            on_verified_download,
            commands,
            task: Some(task),
        })
    }

    /// Return a verified local or remote blob. `Ok(None)` is reserved for an
    /// explicit protocol-level miss; connection and integrity failures are errors.
    pub async fn get(
        &self,
        hash: &Hash,
        peer: PeerIdentity,
    ) -> Result<Option<Vec<u8>>, TcpBlobTransportError> {
        if let Some(data) = self.store.get(hash).await? {
            if !verify_hash(&data, hash) {
                return Err(TcpBlobTransportError::HashMismatch);
            }
            return Ok(Some(data));
        }

        self.fetch_from_peer(hash, peer).await
    }

    /// Fetch directly from one authenticated peer and cache a verified hit.
    /// Unlike [`Self::get`], this skips the local lookup so a coordinator can
    /// race multiple discovered providers without serial local-store reads.
    pub async fn fetch_from_peer(
        &self,
        hash: &Hash,
        peer: PeerIdentity,
    ) -> Result<Option<Vec<u8>>, TcpBlobTransportError> {
        match self
            .request_from_peer(
                BlobRequest {
                    hash: *hash,
                    htl: 0,
                },
                peer,
            )
            .await?
        {
            BlobReply::Data(data) => {
                self.store.put(*hash, data.clone()).await?;
                Ok(Some(data))
            }
            BlobReply::NoResult => Ok(None),
        }
    }

    pub(crate) async fn request_from_peer(
        &self,
        request: BlobRequest,
        peer: PeerIdentity,
    ) -> Result<BlobReply, TcpBlobTransportError> {
        if request.htl > BLOB_MAX_HTL {
            return Err(TcpBlobTransportError::Protocol(
                "request HTL exceeds the Hashtree protocol bound",
            ));
        }
        let (reply, result) = oneshot::channel();
        self.commands
            .send(Command::Get {
                peer,
                request,
                reply,
            })
            .await
            .map_err(|_| TcpBlobTransportError::Closed)?;
        let reply = result.await.map_err(|_| TcpBlobTransportError::Closed)??;
        // Verify payload SHA-256 on the caller task rather than stalling the
        // single-threaded TCP/FIPS actor loop.
        if let BlobReply::Data(ref data) = reply {
            if !verify_hash(data, &request.hash) {
                return Err(TcpBlobTransportError::HashMismatch);
            }
            if let Some(observer) = &self.on_verified_download {
                observer(peer, data.len());
            }
        }
        Ok(reply)
    }

    pub fn route_to(self: &Arc<Self>, peer: PeerIdentity) -> TcpBlobPeerRoute<S> {
        TcpBlobPeerRoute {
            transport: self.clone(),
            peer,
        }
    }

    pub fn weak_route_to(self: &Arc<Self>, peer: PeerIdentity) -> WeakTcpBlobPeerRoute<S> {
        WeakTcpBlobPeerRoute {
            transport: Arc::downgrade(self),
            peer,
        }
    }

    pub async fn shutdown(mut self) -> Result<(), TcpBlobTransportError> {
        let (reply, stopped) = oneshot::channel();
        let sent = self
            .commands
            .send(Command::Shutdown { reply })
            .await
            .is_ok();
        if sent {
            let _ = stopped.await;
        }
        let Some(task) = self.task.take() else {
            return Ok(());
        };
        task.await??;
        Ok(())
    }
}

#[async_trait]
impl<S: Store + ?Sized + 'static> BlobRoute for TcpBlobPeerRoute<S> {
    async fn route(&self, request: BlobRequest) -> Result<BlobReply, StoreError> {
        self.transport
            .request_from_peer(request, self.peer)
            .await
            .map_err(|error| StoreError::Other(error.to_string()))
    }
}

#[async_trait]
impl<S: Store + ?Sized + 'static> BlobRoute for WeakTcpBlobPeerRoute<S> {
    async fn route(&self, request: BlobRequest) -> Result<BlobReply, StoreError> {
        self.transport
            .upgrade()
            .ok_or_else(|| StoreError::Other("TCP/FIPS blob transport is closed".to_string()))?
            .request_from_peer(request, self.peer)
            .await
            .map_err(|error| StoreError::Other(error.to_string()))
    }
}

impl<S: Store + ?Sized + 'static> Drop for TcpBlobTransport<S> {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

enum Command {
    Get {
        peer: PeerIdentity,
        request: BlobRequest,
        reply: oneshot::Sender<Result<BlobReply, TcpBlobTransportError>>,
    },
    Shutdown {
        reply: oneshot::Sender<()>,
    },
}

struct PendingGet {
    peer: PeerIdentity,
    blob: BlobRequest,
    reply: oneshot::Sender<Result<BlobReply, TcpBlobTransportError>>,
}

struct ActiveGet {
    request: PendingGet,
    connection: Option<ConnectionId>,
    reused_connection: bool,
    deadline_ms: u64,
    phase: ClientPhase,
}

enum ClientPhase {
    WaitingToConnect { retry_at_ms: u64 },
    Connecting,
    WritingRequest { offset: usize },
    ReadingHeader { bytes: Vec<u8> },
    ReadingBody { size: usize, bytes: Vec<u8> },
}

struct ServerConnection {
    peer: PeerIdentity,
    deadline_ms: u64,
    phase: ServerPhase,
}

enum ServerPhase {
    ReadingRequest {
        bytes: Vec<u8>,
    },
    WaitingForStore {
        request: BlobRequest,
    },
    LoadingStore {
        request: BlobRequest,
        task_id: TaskId,
        abort: AbortHandle,
    },
    WritingResponse {
        header: [u8; BLOB_REPLY_HEADER_BYTES],
        header_offset: usize,
        data: Option<Vec<u8>>,
        data_offset: usize,
    },
}

struct StoreLoad {
    connection: ConnectionId,
    result: Result<BlobReply, StoreError>,
}

struct IdleConnection {
    connection: ConnectionId,
    expires_at_ms: u64,
}

struct TcpBlobActor {
    recent_requesters: Arc<RecentRequesters>,
    tcp: FipsTcpEndpoint,
    inbound_policy: InboundBlobPolicy,
    route: Arc<dyn BlobRoute>,
    commands: mpsc::Receiver<Command>,
    pending_commands: VecDeque<Command>,
    active_gets: Vec<ActiveGet>,
    idle_connections: HashMap<[u8; 16], VecDeque<IdleConnection>>,
    idle_connection_count: usize,
    servers: HashMap<ConnectionId, ServerConnection>,
    store_loads: JoinSet<StoreLoad>,
    store_load_connections: HashMap<TaskId, ConnectionId>,
    started: Instant,
    idle_timeout_ms: u64,
}

impl TcpBlobActor {
    async fn run(mut self) -> Result<(), TcpBlobTransportError> {
        loop {
            let now_ms = self.now_ms();
            let wakeup_delay = self.next_wakeup_delay(now_ms);
            tokio::select! {
                received = self.tcp.receive(now_ms) => {
                    received.map_err(transport_error)?;
                }
                command = self.commands.recv(), if self.pending_commands.len() < PENDING_COMMAND_CAPACITY => {
                    let Some(command) = command else {
                        return Ok(());
                    };
                    self.pending_commands.push_back(command);
                }
                completed = self.store_loads.join_next_with_id(), if !self.store_loads.is_empty() => {
                    self.handle_store_load_completion(completed, now_ms).await;
                }
                _ = async {
                    if let Some(delay) = wakeup_delay {
                        tokio::time::sleep(delay).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {
                    let poll_now = self.now_ms();
                    self.tcp.poll(poll_now).await.map_err(transport_error)?;
                }
            }

            let now_ms = self.now_ms();
            self.reap_idle_connections(now_ms).await;
            self.accept_connections(now_ms).await;
            self.drive_servers(now_ms).await;
            self.start_store_loads();
            if self.handle_pending_commands(now_ms).await {
                return Ok(());
            }
            self.drive_clients(now_ms).await;
        }
    }

    fn now_ms(&self) -> u64 {
        self.started.elapsed().as_millis().min(u64::MAX as u128) as u64
    }

    fn has_application_work(&self) -> bool {
        !self.pending_commands.is_empty()
            || !self.active_gets.is_empty()
            || !self.servers.is_empty()
            || !self.store_loads.is_empty()
    }

    fn next_wakeup_delay(&self, now_ms: u64) -> Option<Duration> {
        let tcp_due = self.tcp.next_poll_at(now_ms);
        let idle_reap_due = self
            .idle_connections
            .values()
            .flatten()
            .map(|idle| idle.expires_at_ms)
            .min();
        let app_due = self
            .has_application_work()
            .then(|| now_ms.saturating_add(ACTIVE_POLL_INTERVAL.as_millis() as u64));
        tcp_blob_next_wakeup_delay(now_ms, tcp_due, idle_reap_due, app_due)
    }

    fn deadline_ms(&self, now_ms: u64) -> u64 {
        refreshed_deadline(now_ms, self.idle_timeout_ms)
    }

    async fn handle_pending_commands(&mut self, now_ms: u64) -> bool {
        self.pending_commands.retain(|command| match command {
            Command::Get { reply, .. } => !reply.is_closed(),
            Command::Shutdown { .. } => true,
        });

        if let Some(position) = self
            .pending_commands
            .iter()
            .position(|command| matches!(command, Command::Shutdown { .. }))
        {
            let Command::Shutdown { reply } = self
                .pending_commands
                .remove(position)
                .expect("shutdown command position")
            else {
                unreachable!("located command is shutdown");
            };
            self.shutdown_actor(now_ms).await;
            let _ = reply.send(());
            return true;
        }

        while self.active_gets.len() < MAX_OUTBOUND_GETS {
            let Some(command) = self.pending_commands.pop_front() else {
                break;
            };
            let Command::Get {
                peer,
                request,
                reply,
            } = command
            else {
                unreachable!("shutdown commands are handled first");
            };
            if !reply.is_closed() {
                let request = PendingGet {
                    peer,
                    blob: request,
                    reply,
                };
                self.active_gets.push(ActiveGet {
                    request,
                    connection: None,
                    reused_connection: false,
                    deadline_ms: self.deadline_ms(now_ms),
                    phase: ClientPhase::WaitingToConnect {
                        retry_at_ms: now_ms,
                    },
                });
            }
        }
        false
    }

    async fn shutdown_actor(&mut self, now_ms: u64) {
        for server in self.servers.values() {
            if let ServerPhase::LoadingStore { abort, .. } = &server.phase {
                abort.abort();
            }
        }
        let mut store_loads = std::mem::take(&mut self.store_loads);
        store_loads.abort_all();
        tokio::spawn(async move {
            store_loads.shutdown().await;
        });
        self.store_load_connections.clear();

        let mut connections = self.servers.keys().copied().collect::<Vec<_>>();
        connections.extend(
            self.active_gets
                .iter()
                .filter_map(|active| active.connection),
        );
        for pool in self.idle_connections.values() {
            connections.extend(pool.iter().map(|idle| idle.connection));
        }
        for connection in connections {
            let _ = self.tcp.close(connection, now_ms).await;
        }
        self.servers.clear();
        self.active_gets.clear();
        self.idle_connections.clear();
        self.idle_connection_count = 0;
        self.pending_commands.clear();
    }

    async fn reap_idle_connections(&mut self, now_ms: u64) {
        if self.idle_connection_count == 0 {
            return;
        }
        let mut to_close = Vec::new();
        self.idle_connections.retain(|_, pool| {
            pool.retain(|idle| {
                let alive = now_ms < idle.expires_at_ms
                    && self.tcp.state(idle.connection) == Some(State::Established)
                    && !self.tcp.is_read_closed(idle.connection);
                if !alive {
                    to_close.push(idle.connection);
                    self.idle_connection_count = self.idle_connection_count.saturating_sub(1);
                }
                alive
            });
            !pool.is_empty()
        });
        for connection in to_close {
            let _ = self.tcp.close(connection, now_ms).await;
        }
    }

    async fn take_idle_connection(
        &mut self,
        peer: PeerIdentity,
        now_ms: u64,
    ) -> Option<ConnectionId> {
        let key = *peer.node_addr().as_bytes();
        let mut to_close = Vec::new();
        let mut found = None;
        if let Some(pool) = self.idle_connections.get_mut(&key) {
            while let Some(idle) = pool.pop_front() {
                self.idle_connection_count = self.idle_connection_count.saturating_sub(1);
                if now_ms < idle.expires_at_ms
                    && self.tcp.state(idle.connection) == Some(State::Established)
                    && !self.tcp.is_read_closed(idle.connection)
                {
                    found = Some(idle.connection);
                    break;
                }
                to_close.push(idle.connection);
            }
            if pool.is_empty() {
                self.idle_connections.remove(&key);
            }
        }
        for connection in to_close {
            let _ = self.tcp.close(connection, now_ms).await;
        }
        found
    }

    async fn return_idle_connection(
        &mut self,
        peer: PeerIdentity,
        connection: ConnectionId,
        now_ms: u64,
    ) {
        if self.tcp.state(connection) != Some(State::Established)
            || self.tcp.is_read_closed(connection)
        {
            let _ = self.tcp.close(connection, now_ms).await;
            return;
        }
        let key = *peer.node_addr().as_bytes();
        let peer_len = self.idle_connections.get(&key).map_or(0, VecDeque::len);
        if peer_len >= MAX_IDLE_CONNS_PER_PEER || self.idle_connection_count >= MAX_TOTAL_IDLE_CONNS
        {
            let _ = self.tcp.close(connection, now_ms).await;
            return;
        }
        let expires_at_ms = self.deadline_ms(now_ms);
        self.idle_connections
            .entry(key)
            .or_default()
            .push_back(IdleConnection {
                connection,
                expires_at_ms,
            });
        self.idle_connection_count += 1;
    }

    async fn evict_one_idle_connection(&mut self, now_ms: u64) -> bool {
        let victim_key = self
            .idle_connections
            .iter()
            .filter_map(|(key, pool)| pool.front().map(|idle| (*key, idle.expires_at_ms)))
            .min_by_key(|(_, exp)| *exp)
            .map(|(key, _)| key);
        let Some(key) = victim_key else {
            return false;
        };
        let popped = self
            .idle_connections
            .get_mut(&key)
            .and_then(VecDeque::pop_front);
        if self
            .idle_connections
            .get(&key)
            .is_some_and(VecDeque::is_empty)
        {
            self.idle_connections.remove(&key);
        }
        if let Some(idle) = popped {
            self.idle_connection_count = self.idle_connection_count.saturating_sub(1);
            let _ = self.tcp.close(idle.connection, now_ms).await;
            return true;
        }
        false
    }

    async fn drive_clients(&mut self, now_ms: u64) {
        let mut idx = 0usize;
        while idx < self.active_gets.len() {
            if self.active_gets[idx].request.reply.is_closed() {
                let active = self.active_gets.swap_remove(idx);
                if let Some(connection) = active.connection {
                    let _ = self.tcp.close(connection, now_ms).await;
                }
                continue;
            }
            if now_ms >= self.active_gets[idx].deadline_ms {
                let active = self.active_gets.swap_remove(idx);
                if let Some(connection) = active.connection {
                    let _ = self.tcp.close(connection, now_ms).await;
                }
                let _ = active
                    .request
                    .reply
                    .send(Err(TcpBlobTransportError::Timeout));
                continue;
            }
            if let ClientPhase::WaitingToConnect { retry_at_ms } = self.active_gets[idx].phase {
                if now_ms < retry_at_ms {
                    idx += 1;
                    continue;
                }
                let peer = self.active_gets[idx].request.peer;
                if let Some(connection) = self.take_idle_connection(peer, now_ms).await {
                    self.active_gets[idx].connection = Some(connection);
                    self.active_gets[idx].reused_connection = true;
                    self.active_gets[idx].deadline_ms = self.deadline_ms(now_ms);
                    self.active_gets[idx].phase = ClientPhase::WritingRequest { offset: 0 };
                } else {
                    let mut connect_res = self.tcp.connect(peer, now_ms).await;
                    if matches!(
                        connect_res,
                        Err(AdapterError::Tcp(StackError::ConnectionLimit))
                    ) && self.evict_one_idle_connection(now_ms).await
                    {
                        connect_res = self.tcp.connect(peer, now_ms).await;
                    }
                    match connect_res {
                        Ok(connection) => {
                            self.active_gets[idx].connection = Some(connection);
                            self.active_gets[idx].reused_connection = false;
                            self.active_gets[idx].phase = ClientPhase::Connecting;
                        }
                        Err(error) if transient_connect_error(&error) => {
                            let deadline = self.active_gets[idx].deadline_ms;
                            self.active_gets[idx].phase = ClientPhase::WaitingToConnect {
                                retry_at_ms: connect_retry_at(now_ms, deadline),
                            };
                            idx += 1;
                            continue;
                        }
                        Err(error) => {
                            let active = self.active_gets.swap_remove(idx);
                            let _ = active.request.reply.send(Err(transport_error(error)));
                            continue;
                        }
                    }
                }
            }

            let drive = drive_active_get(
                &mut self.tcp,
                &mut self.active_gets[idx],
                now_ms,
                self.idle_timeout_ms,
            )
            .await;
            match drive {
                ClientDrive::Pending => {
                    if self.active_gets[idx].request.reply.is_closed() {
                        let active = self.active_gets.swap_remove(idx);
                        if let Some(connection) = active.connection {
                            let _ = self.tcp.close(connection, now_ms).await;
                        }
                    } else {
                        idx += 1;
                    }
                }
                ClientDrive::Complete(data) => {
                    let active = self.active_gets.swap_remove(idx);
                    if let Some(connection) = active.connection {
                        self.return_idle_connection(active.request.peer, connection, now_ms)
                            .await;
                    }
                    let _ = active.request.reply.send(Ok(data));
                }
                ClientDrive::RetryConnect { immediate } => {
                    if let Some(connection) = self.active_gets[idx].connection.take() {
                        let _ = self.tcp.close(connection, now_ms).await;
                    }
                    self.active_gets[idx].reused_connection = false;
                    let retry_at_ms = if immediate {
                        now_ms
                    } else {
                        connect_retry_at(now_ms, self.active_gets[idx].deadline_ms)
                    };
                    self.active_gets[idx].phase = ClientPhase::WaitingToConnect { retry_at_ms };
                    idx += 1;
                }
                ClientDrive::Failed(error) => {
                    let active = self.active_gets.swap_remove(idx);
                    if let Some(connection) = active.connection {
                        let _ = self.tcp.close(connection, now_ms).await;
                    }
                    let _ = active.request.reply.send(Err(error));
                }
            }
        }
    }

    async fn accept_connections(&mut self, now_ms: u64) {
        while let Some(connection) = self.tcp.accept() {
            let admitted = self.tcp.peer(connection).filter(|peer| {
                let peer_count = self
                    .servers
                    .values()
                    .filter(|server| server.peer == *peer)
                    .count();
                self.servers.len() < MAX_SERVER_CONNECTIONS
                    && peer_count < (MAX_SERVER_CONNECTIONS / 2).max(8)
                    && (self.inbound_policy)(*peer)
            });
            let Some(peer) = admitted else {
                let _ = self.tcp.close(connection, now_ms).await;
                continue;
            };
            self.servers.insert(
                connection,
                ServerConnection {
                    peer,
                    deadline_ms: self.deadline_ms(now_ms),
                    phase: ServerPhase::ReadingRequest {
                        bytes: Vec::with_capacity(BLOB_REQUEST_BYTES),
                    },
                },
            );
        }
    }

    async fn drive_servers(&mut self, now_ms: u64) {
        let mut closed = Vec::new();
        for (&connection, server) in &mut self.servers {
            if !drive_server(
                &mut self.tcp,
                connection,
                server,
                &self.inbound_policy,
                now_ms,
                self.idle_timeout_ms,
            )
            .await
            {
                closed.push(connection);
            }
        }
        for connection in closed {
            if let Some(server) = self.servers.remove(&connection) {
                self.cancel_store_load(&server);
                let _ = self.tcp.close(connection, now_ms).await;
            }
        }
    }

    fn start_store_loads(&mut self) {
        let available = MAX_STORE_LOADS.saturating_sub(self.store_loads.len());
        let waiting = self
            .servers
            .iter()
            .filter_map(|(connection, server)| match server.phase {
                ServerPhase::WaitingForStore { request } => {
                    Some((*connection, server.peer, request))
                }
                _ => None,
            })
            .take(available)
            .collect::<Vec<_>>();

        for (connection, peer, request) in waiting {
            self.recent_requesters.record(request.hash, peer);
            let route = self.route.clone();
            let abort = self.store_loads.spawn(async move {
                let result = match INBOUND_BLOB_PEER
                    .scope((request, peer), route.route(request))
                    .await
                {
                    Ok(BlobReply::Data(data)) if verify_hash(&data, &request.hash) => {
                        Ok(BlobReply::Data(data))
                    }
                    Ok(BlobReply::Data(_)) => {
                        Err(StoreError::Other("server blob hash mismatch".to_string()))
                    }
                    other => other,
                };
                StoreLoad { connection, result }
            });
            let task_id = abort.id();
            self.store_load_connections.insert(task_id, connection);
            if let Some(server) = self.servers.get_mut(&connection) {
                server.phase = ServerPhase::LoadingStore {
                    request,
                    task_id,
                    abort,
                };
            } else {
                abort.abort();
                self.store_load_connections.remove(&task_id);
            }
        }
    }

    async fn handle_store_load_completion(
        &mut self,
        completed: Option<Result<(TaskId, StoreLoad), JoinError>>,
        now_ms: u64,
    ) {
        let (task_id, connection, result) = match completed {
            Some(Ok((task_id, load))) => (task_id, load.connection, Some(load.result)),
            Some(Err(error)) => {
                let task_id = error.id();
                let Some(connection) = self.store_load_connections.get(&task_id).copied() else {
                    return;
                };
                (task_id, connection, None)
            }
            None => return,
        };
        if self.store_load_connections.remove(&task_id) != Some(connection) {
            return;
        }

        let Some(mut server) = self.servers.remove(&connection) else {
            return;
        };
        let request = match server.phase {
            ServerPhase::LoadingStore {
                request,
                task_id: expected,
                ..
            } if expected == task_id => request,
            _ => {
                let _ = self.tcp.close(connection, now_ms).await;
                return;
            }
        };
        let reply = match result {
            Some(Ok(reply @ BlobReply::Data(_))) => reply,
            Some(Ok(BlobReply::NoResult)) => BlobReply::NoResult,
            _ => {
                let _ = self.tcp.close(connection, now_ms).await;
                return;
            }
        };
        let _ = request;
        let header = match encode_blob_reply_header(&reply) {
            Ok(header) => header,
            Err(_) => {
                let _ = self.tcp.close(connection, now_ms).await;
                return;
            }
        };
        let data = match reply {
            BlobReply::Data(data) => Some(data),
            BlobReply::NoResult => None,
        };
        server.deadline_ms = self.deadline_ms(now_ms);
        server.phase = ServerPhase::WritingResponse {
            header,
            header_offset: 0,
            data,
            data_offset: 0,
        };
        self.servers.insert(connection, server);
    }

    fn cancel_store_load(&mut self, server: &ServerConnection) {
        if let ServerPhase::LoadingStore { task_id, abort, .. } = &server.phase {
            abort.abort();
            self.store_load_connections.remove(task_id);
        }
    }
}

fn tcp_blob_next_wakeup_delay(
    now_ms: u64,
    tcp_due_ms: Option<u64>,
    idle_reap_due_ms: Option<u64>,
    app_due_ms: Option<u64>,
) -> Option<Duration> {
    [tcp_due_ms, idle_reap_due_ms, app_due_ms]
        .into_iter()
        .flatten()
        .min()
        .map(|due_ms| Duration::from_millis(due_ms.saturating_sub(now_ms)))
}

enum ClientDrive {
    Pending,
    Complete(BlobReply),
    RetryConnect { immediate: bool },
    Failed(TcpBlobTransportError),
}

async fn drive_active_get(
    tcp: &mut FipsTcpEndpoint,
    active: &mut ActiveGet,
    now_ms: u64,
    idle_timeout_ms: u64,
) -> ClientDrive {
    let Some(connection) = active.connection else {
        return ClientDrive::Failed(TcpBlobTransportError::Transport(
            "TCP/FIPS session was not opened".to_string(),
        ));
    };
    if now_ms >= active.deadline_ms {
        return ClientDrive::Failed(TcpBlobTransportError::Timeout);
    }

    loop {
        if tcp.state(connection).is_none() {
            if matches!(active.phase, ClientPhase::Connecting) {
                return ClientDrive::RetryConnect { immediate: false };
            }
            if active.reused_connection
                && (matches!(active.phase, ClientPhase::WritingRequest { .. })
                    || matches!(active.phase, ClientPhase::ReadingHeader { ref bytes } if bytes.is_empty()))
            {
                return ClientDrive::RetryConnect { immediate: true };
            }
            return ClientDrive::Failed(TcpBlobTransportError::Transport(
                "TCP/FIPS session closed".to_string(),
            ));
        }

        match &mut active.phase {
            ClientPhase::Connecting => {
                if tcp.state(connection) == Some(State::Established) {
                    active.deadline_ms = refreshed_deadline(now_ms, idle_timeout_ms);
                    active.phase = ClientPhase::WritingRequest { offset: 0 };
                    continue;
                }
                return ClientDrive::Pending;
            }
            ClientPhase::WaitingToConnect { .. } => {
                return ClientDrive::Failed(TcpBlobTransportError::Transport(
                    "TCP/FIPS session was not opened".to_string(),
                ));
            }
            ClientPhase::WritingRequest { offset } => {
                let request = encode_blob_request(&active.request.blob);
                while *offset < request.len() {
                    match tcp.write(connection, &request[*offset..], now_ms).await {
                        Ok(0) => return ClientDrive::Pending,
                        Ok(written) => {
                            active.deadline_ms = refreshed_deadline(now_ms, idle_timeout_ms);
                            *offset += written;
                        }
                        Err(error) => {
                            if active.reused_connection {
                                return ClientDrive::RetryConnect { immediate: true };
                            }
                            return ClientDrive::Failed(transport_error(error));
                        }
                    }
                }
                active.phase = ClientPhase::ReadingHeader {
                    bytes: Vec::with_capacity(BLOB_REPLY_HEADER_BYTES),
                };
                continue;
            }
            ClientPhase::ReadingHeader { bytes } => {
                while bytes.len() < BLOB_REPLY_HEADER_BYTES {
                    match tcp
                        .read(connection, BLOB_REPLY_HEADER_BYTES - bytes.len(), now_ms)
                        .await
                    {
                        Ok(chunk) if chunk.is_empty() => break,
                        Ok(chunk) => {
                            active.deadline_ms = refreshed_deadline(now_ms, idle_timeout_ms);
                            bytes.extend_from_slice(&chunk);
                        }
                        Err(error) => {
                            if active.reused_connection && bytes.is_empty() {
                                return ClientDrive::RetryConnect { immediate: true };
                            }
                            return ClientDrive::Failed(transport_error(error));
                        }
                    }
                }
                if bytes.len() == BLOB_REPLY_HEADER_BYTES {
                    match decode_blob_reply_header(bytes).map_err(codec_error) {
                        Ok(BlobReplyHeader::NoResult) => {
                            return ClientDrive::Complete(BlobReply::NoResult)
                        }
                        Ok(BlobReplyHeader::Data(0)) => {
                            return ClientDrive::Complete(BlobReply::Data(Vec::new()));
                        }
                        Ok(BlobReplyHeader::Data(size)) => {
                            active.phase = ClientPhase::ReadingBody {
                                size,
                                bytes: Vec::with_capacity(size.min(64 * 1024)),
                            };
                            continue;
                        }
                        Err(error) => return ClientDrive::Failed(error),
                    }
                } else if tcp.is_read_closed(connection) {
                    if active.reused_connection && bytes.is_empty() {
                        return ClientDrive::RetryConnect { immediate: true };
                    }
                    return ClientDrive::Failed(TcpBlobTransportError::Transport(
                        "TCP/FIPS response closed before its header".to_string(),
                    ));
                }
                return ClientDrive::Pending;
            }
            ClientPhase::ReadingBody { size, bytes } => {
                while bytes.len() < *size {
                    match tcp
                        .read(connection, IO_CHUNK_BYTES.min(*size - bytes.len()), now_ms)
                        .await
                    {
                        Ok(chunk) if chunk.is_empty() => break,
                        Ok(chunk) => {
                            active.deadline_ms = refreshed_deadline(now_ms, idle_timeout_ms);
                            bytes.extend_from_slice(&chunk);
                        }
                        Err(error) => return ClientDrive::Failed(transport_error(error)),
                    }
                }
                if bytes.len() == *size {
                    let data = std::mem::take(bytes);
                    return ClientDrive::Complete(BlobReply::Data(data));
                } else if tcp.is_read_closed(connection) {
                    return ClientDrive::Failed(TcpBlobTransportError::Transport(
                        "TCP/FIPS response closed before its payload".to_string(),
                    ));
                } else {
                    return ClientDrive::Pending;
                }
            }
        }
    }
}

async fn drive_server(
    tcp: &mut FipsTcpEndpoint,
    connection: ConnectionId,
    server: &mut ServerConnection,
    inbound_policy: &InboundBlobPolicy,
    now_ms: u64,
    idle_timeout_ms: u64,
) -> bool {
    if now_ms >= server.deadline_ms
        || tcp.state(connection).is_none()
        || tcp.is_read_closed(connection)
    {
        return false;
    }

    loop {
        match &mut server.phase {
            ServerPhase::ReadingRequest { bytes } => {
                while bytes.len() < BLOB_REQUEST_BYTES {
                    let chunk = match tcp
                        .read(connection, BLOB_REQUEST_BYTES - bytes.len(), now_ms)
                        .await
                    {
                        Ok(chunk) => chunk,
                        Err(_) => return false,
                    };
                    if chunk.is_empty() {
                        break;
                    }
                    server.deadline_ms = refreshed_deadline(now_ms, idle_timeout_ms);
                    bytes.extend_from_slice(&chunk);
                }
                if bytes.len() == BLOB_REQUEST_BYTES {
                    if !inbound_policy(server.peer) {
                        return false;
                    }
                    let request = match decode_blob_request(bytes) {
                        Ok(request) => request,
                        Err(_) => return false,
                    };
                    server.phase = ServerPhase::WaitingForStore { request };
                } else if tcp.is_read_closed(connection) {
                    return false;
                }
                return true;
            }
            ServerPhase::WaitingForStore { .. } | ServerPhase::LoadingStore { .. } => return true,
            ServerPhase::WritingResponse {
                header,
                header_offset,
                data,
                data_offset,
            } => {
                while *header_offset < header.len() {
                    let written = match tcp
                        .write(connection, &header[*header_offset..], now_ms)
                        .await
                    {
                        Ok(0) => return true,
                        Ok(written) => written,
                        Err(_) => return false,
                    };
                    server.deadline_ms = refreshed_deadline(now_ms, idle_timeout_ms);
                    *header_offset += written;
                }
                if let Some(data) = data {
                    while *data_offset < data.len() {
                        let end = (*data_offset + IO_CHUNK_BYTES).min(data.len());
                        let written = match tcp
                            .write(connection, &data[*data_offset..end], now_ms)
                            .await
                        {
                            Ok(0) => return true,
                            Ok(written) => written,
                            Err(_) => return false,
                        };
                        server.deadline_ms = refreshed_deadline(now_ms, idle_timeout_ms);
                        *data_offset += written;
                    }
                }
                // Response fully written: keep connection open for subsequent requests.
                if tcp.is_read_closed(connection) {
                    return false;
                }
                server.deadline_ms = refreshed_deadline(now_ms, idle_timeout_ms);
                server.phase = ServerPhase::ReadingRequest {
                    bytes: Vec::with_capacity(BLOB_REQUEST_BYTES),
                };
                continue;
            }
        }
    }
}

fn duration_ms(duration: Duration) -> u64 {
    duration.as_millis().clamp(1, u64::MAX as u128) as u64
}

fn connect_retry_at(now_ms: u64, deadline_ms: u64) -> u64 {
    now_ms
        .saturating_add(CONNECT_RETRY_DELAY_MS)
        .min(deadline_ms)
}

fn transient_connect_error(error: &AdapterError) -> bool {
    matches!(
        error,
        AdapterError::Tcp(StackError::ConnectionLimit | StackError::NoEphemeralPort)
            | AdapterError::Fips(FipsEndpointError::Node(
                NodeError::PeerNotFound(_)
                    | NodeError::HandshakeIncomplete(_)
                    | NodeError::NoSession(_)
                    | NodeError::LocalRouteUnavailable(_)
            ))
    )
}

fn refreshed_deadline(now_ms: u64, idle_timeout_ms: u64) -> u64 {
    now_ms.saturating_add(idle_timeout_ms)
}

fn codec_error(error: BlobCodecError) -> TcpBlobTransportError {
    match error {
        BlobCodecError::Invalid(message) => TcpBlobTransportError::Protocol(message),
        BlobCodecError::BlobTooLarge(size) => TcpBlobTransportError::BlobTooLarge(size),
        BlobCodecError::HtlTooLarge(_) => {
            TcpBlobTransportError::Protocol("request HTL exceeds the Hashtree protocol bound")
        }
    }
}

pub(super) fn verify_hash(data: &[u8], expected: &Hash) -> bool {
    Sha256::digest(data).as_slice() == expected
}

fn transport_error(error: impl std::fmt::Display) -> TcpBlobTransportError {
    TcpBlobTransportError::Transport(error.to_string())
}

#[cfg(test)]
mod tests;
