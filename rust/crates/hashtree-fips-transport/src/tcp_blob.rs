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
const IDLE_POLL_INTERVAL: Duration = Duration::from_millis(250);
const CONNECT_RETRY_DELAY_MS: u64 = 50;
const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_millis(5_500);

static NEXT_ISN_SEED: AtomicU64 = AtomicU64::new(0x4854_5245_4554_4350);

tokio::task_local! {
    /// The authenticated previous hop while serving this hash on this task.
    pub(crate) static INBOUND_BLOB_PEER: (BlobRequest, PeerIdentity);
}

/// Hash-verified Hashtree blobs carried by one bounded TCP/FIPS actor.
///
/// Each [`Self::get`] targets one explicit peer and caches verified remote
/// bytes in the supplied store. Ordinary binds preserve the general transport's
/// any-authenticated-peer behavior; same-host wrappers choose stricter inbound
/// policies when they bind it.
pub struct TcpBlobTransport<S: Store + ?Sized + 'static = MemoryStore> {
    store: Arc<S>,
    pub(crate) recent_requesters: Arc<RecentRequesters>,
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
            active_gets: Vec::new(),
            servers: HashMap::new(),
            store_loads: JoinSet::new(),
            store_load_connections: HashMap::new(),
            started: Instant::now(),
            idle_timeout_ms: duration_ms(transport_config.idle_timeout),
        };
        let task = tokio::spawn(actor.run());
        Ok(Self {
            store,
            recent_requesters,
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
        result.await.map_err(|_| TcpBlobTransportError::Closed)?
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

struct TcpBlobActor {
    recent_requesters: Arc<RecentRequesters>,
    tcp: FipsTcpEndpoint,
    inbound_policy: InboundBlobPolicy,
    route: Arc<dyn BlobRoute>,
    commands: mpsc::Receiver<Command>,
    pending_commands: VecDeque<Command>,
    active_gets: Vec<ActiveGet>,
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
            let poll_interval = tcp_blob_poll_interval(self.has_application_work());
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
                _ = tokio::time::sleep(poll_interval) => {
                    self.tcp.poll(now_ms).await.map_err(transport_error)?;
                }
            }

            let now_ms = self.now_ms();
            self.accept_connections(now_ms).await;
            self.drive_servers(now_ms).await;
            self.start_store_loads();
            self.drive_clients(now_ms).await;
            if self.handle_pending_commands(now_ms).await {
                return Ok(());
            }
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
        for connection in connections {
            let _ = self.tcp.close(connection, now_ms).await;
        }
        self.servers.clear();
        self.active_gets.clear();
        self.pending_commands.clear();
    }

    async fn drive_clients(&mut self, now_ms: u64) {
        let active_gets = std::mem::take(&mut self.active_gets);
        for mut active in active_gets {
            if active.request.reply.is_closed() {
                if let Some(connection) = active.connection {
                    let _ = self.tcp.close(connection, now_ms).await;
                }
                continue;
            }
            if now_ms >= active.deadline_ms {
                if let Some(connection) = active.connection {
                    let _ = self.tcp.close(connection, now_ms).await;
                }
                let _ = active
                    .request
                    .reply
                    .send(Err(TcpBlobTransportError::Timeout));
                continue;
            }
            if let ClientPhase::WaitingToConnect { retry_at_ms } = active.phase {
                if now_ms < retry_at_ms {
                    self.active_gets.push(active);
                    continue;
                }
                match self.tcp.connect(active.request.peer, now_ms).await {
                    Ok(connection) => {
                        active.connection = Some(connection);
                        active.phase = ClientPhase::Connecting;
                    }
                    Err(error) if transient_connect_error(&error) => {
                        active.phase = ClientPhase::WaitingToConnect {
                            retry_at_ms: connect_retry_at(now_ms, active.deadline_ms),
                        };
                        self.active_gets.push(active);
                        continue;
                    }
                    Err(error) => {
                        let _ = active.request.reply.send(Err(transport_error(error)));
                        continue;
                    }
                }
            }
            match drive_active_get(&mut self.tcp, &mut active, now_ms, self.idle_timeout_ms).await {
                ClientDrive::Pending => {
                    if active.request.reply.is_closed() {
                        if let Some(connection) = active.connection {
                            let _ = self.tcp.close(connection, now_ms).await;
                        }
                    } else {
                        self.active_gets.push(active);
                    }
                }
                ClientDrive::Complete(data) => {
                    if let Some(connection) = active.connection {
                        let _ = self.tcp.close(connection, now_ms).await;
                    }
                    let _ = active.request.reply.send(Ok(data));
                }
                ClientDrive::RetryConnect => {
                    if let Some(connection) = active.connection.take() {
                        let _ = self.tcp.close(connection, now_ms).await;
                    }
                    active.phase = ClientPhase::WaitingToConnect {
                        retry_at_ms: connect_retry_at(now_ms, active.deadline_ms),
                    };
                    self.active_gets.push(active);
                }
                ClientDrive::Failed(error) => {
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
        let servers = std::mem::take(&mut self.servers);
        for (connection, mut server) in servers {
            if drive_server(
                &mut self.tcp,
                connection,
                &mut server,
                now_ms,
                self.idle_timeout_ms,
            )
            .await
            {
                self.servers.insert(connection, server);
            } else {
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
                StoreLoad {
                    connection,
                    result: INBOUND_BLOB_PEER
                        .scope((request, peer), route.route(request))
                        .await,
                }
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
            Some(Ok(BlobReply::Data(data))) if verify_hash(&data, &request.hash) => {
                BlobReply::Data(data)
            }
            Some(Ok(BlobReply::NoResult)) => BlobReply::NoResult,
            _ => {
                let _ = self.tcp.close(connection, now_ms).await;
                return;
            }
        };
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

fn tcp_blob_poll_interval(has_application_work: bool) -> Duration {
    if has_application_work {
        ACTIVE_POLL_INTERVAL
    } else {
        IDLE_POLL_INTERVAL
    }
}

enum ClientDrive {
    Pending,
    Complete(BlobReply),
    RetryConnect,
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
    if tcp.state(connection).is_none() {
        if matches!(active.phase, ClientPhase::Connecting) {
            return ClientDrive::RetryConnect;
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
            }
            ClientDrive::Pending
        }
        ClientPhase::WaitingToConnect { .. } => ClientDrive::Failed(
            TcpBlobTransportError::Transport("TCP/FIPS session was not opened".to_string()),
        ),
        ClientPhase::WritingRequest { offset } => {
            let request = encode_blob_request(&active.request.blob);
            match tcp.write(connection, &request[*offset..], now_ms).await {
                Ok(written) => {
                    if written > 0 {
                        active.deadline_ms = refreshed_deadline(now_ms, idle_timeout_ms);
                    }
                    *offset += written;
                    if *offset == request.len() {
                        active.phase = ClientPhase::ReadingHeader {
                            bytes: Vec::with_capacity(BLOB_REPLY_HEADER_BYTES),
                        };
                    }
                    ClientDrive::Pending
                }
                Err(error) => ClientDrive::Failed(transport_error(error)),
            }
        }
        ClientPhase::ReadingHeader { bytes } => {
            match tcp
                .read(connection, BLOB_REPLY_HEADER_BYTES - bytes.len(), now_ms)
                .await
            {
                Ok(chunk) => {
                    if !chunk.is_empty() {
                        active.deadline_ms = refreshed_deadline(now_ms, idle_timeout_ms);
                    }
                    bytes.extend_from_slice(&chunk);
                }
                Err(error) => return ClientDrive::Failed(transport_error(error)),
            }
            if bytes.len() == BLOB_REPLY_HEADER_BYTES {
                match decode_blob_reply_header(bytes).map_err(codec_error) {
                    Ok(BlobReplyHeader::NoResult) => {
                        return ClientDrive::Complete(BlobReply::NoResult)
                    }
                    Ok(BlobReplyHeader::Data(0)) => {
                        let data = Vec::new();
                        return if verify_hash(&data, &active.request.blob.hash) {
                            ClientDrive::Complete(BlobReply::Data(data))
                        } else {
                            ClientDrive::Failed(TcpBlobTransportError::HashMismatch)
                        };
                    }
                    Ok(BlobReplyHeader::Data(size)) => {
                        active.phase = ClientPhase::ReadingBody {
                            size,
                            bytes: Vec::with_capacity(size.min(64 * 1024)),
                        };
                    }
                    Err(error) => return ClientDrive::Failed(error),
                }
            } else if tcp.is_read_closed(connection) {
                return ClientDrive::Failed(TcpBlobTransportError::Transport(
                    "TCP/FIPS response closed before its header".to_string(),
                ));
            }
            ClientDrive::Pending
        }
        ClientPhase::ReadingBody { size, bytes } => {
            match tcp
                .read(connection, IO_CHUNK_BYTES.min(*size - bytes.len()), now_ms)
                .await
            {
                Ok(chunk) => {
                    if !chunk.is_empty() {
                        active.deadline_ms = refreshed_deadline(now_ms, idle_timeout_ms);
                    }
                    bytes.extend_from_slice(&chunk);
                }
                Err(error) => return ClientDrive::Failed(transport_error(error)),
            }
            if bytes.len() == *size {
                let data = std::mem::take(bytes);
                if verify_hash(&data, &active.request.blob.hash) {
                    ClientDrive::Complete(BlobReply::Data(data))
                } else {
                    ClientDrive::Failed(TcpBlobTransportError::HashMismatch)
                }
            } else if tcp.is_read_closed(connection) {
                ClientDrive::Failed(TcpBlobTransportError::Transport(
                    "TCP/FIPS response closed before its payload".to_string(),
                ))
            } else {
                ClientDrive::Pending
            }
        }
    }
}

async fn drive_server(
    tcp: &mut FipsTcpEndpoint,
    connection: ConnectionId,
    server: &mut ServerConnection,
    now_ms: u64,
    idle_timeout_ms: u64,
) -> bool {
    if now_ms >= server.deadline_ms
        || tcp.state(connection).is_none()
        || tcp.is_read_closed(connection)
    {
        return false;
    }

    match &mut server.phase {
        ServerPhase::ReadingRequest { bytes } => {
            let chunk = match tcp
                .read(connection, BLOB_REQUEST_BYTES - bytes.len(), now_ms)
                .await
            {
                Ok(chunk) => chunk,
                Err(_) => return false,
            };
            if !chunk.is_empty() {
                server.deadline_ms = refreshed_deadline(now_ms, idle_timeout_ms);
            }
            bytes.extend_from_slice(&chunk);
            if bytes.len() == BLOB_REQUEST_BYTES {
                let request = match decode_blob_request(bytes) {
                    Ok(request) => request,
                    Err(_) => return false,
                };
                server.phase = ServerPhase::WaitingForStore { request };
            } else if tcp.is_read_closed(connection) {
                return false;
            }
            true
        }
        ServerPhase::WaitingForStore { .. } | ServerPhase::LoadingStore { .. } => true,
        ServerPhase::WritingResponse {
            header,
            header_offset,
            data,
            data_offset,
        } => {
            if *header_offset < header.len() {
                let written = match tcp
                    .write(connection, &header[*header_offset..], now_ms)
                    .await
                {
                    Ok(written) => written,
                    Err(_) => return false,
                };
                if written > 0 {
                    server.deadline_ms = refreshed_deadline(now_ms, idle_timeout_ms);
                }
                *header_offset += written;
                return true;
            }
            let Some(data) = data else {
                return false;
            };
            if *data_offset == data.len() {
                return false;
            }
            let end = (*data_offset + IO_CHUNK_BYTES).min(data.len());
            let written = match tcp
                .write(connection, &data[*data_offset..end], now_ms)
                .await
            {
                Ok(written) => written,
                Err(_) => return false,
            };
            if written > 0 {
                server.deadline_ms = refreshed_deadline(now_ms, idle_timeout_ms);
            }
            *data_offset += written;
            *data_offset < data.len()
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
