//! The C boundary owns all libtorrent objects. Native exceptions are converted to
//! thread-local errors; callbacks catch Rust panics. Sessions serialize calls and
//! join their disk/network workers before releasing the source callback context.
use crate::{paid::TorrentBinding, Error, File, NetworkOptions, Result, Snapshot};
use std::{
    ffi::{c_char, c_void, CStr, CString},
    panic::{catch_unwind, AssertUnwindSafe},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};
use tokio::sync::mpsc;

#[repr(C)]
pub(crate) struct NativeFile {
    path: *const c_char,
    size: u64,
}
#[repr(C)]
struct Options {
    listen: *const c_char,
    bootstrap: *const c_char,
    cache_bytes: u64,
    connections: u32,
    upload_limit: u32,
    download_limit: u32,
    dht: u8,
    trackers: u8,
}
#[repr(C)]
#[derive(Default, Clone, Debug, serde::Serialize)]
pub struct Stats {
    pub downloaded: u64,
    pub uploaded: u64,
    pub cache_bytes: u64,
    pub peers: u32,
    pub pieces: u32,
    pub port: u16,
}

const HT_PAID_EVENT_CONNECTED: u8 = 1;
const HT_PAID_EVENT_HT_PAY: u8 = 2;
const HT_PAID_EVENT_UNCHOKE: u8 = 3;
const HT_PAID_EVENT_AVAILABILITY: u8 = 4;
const HT_PAID_EVENT_DISCONNECTED: u8 = 5;

type ReadFn = unsafe extern "C" fn(*mut c_void, u32, u64, u32, *mut c_char) -> i32;
type CancelFn = unsafe extern "C" fn(*mut c_void) -> i32;
type PaidPeerFn = unsafe extern "C" fn(*mut c_void, u64, u8, i32);
type PaidMsgFn = unsafe extern "C" fn(*mut c_void, u64, *const c_char, usize);
type PaidBlockFn = unsafe extern "C" fn(*mut c_void, u64, i32, i32, *const c_char, usize);
type PaidRejectFn = unsafe extern "C" fn(*mut c_void, u64, i32, i32, i32);

#[repr(C)]
struct PaidCallbacks {
    ctx: *mut c_void,
    on_peer: PaidPeerFn,
    on_message: PaidMsgFn,
    on_block: PaidBlockFn,
    on_reject: PaidRejectFn,
    is_seller: u8,
    paying_only: u8,
}

#[derive(Debug)]
pub(crate) enum PaidEvent {
    Connected {
        conn_id: u64,
    },
    HtPay {
        conn_id: u64,
        remote_ext_id: i32,
    },
    Unchoke,
    Availability,
    Disconnected {
        conn_id: u64,
    },
    Message {
        conn_id: u64,
        payload: Vec<u8>,
    },
    Block {
        conn_id: u64,
        piece: i32,
        begin: i32,
        data: Vec<u8>,
    },
    Reject {
        conn_id: u64,
        piece: i32,
        begin: i32,
    },
}

extern "C" {
    fn ht_error() -> *const c_char;
    fn ht_error_kind() -> i32;
    fn ht_meta_parse(data: *const c_char, len: usize) -> *mut c_void;
    fn ht_meta_create(
        files: *const NativeFile,
        count: usize,
        format: i32,
        piece: i32,
        read: ReadFn,
        ctx: *mut c_void,
        cancel: CancelFn,
        cancel_ctx: *mut c_void,
    ) -> *mut c_void;
    fn ht_meta_free(ptr: *mut c_void);
    fn ht_meta_size(ptr: *const c_void) -> usize;
    fn ht_meta_bytes(ptr: *const c_void) -> *const c_char;
    fn ht_meta_file_count(ptr: *const c_void) -> i32;
    fn ht_meta_file_path(ptr: *const c_void, index: i32) -> *const c_char;
    fn ht_meta_file_size(ptr: *const c_void, index: i32) -> u64;
    fn ht_meta_file_flags(ptr: *const c_void, index: i32) -> i32;
    fn ht_meta_piece_length(ptr: *const c_void) -> i32;
    fn ht_meta_magnet(ptr: *const c_void) -> *const c_char;
    fn ht_meta_has_v1(ptr: *const c_void) -> i32;
    fn ht_meta_has_v2(ptr: *const c_void) -> i32;
    fn ht_meta_info_hash_v1(ptr: *const c_void, out20: *mut c_char) -> i32;
    fn ht_meta_info_hash_v2(ptr: *const c_void, out32: *mut c_char) -> i32;
    fn ht_meta_num_pieces(ptr: *const c_void) -> i32;
    fn ht_meta_piece_size(ptr: *const c_void, piece: i32) -> i32;
    fn ht_meta_piece_hash_v1(ptr: *const c_void, piece: i32, out20: *mut c_char) -> i32;
    fn ht_meta_file_root_v2(ptr: *const c_void, file: i32, out32: *mut c_char) -> i32;
    fn ht_meta_file_offset(ptr: *const c_void, file: i32) -> u64;
    fn ht_meta_file_piece_layer_v2_len(ptr: *const c_void, file: i32) -> usize;
    fn ht_meta_file_piece_layer_v2(
        ptr: *const c_void,
        file: i32,
        out: *mut c_char,
        len: usize,
    ) -> i32;
    fn ht_meta_v2_block_info(
        ptr: *const c_void,
        piece: i32,
        offset: i32,
        file_out: *mut i32,
        block_index_out: *mut u64,
        block_len_out: *mut i32,
    ) -> i32;
    fn ht_session_open(
        meta: *const c_void,
        opts: *const Options,
        files: *const NativeFile,
        count: usize,
        read: Option<ReadFn>,
        ctx: *mut c_void,
    ) -> *mut c_void;
    fn ht_session_open_paid(
        meta: *const c_void,
        opts: *const Options,
        files: *const NativeFile,
        count: usize,
        read: Option<ReadFn>,
        ctx: *mut c_void,
        paid: *const PaidCallbacks,
        bridge_out: *mut *mut c_void,
    ) -> *mut c_void;
    fn ht_session_magnet(magnet: *const c_char, opts: *const Options) -> *mut c_void;
    fn ht_session_magnet_paid(
        magnet: *const c_char,
        opts: *const Options,
        paid: *const PaidCallbacks,
        bridge_out: *mut *mut c_void,
    ) -> *mut c_void;
    fn ht_session_metadata(
        ptr: *mut c_void,
        timeout: u64,
        cancel: CancelFn,
        ctx: *mut c_void,
    ) -> *mut c_void;
    fn ht_session_free(ptr: *mut c_void);
    fn ht_session_connect(ptr: *mut c_void, ip: *const c_char, port: u16) -> i32;
    fn ht_session_read(
        ptr: *mut c_void,
        file: i32,
        offset: u64,
        len: u32,
        data: *mut c_char,
        timeout: u64,
        cancel: CancelFn,
        ctx: *mut c_void,
    ) -> i32;
    fn ht_session_has_verified_piece(
        ptr: *mut c_void,
        piece: i32,
        out: *mut c_char,
        len: usize,
    ) -> i32;
    fn ht_session_put_verified_piece(
        ptr: *mut c_void,
        piece: i32,
        data: *const c_char,
        len: usize,
    ) -> i32;
    fn ht_session_fetch_piece(
        ptr: *mut c_void,
        piece: i32,
        out: *mut c_char,
        len: usize,
        timeout: u64,
        cancel: CancelFn,
        ctx: *mut c_void,
    ) -> i32;
    fn ht_session_stats(ptr: *mut c_void, stats: *mut Stats) -> i32;
    fn ht_paid_bridge_free(bridge: *mut c_void);
    fn ht_paid_send_ext(bridge: *mut c_void, conn_id: u64, data: *const c_char, len: usize) -> i32;
    fn ht_paid_authorize(
        bridge: *mut c_void,
        conn_id: u64,
        piece: i32,
        offset: i32,
        length: i32,
        whole_piece: u8,
    ) -> i32;
    fn ht_paid_request_blocks(
        bridge: *mut c_void,
        conn_id: u64,
        piece: i32,
        offsets: *const i32,
        lengths: *const i32,
        count: usize,
    ) -> i32;
    fn ht_paid_cancel_blocks(bridge: *mut c_void, conn_id: u64, piece: i32) -> i32;
    fn ht_paid_disconnect_peer(bridge: *mut c_void, conn_id: u64) -> i32;
    fn ht_paid_peer_has_piece(bridge: *mut c_void, conn_id: u64, piece: i32) -> i32;
}

fn last_error() -> Error {
    // SAFETY: the native error string is thread-local, valid until the next call.
    unsafe {
        match ht_error_kind() {
            1 => Error::Timeout,
            2 => Error::Cancelled,
            _ => Error::Engine(CStr::from_ptr(ht_error()).to_string_lossy().into_owned()),
        }
    }
}
fn check(code: i32) -> Result<()> {
    if code == 0 {
        Ok(())
    } else {
        Err(last_error())
    }
}
fn string(ptr: *const c_char) -> Result<String> {
    // SAFETY: callers pass a live native metadata string.
    unsafe {
        CStr::from_ptr(ptr)
            .to_str()
            .map(str::to_owned)
            .map_err(|_| Error::Invalid("torrent paths must be UTF-8".into()))
    }
}

pub(crate) struct RawMetadata(*mut c_void);
// SAFETY: metadata is immutable after construction; getters only read it.
unsafe impl Send for RawMetadata {}
unsafe impl Sync for RawMetadata {}
impl Drop for RawMetadata {
    fn drop(&mut self) {
        unsafe { ht_meta_free(self.0) }
    }
}
impl RawMetadata {
    fn from_ptr(ptr: *mut c_void) -> Result<Self> {
        if ptr.is_null() {
            Err(last_error())
        } else {
            Ok(Self(ptr))
        }
    }
    pub fn parse(data: &[u8]) -> Result<Self> {
        Self::from_ptr(unsafe { ht_meta_parse(data.as_ptr().cast(), data.len()) })
    }
    pub fn create(
        snapshot: &Snapshot,
        format: i32,
        piece: i32,
        runtime: tokio::runtime::Handle,
        cancel: &AtomicBool,
    ) -> Result<Self> {
        let files = FileArray::new(snapshot.files())?;
        let mut source = SourceBridge {
            snapshot: snapshot.clone(),
            runtime,
        };
        Self::from_ptr(unsafe {
            ht_meta_create(
                files.native.as_ptr(),
                files.native.len(),
                format,
                piece,
                read,
                (&mut source as *mut SourceBridge).cast(),
                cancelled,
                cancel_ptr(cancel),
            )
        })
    }
    pub fn files(&self) -> Result<Vec<File>> {
        let mut files = Vec::new();
        // SAFETY: each index is in the metadata's validated file range.
        unsafe {
            for index in 0..ht_meta_file_count(self.0) {
                if ht_meta_file_flags(self.0, index) != 0 {
                    continue;
                }
                let path = string(ht_meta_file_path(self.0, index))?;
                crate::config::validate_path(&path)?;
                files.push(File {
                    index: index as usize,
                    path,
                    size: ht_meta_file_size(self.0, index),
                });
            }
        }
        Ok(files)
    }
    pub fn bytes(&self) -> Vec<u8> {
        unsafe {
            let len = ht_meta_size(self.0);
            if len == 0 {
                Vec::new()
            } else {
                std::slice::from_raw_parts(ht_meta_bytes(self.0).cast(), len).to_vec()
            }
        }
    }
    pub fn piece_length(&self) -> usize {
        unsafe { ht_meta_piece_length(self.0) as usize }
    }
    pub fn magnet(&self) -> Result<String> {
        string(unsafe { ht_meta_magnet(self.0) })
    }
    pub fn has_v1(&self) -> bool {
        unsafe { ht_meta_has_v1(self.0) != 0 }
    }
    pub fn has_v2(&self) -> bool {
        unsafe { ht_meta_has_v2(self.0) != 0 }
    }
    pub fn info_hash_v1(&self) -> Option<[u8; 20]> {
        let mut out = [0u8; 20];
        let ok = unsafe { ht_meta_info_hash_v1(self.0, out.as_mut_ptr().cast()) };
        (ok != 0).then_some(out)
    }
    pub fn info_hash_v2(&self) -> Option<[u8; 32]> {
        let mut out = [0u8; 32];
        let ok = unsafe { ht_meta_info_hash_v2(self.0, out.as_mut_ptr().cast()) };
        (ok != 0).then_some(out)
    }
    pub fn torrent_binding(&self) -> Result<TorrentBinding> {
        TorrentBinding::from_info_hashes(self.info_hash_v1(), self.info_hash_v2())
    }
    pub fn num_pieces(&self) -> usize {
        unsafe { ht_meta_num_pieces(self.0).max(0) as usize }
    }
    pub fn piece_size(&self, piece: usize) -> Option<usize> {
        let p = i32::try_from(piece).ok()?;
        let sz = unsafe { ht_meta_piece_size(self.0, p) };
        (sz > 0).then_some(sz as usize)
    }
    pub fn piece_hash_v1(&self, piece: usize) -> Option<[u8; 20]> {
        let p = i32::try_from(piece).ok()?;
        let mut out = [0u8; 20];
        let ok = unsafe { ht_meta_piece_hash_v1(self.0, p, out.as_mut_ptr().cast()) };
        (ok != 0).then_some(out)
    }
    pub fn file_root_v2(&self, file: usize) -> Option<[u8; 32]> {
        let f = i32::try_from(file).ok()?;
        let mut out = [0u8; 32];
        let ok = unsafe { ht_meta_file_root_v2(self.0, f, out.as_mut_ptr().cast()) };
        (ok != 0).then_some(out)
    }
    pub fn file_offset(&self, file: usize) -> u64 {
        let Ok(f) = i32::try_from(file) else {
            return 0;
        };
        unsafe { ht_meta_file_offset(self.0, f) }
    }
    pub fn file_piece_layer_v2(&self, file: usize) -> Option<Vec<[u8; 32]>> {
        let f = i32::try_from(file).ok()?;
        let len = unsafe { ht_meta_file_piece_layer_v2_len(self.0, f) };
        if len == 0 || len % 32 != 0 {
            return None;
        }
        let mut raw = vec![0u8; len];
        let ok = unsafe { ht_meta_file_piece_layer_v2(self.0, f, raw.as_mut_ptr().cast(), len) };
        if ok == 0 {
            return None;
        }
        Some(
            raw.chunks_exact(32)
                .map(|c| c.try_into().unwrap())
                .collect(),
        )
    }
    pub fn v2_block_info(&self, piece: usize, offset: usize) -> Option<(usize, u64, usize)> {
        let p = i32::try_from(piece).ok()?;
        let off = i32::try_from(offset).ok()?;
        let mut file_out = 0i32;
        let mut block_index_out = 0u64;
        let mut block_len_out = 0i32;
        let ok = unsafe {
            ht_meta_v2_block_info(
                self.0,
                p,
                off,
                &mut file_out,
                &mut block_index_out,
                &mut block_len_out,
            )
        };
        if ok == 0 || file_out < 0 || block_len_out <= 0 {
            return None;
        }
        Some((file_out as usize, block_index_out, block_len_out as usize))
    }
}

struct FileArray {
    _paths: Vec<CString>,
    native: Vec<NativeFile>,
}
impl FileArray {
    fn new(files: &[File]) -> Result<Self> {
        let paths = files
            .iter()
            .map(|f| {
                CString::new(f.path.as_str()).map_err(|_| Error::Invalid("invalid path".into()))
            })
            .collect::<Result<Vec<_>>>()?;
        let native = paths
            .iter()
            .zip(files)
            .map(|(path, file)| NativeFile {
                path: path.as_ptr(),
                size: file.size,
            })
            .collect();
        Ok(Self {
            _paths: paths,
            native,
        })
    }
}
struct SourceBridge {
    snapshot: Snapshot,
    runtime: tokio::runtime::Handle,
}
unsafe extern "C" fn read(
    ctx: *mut c_void,
    file: u32,
    offset: u64,
    len: u32,
    out: *mut c_char,
) -> i32 {
    let result = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: Native retains the boxed context until its workers have joined.
        let source = unsafe { &*ctx.cast::<SourceBridge>() };
        let bytes =
            source
                .runtime
                .block_on(source.snapshot.read(file as usize, offset, len as usize))?;
        if bytes.len() != len as usize {
            return Err(Error::Content);
        }
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), out.cast(), bytes.len());
        }
        Ok(())
    }));
    if matches!(result, Ok(Ok::<(), Error>(()))) {
        0
    } else {
        -1
    }
}

struct PaidCallbackContext {
    tx: mpsc::UnboundedSender<PaidEvent>,
}

unsafe extern "C" fn paid_on_peer(ctx: *mut c_void, conn_id: u64, event: u8, arg: i32) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let state = unsafe { &*ctx.cast::<PaidCallbackContext>() };
        let ev = match event {
            HT_PAID_EVENT_CONNECTED => PaidEvent::Connected { conn_id },
            HT_PAID_EVENT_HT_PAY => PaidEvent::HtPay {
                conn_id,
                remote_ext_id: arg,
            },
            HT_PAID_EVENT_UNCHOKE => PaidEvent::Unchoke,
            HT_PAID_EVENT_AVAILABILITY => PaidEvent::Availability,
            HT_PAID_EVENT_DISCONNECTED => PaidEvent::Disconnected { conn_id },
            _ => return,
        };
        let _ = state.tx.send(ev);
    }));
}

unsafe extern "C" fn paid_on_message(
    ctx: *mut c_void,
    conn_id: u64,
    data: *const c_char,
    len: usize,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let state = unsafe { &*ctx.cast::<PaidCallbackContext>() };
        let payload = if len == 0 || data.is_null() {
            Vec::new()
        } else {
            unsafe { std::slice::from_raw_parts(data.cast::<u8>(), len) }.to_vec()
        };
        let _ = state.tx.send(PaidEvent::Message { conn_id, payload });
    }));
}

unsafe extern "C" fn paid_on_block(
    ctx: *mut c_void,
    conn_id: u64,
    piece: i32,
    begin: i32,
    data: *const c_char,
    len: usize,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let state = unsafe { &*ctx.cast::<PaidCallbackContext>() };
        let bytes = if len == 0 || data.is_null() {
            Vec::new()
        } else {
            unsafe { std::slice::from_raw_parts(data.cast::<u8>(), len) }.to_vec()
        };
        let _ = state.tx.send(PaidEvent::Block {
            conn_id,
            piece,
            begin,
            data: bytes,
        });
    }));
}

unsafe extern "C" fn paid_on_reject(
    ctx: *mut c_void,
    conn_id: u64,
    piece: i32,
    begin: i32,
    _len: i32,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let state = unsafe { &*ctx.cast::<PaidCallbackContext>() };
        let _ = state.tx.send(PaidEvent::Reject {
            conn_id,
            piece,
            begin,
        });
    }));
}

/// Thread-safe handle for posting `ht_pay` commands onto libtorrent's network executor.
pub(crate) struct PaidBridge(*mut c_void);
// SAFETY: every C function on PaidBridge synchronizes internally via mutexes.
unsafe impl Send for PaidBridge {}
unsafe impl Sync for PaidBridge {}
impl Drop for PaidBridge {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { ht_paid_bridge_free(self.0) }
        }
    }
}
impl PaidBridge {
    pub fn send_ext(&self, conn_id: u64, data: &[u8]) -> Result<()> {
        check(unsafe { ht_paid_send_ext(self.0, conn_id, data.as_ptr().cast(), data.len()) })
    }
    pub fn authorize(
        &self,
        conn_id: u64,
        piece: i32,
        offset: i32,
        length: i32,
        whole_piece: bool,
    ) -> Result<()> {
        check(unsafe {
            ht_paid_authorize(
                self.0,
                conn_id,
                piece,
                offset,
                length,
                u8::from(whole_piece),
            )
        })
    }
    pub fn request_blocks(
        &self,
        conn_id: u64,
        piece: i32,
        offsets: &[i32],
        lengths: &[i32],
    ) -> Result<()> {
        debug_assert_eq!(offsets.len(), lengths.len());
        check(unsafe {
            ht_paid_request_blocks(
                self.0,
                conn_id,
                piece,
                offsets.as_ptr(),
                lengths.as_ptr(),
                offsets.len(),
            )
        })
    }
    pub fn cancel_blocks(&self, conn_id: u64, piece: i32) -> Result<()> {
        check(unsafe { ht_paid_cancel_blocks(self.0, conn_id, piece) })
    }
    pub fn disconnect_peer(&self, conn_id: u64) -> Result<()> {
        check(unsafe { ht_paid_disconnect_peer(self.0, conn_id) })
    }
    pub fn peer_has_piece(&self, conn_id: u64, piece: i32) -> bool {
        unsafe { ht_paid_peer_has_piece(self.0, conn_id, piece) != 0 }
    }
}

fn cancel_ptr(cancel: &AtomicBool) -> *mut c_void {
    (cancel as *const AtomicBool).cast_mut().cast()
}
unsafe extern "C" fn cancelled(ctx: *mut c_void) -> i32 {
    i32::from(unsafe { &*ctx.cast::<AtomicBool>() }.load(Ordering::Acquire))
}
pub(crate) struct CancelOnDrop(pub Arc<AtomicBool>);
impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

pub(crate) struct Native {
    ptr: *mut c_void,
    _source: Option<Box<SourceBridge>>,
    _paid_ctx: Option<Box<PaidCallbackContext>>,
}
// SAFETY: sessions are moved between threads only behind an exclusive async mutex.
unsafe impl Send for Native {}
impl Drop for Native {
    fn drop(&mut self) {
        // The destructor shuts down paid callbacks and joins disk/network workers
        // BEFORE Rust drops `_source` and `_paid_ctx`.
        unsafe {
            ht_session_free(self.ptr);
        }
    }
}
impl Native {
    pub fn open(
        meta: Option<&RawMetadata>,
        magnet: Option<&str>,
        snapshot: Option<Snapshot>,
        options: &NetworkOptions,
        runtime: tokio::runtime::Handle,
    ) -> Result<Self> {
        let (native, _, _) = Self::open_internal(meta, magnet, snapshot, options, runtime, None)?;
        Ok(native)
    }

    pub fn open_paid(
        meta: Option<&RawMetadata>,
        magnet: Option<&str>,
        snapshot: Option<Snapshot>,
        options: &NetworkOptions,
        runtime: tokio::runtime::Handle,
        is_seller: bool,
        paying_only: bool,
    ) -> Result<(Self, Arc<PaidBridge>, mpsc::UnboundedReceiver<PaidEvent>)> {
        let (native, bridge, rx) = Self::open_internal(
            meta,
            magnet,
            snapshot,
            options,
            runtime,
            Some((is_seller, paying_only)),
        )?;
        Ok((
            native,
            bridge.expect("paid bridge present"),
            rx.expect("paid event receiver present"),
        ))
    }

    #[allow(clippy::type_complexity)]
    fn open_internal(
        meta: Option<&RawMetadata>,
        magnet: Option<&str>,
        snapshot: Option<Snapshot>,
        options: &NetworkOptions,
        runtime: tokio::runtime::Handle,
        paid_mode: Option<(bool, bool)>,
    ) -> Result<(
        Self,
        Option<Arc<PaidBridge>>,
        Option<mpsc::UnboundedReceiver<PaidEvent>>,
    )> {
        options.validate()?;
        let listen = CString::new(options.listen.to_string()).unwrap();
        let bootstrap = CString::new(
            options
                .bootstrap
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(","),
        )
        .unwrap();
        let opts = Options {
            listen: listen.as_ptr(),
            bootstrap: bootstrap.as_ptr(),
            cache_bytes: options.cache_bytes as u64,
            connections: options.connections as u32,
            upload_limit: options.upload_limit,
            download_limit: options.download_limit,
            dht: options.dht as u8,
            trackers: options.trackers as u8,
        };
        let mut source = snapshot.map(|snapshot| Box::new(SourceBridge { snapshot, runtime }));
        let files = FileArray::new(source.as_ref().map_or(&[], |s| s.snapshot.files()))?;
        let ctx = source.as_mut().map_or(std::ptr::null_mut(), |s| {
            (&mut **s as *mut SourceBridge).cast()
        });
        let (mut paid_ctx, paid_rx, paid_cb) = if let Some((is_seller, paying_only)) = paid_mode {
            let (tx, rx) = mpsc::unbounded_channel();
            let mut boxed = Box::new(PaidCallbackContext { tx });
            let cb = PaidCallbacks {
                ctx: (&mut *boxed as *mut PaidCallbackContext).cast(),
                on_peer: paid_on_peer,
                on_message: paid_on_message,
                on_block: paid_on_block,
                on_reject: paid_on_reject,
                is_seller: u8::from(is_seller),
                paying_only: u8::from(paying_only),
            };
            (Some(boxed), Some(rx), Some(cb))
        } else {
            (None, None, None)
        };
        let mut bridge_ptr: *mut c_void = std::ptr::null_mut();
        let ptr = match (meta, &paid_cb) {
            (Some(meta), Some(cb)) => unsafe {
                ht_session_open_paid(
                    meta.0,
                    &opts,
                    files.native.as_ptr(),
                    files.native.len(),
                    source.as_ref().map(|_| read as ReadFn),
                    ctx,
                    cb,
                    &mut bridge_ptr,
                )
            },
            (Some(meta), None) => unsafe {
                ht_session_open(
                    meta.0,
                    &opts,
                    files.native.as_ptr(),
                    files.native.len(),
                    source.as_ref().map(|_| read as ReadFn),
                    ctx,
                )
            },
            (None, Some(cb)) => {
                let magnet =
                    CString::new(magnet.ok_or_else(|| Error::Invalid("missing torrent".into()))?)
                        .map_err(|_| Error::Invalid("invalid magnet".into()))?;
                unsafe { ht_session_magnet_paid(magnet.as_ptr(), &opts, cb, &mut bridge_ptr) }
            }
            (None, None) => {
                let magnet =
                    CString::new(magnet.ok_or_else(|| Error::Invalid("missing torrent".into()))?)
                        .map_err(|_| Error::Invalid("invalid magnet".into()))?;
                unsafe { ht_session_magnet(magnet.as_ptr(), &opts) }
            }
        };
        if ptr.is_null() {
            if !bridge_ptr.is_null() {
                unsafe { ht_paid_bridge_free(bridge_ptr) };
            }
            let _ = paid_ctx.take();
            return Err(last_error());
        }
        let bridge = (!bridge_ptr.is_null()).then(|| Arc::new(PaidBridge(bridge_ptr)));
        let mut native = Self {
            ptr,
            _source: source,
            _paid_ctx: paid_ctx,
        };
        for peer in &options.peers {
            native.connect(*peer)?;
        }
        Ok((native, bridge, paid_rx))
    }
    pub fn connect(&mut self, peer: std::net::SocketAddr) -> Result<()> {
        if peer.port() == 0 || peer.ip().is_unspecified() || peer.ip().is_multicast() {
            return Err(Error::Invalid("invalid peer address".into()));
        }
        let address = CString::new(peer.ip().to_string()).unwrap();
        check(unsafe { ht_session_connect(self.ptr, address.as_ptr(), peer.port()) })
    }
    pub fn metadata(&mut self, timeout: u64, cancel: &AtomicBool) -> Result<RawMetadata> {
        RawMetadata::from_ptr(unsafe {
            ht_session_metadata(self.ptr, timeout, cancelled, cancel_ptr(cancel))
        })
    }
    pub fn read(
        &mut self,
        file: usize,
        offset: u64,
        len: usize,
        timeout: u64,
        cancel: &AtomicBool,
    ) -> Result<Vec<u8>> {
        let mut bytes = vec![0; len];
        check(unsafe {
            ht_session_read(
                self.ptr,
                file as i32,
                offset,
                len as u32,
                bytes.as_mut_ptr().cast(),
                timeout,
                cancelled,
                cancel_ptr(cancel),
            )
        })?;
        Ok(bytes)
    }
    pub fn has_verified_piece(&mut self, piece: i32, len: usize) -> Option<Vec<u8>> {
        let mut bytes = vec![0; len];
        let ok = unsafe {
            ht_session_has_verified_piece(self.ptr, piece, bytes.as_mut_ptr().cast(), len)
        };
        (ok != 0).then_some(bytes)
    }
    pub fn put_verified_piece(&mut self, piece: i32, data: &[u8]) -> Result<()> {
        check(unsafe {
            ht_session_put_verified_piece(self.ptr, piece, data.as_ptr().cast(), data.len())
        })
    }
    pub fn fetch_piece(
        &mut self,
        piece: i32,
        len: usize,
        timeout: u64,
        cancel: &AtomicBool,
    ) -> Result<Vec<u8>> {
        let mut bytes = vec![0; len];
        check(unsafe {
            ht_session_fetch_piece(
                self.ptr,
                piece,
                bytes.as_mut_ptr().cast(),
                len,
                timeout,
                cancelled,
                cancel_ptr(cancel),
            )
        })?;
        Ok(bytes)
    }
    pub fn stats(&mut self) -> Result<Stats> {
        let mut stats = Stats::default();
        check(unsafe { ht_session_stats(self.ptr, &mut stats) })?;
        Ok(stats)
    }
}

pub(crate) async fn invoke<T: Send + 'static>(
    engine: Arc<tokio::sync::Mutex<Native>>,
    action: impl FnOnce(&mut Native, &AtomicBool) -> Result<T> + Send + 'static,
) -> Result<T> {
    let mut engine = engine.lock_owned().await;
    let cancel = Arc::new(AtomicBool::new(false));
    let _guard = CancelOnDrop(cancel.clone());
    tokio::task::spawn_blocking(move || action(&mut engine, &cancel)).await?
}
