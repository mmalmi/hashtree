use hashtree_embedded::{HostDaemonOptions, HostDaemonRuntime};
use std::cell::RefCell;
use std::ffi::{c_char, c_void, CString};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::ptr;
use std::sync::Mutex;

struct EmbeddedDaemonHandle {
    runtime: Mutex<HostDaemonRuntime>,
}

thread_local! {
    static LAST_ERROR: RefCell<Option<CString>> = const { RefCell::new(None) };
}

fn set_last_error(message: impl Into<String>) {
    let message = sanitize_c_string(message.into());
    LAST_ERROR.with(|slot| {
        *slot.borrow_mut() = Some(message);
    });
}

fn clear_last_error() {
    LAST_ERROR.with(|slot| {
        *slot.borrow_mut() = None;
    });
}

fn sanitize_c_string(input: String) -> CString {
    let sanitized = input.replace('\0', " ");
    CString::new(sanitized).expect("CString conversion should succeed after sanitizing NULs")
}

unsafe fn string_from_ptr(ptr: *const c_char, label: &str) -> Result<String, String> {
    if ptr.is_null() {
        return Err(format!("{label} pointer was null"));
    }
    let c_str = unsafe { std::ffi::CStr::from_ptr(ptr) };
    c_str
        .to_str()
        .map(|value| value.to_owned())
        .map_err(|_| format!("{label} was not valid UTF-8"))
}

#[unsafe(no_mangle)]
/// Start an embedded daemon rooted at the supplied filesystem path.
///
/// # Safety
///
/// `state_root` must point to a valid NUL-terminated C string for the duration
/// of this call.
pub unsafe extern "C" fn hashtree_embedded_start(state_root: *const c_char) -> *mut c_void {
    catch_unwind(AssertUnwindSafe(|| {
        clear_last_error();

        let state_root = match unsafe { string_from_ptr(state_root, "state_root") } {
            Ok(value) => value,
            Err(error) => {
                set_last_error(error);
                return ptr::null_mut();
            }
        };

        let options = HostDaemonOptions::new(PathBuf::from(state_root));
        match HostDaemonRuntime::start(options) {
            Ok(runtime) => Box::into_raw(Box::new(EmbeddedDaemonHandle {
                runtime: Mutex::new(runtime),
            })) as *mut c_void,
            Err(error) => {
                set_last_error(format!(
                    "failed to start embedded hashtree daemon: {error:#}"
                ));
                ptr::null_mut()
            }
        }
    }))
    .unwrap_or_else(|_| {
        set_last_error("embedded daemon start panicked");
        ptr::null_mut()
    })
}

#[unsafe(no_mangle)]
/// Stop and release an embedded daemon handle.
///
/// # Safety
///
/// A non-null `handle` must have been returned by [`hashtree_embedded_start`]
/// and must not previously have been passed to this function.
pub unsafe extern "C" fn hashtree_embedded_shutdown(handle: *mut c_void) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if handle.is_null() {
            return;
        }
        let handle = unsafe { Box::from_raw(handle.cast::<EmbeddedDaemonHandle>()) };
        let mut runtime = handle
            .runtime
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        runtime.shutdown();
    }));
}

#[unsafe(no_mangle)]
/// Reload the configuration of a running embedded daemon.
///
/// # Safety
///
/// A non-null `handle` must be a live handle returned by
/// [`hashtree_embedded_start`].
pub unsafe extern "C" fn hashtree_embedded_reload(handle: *mut c_void) -> bool {
    catch_unwind(AssertUnwindSafe(|| {
        clear_last_error();
        if handle.is_null() {
            set_last_error("embedded daemon handle was null");
            return false;
        }
        let handle = unsafe { &*handle.cast::<EmbeddedDaemonHandle>() };
        let mut runtime = handle
            .runtime
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match runtime.reload() {
            Ok(_) => true,
            Err(error) => {
                set_last_error(format!(
                    "failed to reload embedded hashtree daemon: {error:#}"
                ));
                false
            }
        }
    }))
    .unwrap_or_else(|_| {
        set_last_error("embedded daemon reload panicked");
        false
    })
}

#[unsafe(no_mangle)]
/// Return the base URL of a running embedded daemon.
///
/// # Safety
///
/// A non-null `handle` must be a live handle returned by
/// [`hashtree_embedded_start`]. The returned string must be released with
/// [`hashtree_embedded_string_free`].
pub unsafe extern "C" fn hashtree_embedded_get_base_url(handle: *const c_void) -> *mut c_char {
    catch_unwind(AssertUnwindSafe(|| {
        clear_last_error();
        if handle.is_null() {
            set_last_error("embedded daemon handle was null");
            return ptr::null_mut();
        }
        let handle = unsafe { &*handle.cast::<EmbeddedDaemonHandle>() };
        let runtime = handle
            .runtime
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(base_url) = runtime.try_base_url() else {
            set_last_error("embedded daemon is not running");
            return ptr::null_mut();
        };
        sanitize_c_string(base_url).into_raw()
    }))
    .unwrap_or_else(|_| {
        set_last_error("embedded daemon base_url panicked");
        ptr::null_mut()
    })
}

#[unsafe(no_mangle)]
/// Return the daemon's Nostr public key.
///
/// # Safety
///
/// A non-null `handle` must be a live handle returned by
/// [`hashtree_embedded_start`]. The returned string must be released with
/// [`hashtree_embedded_string_free`].
pub unsafe extern "C" fn hashtree_embedded_get_self_npub(handle: *const c_void) -> *mut c_char {
    catch_unwind(AssertUnwindSafe(|| {
        clear_last_error();
        if handle.is_null() {
            set_last_error("embedded daemon handle was null");
            return ptr::null_mut();
        }
        let handle = unsafe { &*handle.cast::<EmbeddedDaemonHandle>() };
        let runtime = handle
            .runtime
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(npub) = runtime.try_self_npub() else {
            set_last_error("embedded daemon is not running");
            return ptr::null_mut();
        };
        sanitize_c_string(npub.to_owned()).into_raw()
    }))
    .unwrap_or_else(|_| {
        set_last_error("embedded daemon self_npub panicked");
        ptr::null_mut()
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn hashtree_embedded_take_last_error() -> *mut c_char {
    catch_unwind(|| {
        LAST_ERROR.with(|slot| {
            slot.borrow_mut()
                .take()
                .map(CString::into_raw)
                .unwrap_or(ptr::null_mut())
        })
    })
    .unwrap_or(ptr::null_mut())
}

#[unsafe(no_mangle)]
/// Release a string returned by this library.
///
/// # Safety
///
/// A non-null `value` must have been returned by a Hashtree embedded FFI string
/// function and must not previously have been freed.
pub unsafe extern "C" fn hashtree_embedded_string_free(value: *mut c_char) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if value.is_null() {
            return;
        }
        unsafe {
            drop(CString::from_raw(value));
        }
    }));
}
