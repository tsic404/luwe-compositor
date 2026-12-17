//! C ABI v2 binding for libxserver and the abstract host used by the adapter.
//!
//! The library is loaded dynamically so the compositor build does not need the
//! shared object at compile time. The owner thread calls every ABI entry point;
//! no event is read or descriptor adopted across threads.

use std::ffi::{CStr, CString};
use std::io;
use std::os::fd::{IntoRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::ptr;
use std::sync::Arc;

use thiserror::Error;

pub const ABI_VERSION_V2: u32 = 2;
pub const ROLE_APPLICATION: u32 = 1;
pub const ROLE_XWM: u32 = 2;

pub const EVENT_WINDOW_REQUEST: u32 = 1;
pub const EVENT_WINDOW_CLOSE_REQUEST: u32 = 2;
pub const EVENT_SURFACE_UPSERT: u32 = 5;
pub const EVENT_SURFACE_HIDE: u32 = 6;
pub const EVENT_SURFACE_DESTROY: u32 = 7;

pub const REQUEST_KIND_MAP: u32 = 1;
pub const REQUEST_KIND_CONFIGURE: u32 = 2;
pub const REQUEST_KIND_EWMH_STATE: u32 = 3;
pub const REQUEST_KIND_ACTIVATE: u32 = 4;

pub const DECISION_REJECT: u32 = 0;
pub const DECISION_ACCEPT: u32 = 1;

pub const STATUS_V2_OK: u32 = 0;
pub const STATUS_V2_AGAIN: u32 = 1;
pub const STATUS_V2_LIMIT: u32 = 2;
pub const STATUS_V2_INVALID: u32 = 3;
pub const STATUS_V2_STALE: u32 = 4;
pub const STATUS_V2_NOT_FOUND: u32 = 5;

/// `xsv_inject_input` uses the v1 status values: again/limit/busy mean the
/// seat queue could not take the record yet and the caller must retry.
pub const INJECT_OK: u32 = 0;
pub const INJECT_AGAIN: u32 = 1;
pub const INJECT_LIMIT: u32 = 2;
pub const INJECT_INVALID: u32 = 3;
pub const INJECT_BUSY: u32 = 4;

pub const INPUT_MOTION: u32 = 1;
pub const INPUT_BUTTON_PRESS: u32 = 2;
pub const INPUT_BUTTON_RELEASE: u32 = 3;
pub const INPUT_KEY_PRESS: u32 = 4;
pub const INPUT_KEY_RELEASE: u32 = 5;
pub const INPUT_ACTIVATE: u32 = 6;

const DEFAULT_MAX_REQUEST_UNITS: u32 = 4096;
/// Largest pixel payload a single `GetImage` reply may carry. The reply also
/// has a 32-byte header and shares the XWM output queue with property replies.
pub const CAPTURE_BUDGET: usize = 32 * 1024 * 1024;
pub const REPLY_HEADER_BYTES: usize = 32;
pub const REPLY_QUEUE_HEADROOM: u32 = 8 * 1024;
/// Per-client wire output budget given to libxserver: one maximum capture
/// reply plus header and headroom, below the ABI's 64 MiB upper bound. A
/// capture that does not fit is refused before it can disconnect the XWM.
pub const MAX_OUTPUT_BYTES: u32 =
    (CAPTURE_BUDGET as u32) + (REPLY_HEADER_BYTES as u32) + REPLY_QUEUE_HEADROOM;
const MAX_BYTES: u32 = 64 * 1024 * 1024;
const MAX_WINDOWS: u32 = 128;
const MAX_CLIENTS: u32 = 64;
const MAX_PENDING_EVENTS: u32 = 256;
const MAX_FDS: u32 = 16;
const MAX_XWM_RESOURCES: u32 = 128;

#[derive(Debug, Error)]
pub enum X11Error {
    #[error("cannot load libxserver: {0}")]
    Library(String),
    #[error("libxserver does not report ABI major 2 (got {0})")]
    AbiVersion(u32),
    #[error("libxserver rejected instance creation with status {0}")]
    Create(u32),
    #[error("libxserver rejected client adoption with status {0}")]
    Adopt(u32),
    #[error("libxserver event capacity is smaller than the selected record")]
    EventLimit,
    #[error("libxserver returned unexpected status {0}")]
    Status(u32),
    #[error("x11 socket: {0}")]
    Io(#[from] io::Error),
}

/// Freedesktop error-free normalized event surface for the adapter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BackendEvent {
    WindowRequest {
        request_kind: u32,
        requested_state: u32,
        state_mask: u32,
        instance_generation: u64,
        request_id: u64,
        window_generation: u64,
        expected_state_version: u64,
        xid: u32,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
    },
    WindowCloseRequest {
        protocol: u32,
        instance_generation: u64,
        request_id: u64,
        window_generation: u64,
        xid: u32,
        monotonic_ns: u64,
    },
    SurfaceUpsert {
        instance_generation: u64,
        surface: u64,
        xid: u32,
        window_generation: u64,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
        stacking: u32,
        flags: u32,
        transient: Option<(u32, u64)>,
    },
    SurfaceHide {
        instance_generation: u64,
        surface: u64,
        xid: u32,
        window_generation: u64,
    },
    SurfaceDestroy {
        instance_generation: u64,
        surface: u64,
        xid: u32,
        window_generation: u64,
    },
}

/// One host window decision sent back through `xsv_resolve_window_v2`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowResolution {
    pub decision: u32,
    pub state_mask: u32,
    pub instance_generation: u64,
    pub request_id: u64,
    pub window_generation: u64,
    pub xid: u32,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub state: u32,
    pub focus: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InjectInput {
    Motion {
        x: i32,
        y: i32,
    },
    Button {
        x: i32,
        y: i32,
        button: u32,
        pressed: bool,
    },
    Key {
        x: i32,
        y: i32,
        keycode: u32,
        pressed: bool,
    },
    Activate {
        x: i32,
        y: i32,
    },
}

pub trait XServerBackend {
    fn adopt_stream(&mut self, stream: UnixStream, role: u32) -> Result<(), X11Error>;
    fn dispatch(&mut self, budget: u32) -> u32;
    fn next_event(&mut self) -> Result<Option<BackendEvent>, X11Error>;
    fn resolve_window(&mut self, result: &WindowResolution) -> u32;
    fn inject(&mut self, input: InjectInput) -> u32;
    /// Test seam: a backend may observe facts that arrive while a request is
    /// processed (for example a close advancing the server's window tree).
    fn push_event(&mut self, event: BackendEvent) {
        let _ = event;
    }
    fn shutdown(&mut self);
}

#[repr(C)]
#[derive(Clone, Copy)]
struct XsvFormatV2 {
    size: u32,
    abi_version: u32,
    fourcc: u32,
    plane_count: u32,
    modifier: u64,
    color_model: u32,
    color_range: u32,
    sync_modes: u32,
    reserved: u32,
}

#[repr(C)]
struct XsvConfigV2 {
    size: u32,
    abi_version: u32,
    flags: u32,
    root_width: u32,
    root_height: u32,
    root_width_mm: u32,
    root_height_mm: u32,
    max_clients: u32,
    max_windows: u32,
    max_pixmaps: u32,
    max_bytes: u32,
    max_pending_events: u32,
    max_fds: u32,
    max_xwm_resources: u32,
    max_request_units: u32,
    max_output_bytes: u32,
    max_queued_input: u32,
    cookie_len: u32,
    format_count: u32,
    reserved: u32,
    enabled_profiles: u64,
    max_buffer_bytes: u64,
    cookie: *const u8,
    formats: *const XsvFormatV2,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct XsvWindowRequestV2 {
    size: u32,
    abi_version: u32,
    request_kind: u32,
    requested_state: u32,
    state_mask: u32,
    reserved: u32,
    instance_generation: u64,
    request_id: u64,
    window_generation: u64,
    expected_state_version: u64,
    xid: u32,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct XsvWindowCloseRequestV2 {
    size: u32,
    abi_version: u32,
    protocol: u32,
    reserved: u32,
    instance_generation: u64,
    request_id: u64,
    window_generation: u64,
    xid: u32,
    reserved2: u32,
    monotonic_ns: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct XsvSurfaceUpsertV2 {
    size: u32,
    abi_version: u32,
    flags: u32,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    stacking: u32,
    xid: u32,
    reserved: u32,
    window_generation: u64,
    transient_instance_generation: u64,
    transient_xid: u32,
    transient_reserved: u32,
    transient_window_generation: u64,
}

#[repr(C)]
union XsvEventPayloadV2 {
    window_request: XsvWindowRequestV2,
    window_close_request: XsvWindowCloseRequestV2,
    surface_upsert: XsvSurfaceUpsertV2,
    reserved: [u64; 18],
}

#[repr(C)]
struct XsvEventV2 {
    size: u32,
    abi_version: u32,
    tag: u32,
    flags: u32,
    instance_generation: u64,
    sequence: u64,
    request_id: u64,
    object_id: u64,
    object_generation: u64,
    frame_sequence: u64,
    xid: u32,
    status: u32,
    payload_size: u32,
    fd_count: u32,
    monotonic_ns: u64,
    fds: [i32; 5],
    reserved: u32,
    payload: XsvEventPayloadV2,
}

#[repr(C)]
pub struct XsvWindowResultV2 {
    size: u32,
    abi_version: u32,
    decision: u32,
    state_mask: u32,
    instance_generation: u64,
    request_id: u64,
    window_generation: u64,
    xid: u32,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    state: u32,
    focus: u32,
    reserved: u32,
}

#[repr(C)]
struct XsvInput {
    size: u32,
    abi_version: u32,
    kind: u32,
    flags: u32,
    x: i32,
    y: i32,
    keycode: u32,
    button: u32,
    time: u64,
}

type FnCreateV2 = unsafe extern "C" fn(*const XsvConfigV2, *mut *mut std::ffi::c_void) -> u32;
type FnAdoptClientV2 = unsafe extern "C" fn(*mut std::ffi::c_void, RawFd, u32) -> u32;
type FnDispatch = unsafe extern "C" fn(*mut std::ffi::c_void, u32) -> u32;
type FnNextEventV2 = unsafe extern "C" fn(*mut std::ffi::c_void, *mut XsvEventV2) -> u32;
type FnResolveWindowV2 =
    unsafe extern "C" fn(*mut std::ffi::c_void, *const XsvWindowResultV2) -> u32;
type FnInjectInput = unsafe extern "C" fn(*mut std::ffi::c_void, *const XsvInput) -> u32;
type FnAbiVersion = unsafe extern "C" fn() -> u32;
type FnStop = unsafe extern "C" fn(*mut std::ffi::c_void) -> u32;
type FnDestroy = unsafe extern "C" fn(*mut std::ffi::c_void) -> u32;

struct LibraryApi {
    handle: *mut std::ffi::c_void,
    create_v2: FnCreateV2,
    adopt_client_v2: FnAdoptClientV2,
    dispatch: FnDispatch,
    next_event_v2: FnNextEventV2,
    resolve_window_v2: FnResolveWindowV2,
    inject_input: FnInjectInput,
    stop: FnStop,
    destroy: FnDestroy,
}

// SAFETY: function pointers are immutable after load; the library handle is
// only closed when the last API owner drops on the process exit path.
unsafe impl Send for LibraryApi {}
unsafe impl Sync for LibraryApi {}

impl Drop for LibraryApi {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            // SAFETY: the handle came from dlopen and is no longer in use.
            unsafe {
                libc::dlclose(self.handle);
            }
        }
    }
}

impl LibraryApi {
    fn load(path: &CStr) -> Result<Arc<Self>, X11Error> {
        // SAFETY: `path` is a valid NUL-terminated string; RTLD_NOW resolves all
        // symbols before the handle is used.
        let handle = unsafe { libc::dlopen(path.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        if handle.is_null() {
            return Err(X11Error::Library(last_error()));
        }
        let api = LibraryApi {
            handle,
            create_v2: load_symbol(handle, b"xsv_create_v2\0")?,
            adopt_client_v2: load_symbol(handle, b"xsv_adopt_client_v2\0")?,
            dispatch: load_symbol(handle, b"xsv_dispatch\0")?,
            next_event_v2: load_symbol(handle, b"xsv_next_event_v2\0")?,
            resolve_window_v2: load_symbol(handle, b"xsv_resolve_window_v2\0")?,
            inject_input: load_symbol(handle, b"xsv_inject_input\0")?,
            stop: load_symbol(handle, b"xsv_stop\0")?,
            destroy: load_symbol(handle, b"xsv_destroy\0")?,
        };
        let version_fn: FnAbiVersion = load_symbol(handle, b"xsv_abi_version_v2\0")?;
        // SAFETY: the symbol has the declared ABI signature.
        let major = unsafe { version_fn() };
        if major != ABI_VERSION_V2 {
            return Err(X11Error::AbiVersion(major));
        }
        Ok(Arc::new(api))
    }
}

fn last_error() -> String {
    // SAFETY: dlerror returns either NULL or a NUL-terminated string.
    unsafe {
        let pointer = libc::dlerror();
        if pointer.is_null() {
            "unknown loader error".to_string()
        } else {
            CStr::from_ptr(pointer).to_string_lossy().into_owned()
        }
    }
}

fn load_symbol<T: Copy>(handle: *mut std::ffi::c_void, name: &[u8]) -> Result<T, X11Error> {
    debug_assert!(name.ends_with(b"\0"));
    // SAFETY: the name is NUL-terminated and the handle is a live dlopen handle.
    let symbol = unsafe { libc::dlsym(handle, name.as_ptr().cast()) };
    if symbol.is_null() {
        return Err(X11Error::Library(format!(
            "missing symbol {}: {}",
            String::from_utf8_lossy(&name[..name.len() - 1]),
            last_error()
        )));
    }
    debug_assert_eq!(
        std::mem::size_of::<T>(),
        std::mem::size_of::<*mut std::ffi::c_void>()
    );
    // SAFETY: the symbol matches the declared C function pointer type.
    Ok(unsafe { std::mem::transmute_copy::<*mut std::ffi::c_void, T>(&symbol) })
}

/// A created libxserver ABI major 2 instance.
pub struct LibxServer {
    api: Arc<LibraryApi>,
    instance: *mut std::ffi::c_void,
}

impl LibxServer {
    pub fn load(
        cookie: &[u8],
        root_width: u32,
        root_height: u32,
        max_queued_input: u32,
    ) -> Result<Self, X11Error> {
        let path = CString::new("libxserver.so").expect("static name");
        let api = LibraryApi::load(&path)?;
        Self::with_api(api, cookie, root_width, root_height, max_queued_input)
    }

    /// Test seam: load the shared object from an explicit path.
    #[doc(hidden)]
    pub fn load_path(
        path: &std::path::Path,
        cookie: &[u8],
        root_width: u32,
        root_height: u32,
        max_queued_input: u32,
    ) -> Result<Self, X11Error> {
        let path = CString::new(path.to_string_lossy().as_bytes())
            .map_err(|_| X11Error::Library("path contains NUL".to_string()))?;
        let api = LibraryApi::load(&path)?;
        Self::with_api(api, cookie, root_width, root_height, max_queued_input)
    }

    fn with_api(
        api: Arc<LibraryApi>,
        cookie: &[u8],
        root_width: u32,
        root_height: u32,
        max_queued_input: u32,
    ) -> Result<Self, X11Error> {
        if cookie.is_empty() || cookie.len() > 4096 {
            return Err(X11Error::Library("invalid cookie length".to_string()));
        }
        let config = XsvConfigV2 {
            size: std::mem::size_of::<XsvConfigV2>() as u32,
            abi_version: ABI_VERSION_V2,
            flags: 0,
            root_width,
            root_height,
            root_width_mm: 0,
            root_height_mm: 0,
            max_clients: MAX_CLIENTS,
            max_windows: MAX_WINDOWS,
            max_pixmaps: 64,
            max_bytes: MAX_BYTES,
            max_pending_events: MAX_PENDING_EVENTS,
            max_fds: MAX_FDS,
            max_xwm_resources: MAX_XWM_RESOURCES,
            max_request_units: DEFAULT_MAX_REQUEST_UNITS,
            max_output_bytes: MAX_OUTPUT_BYTES,
            max_queued_input,
            cookie_len: cookie.len() as u32,
            format_count: 0,
            reserved: 0,
            enabled_profiles: crate::capabilities::ENABLED_PROFILES,
            max_buffer_bytes: u64::from(MAX_BYTES),
            cookie: cookie.as_ptr(),
            formats: ptr::null(),
        };
        let mut instance = ptr::null_mut();
        // SAFETY: the config outlives the call and borrowed pointers are valid.
        let status = unsafe { (api.create_v2)(&config, &mut instance) };
        if status != STATUS_V2_OK {
            return Err(X11Error::Create(status));
        }
        Ok(LibxServer { api, instance })
    }
}

impl XServerBackend for LibxServer {
    fn adopt_stream(&mut self, stream: UnixStream, role: u32) -> Result<(), X11Error> {
        let fd = stream.into_raw_fd();
        // SAFETY: fd is a connected Unix stream descriptor owned by this call
        // on success; on failure the contract leaves it with the caller, so it
        // is closed before returning.
        let status = unsafe { (self.api.adopt_client_v2)(self.instance, fd, role) };
        if status != STATUS_V2_OK {
            // SAFETY: adoption failed and the library left the fd with us.
            unsafe {
                libc::close(fd);
            }
            return Err(X11Error::Adopt(status));
        }
        Ok(())
    }

    fn dispatch(&mut self, budget: u32) -> u32 {
        // SAFETY: owner thread with a live instance pointer.
        unsafe { (self.api.dispatch)(self.instance, budget) }
    }

    fn next_event(&mut self) -> Result<Option<BackendEvent>, X11Error> {
        let mut event: XsvEventV2 = unsafe { std::mem::zeroed() };
        event.size = std::mem::size_of::<XsvEventV2>() as u32;
        event.abi_version = ABI_VERSION_V2;
        // SAFETY: the record has the full caller capacity and version prefix.
        let status = unsafe { (self.api.next_event_v2)(self.instance, &mut event) };
        match status {
            STATUS_V2_AGAIN => Ok(None),
            STATUS_V2_OK => Ok(Some(decode_event(&event)?)),
            STATUS_V2_LIMIT => Err(X11Error::EventLimit),
            other => Err(X11Error::Status(other)),
        }
    }

    fn resolve_window(&mut self, result: &WindowResolution) -> u32 {
        let raw = XsvWindowResultV2 {
            size: std::mem::size_of::<XsvWindowResultV2>() as u32,
            abi_version: ABI_VERSION_V2,
            decision: result.decision,
            state_mask: result.state_mask,
            instance_generation: result.instance_generation,
            request_id: result.request_id,
            window_generation: result.window_generation,
            xid: result.xid,
            x: result.x,
            y: result.y,
            width: result.width,
            height: result.height,
            state: result.state,
            focus: result.focus,
            reserved: 0,
        };
        // SAFETY: owner thread with a live instance and fully initialized record.
        unsafe { (self.api.resolve_window_v2)(self.instance, &raw) }
    }

    fn inject(&mut self, input: InjectInput) -> u32 {
        let (kind, x, y, keycode, button) = match input {
            InjectInput::Motion { x, y } => (INPUT_MOTION, x, y, 0, 0),
            InjectInput::Button {
                x,
                y,
                button,
                pressed,
            } => (
                if pressed {
                    INPUT_BUTTON_PRESS
                } else {
                    INPUT_BUTTON_RELEASE
                },
                x,
                y,
                0,
                button,
            ),
            InjectInput::Activate { x, y } => (INPUT_ACTIVATE, x, y, 0, 0),
            InjectInput::Key {
                x,
                y,
                keycode,
                pressed,
            } => (
                if pressed {
                    INPUT_KEY_PRESS
                } else {
                    INPUT_KEY_RELEASE
                },
                x,
                y,
                keycode,
                0,
            ),
        };
        let raw = XsvInput {
            size: std::mem::size_of::<XsvInput>() as u32,
            abi_version: 1,
            kind,
            flags: 0,
            x,
            y,
            keycode,
            button,
            time: 0,
        };
        // SAFETY: owner thread with a live instance and complete input record.
        unsafe { (self.api.inject_input)(self.instance, &raw) }
    }

    fn shutdown(&mut self) {
        if !self.instance.is_null() {
            // SAFETY: owner thread; stop and destroy are valid on a live instance.
            unsafe {
                let _ = (self.api.stop)(self.instance);
                let _ = (self.api.destroy)(self.instance);
            }
            self.instance = ptr::null_mut();
        }
    }
}

impl Drop for LibxServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn decode_event(event: &XsvEventV2) -> Result<BackendEvent, X11Error> {
    match event.tag {
        EVENT_WINDOW_REQUEST => {
            // SAFETY: the tag selects this union member and the ABI validates
            // the record size before writing it.
            let request = unsafe { event.payload.window_request };
            Ok(BackendEvent::WindowRequest {
                request_kind: request.request_kind,
                requested_state: request.requested_state,
                state_mask: request.state_mask,
                instance_generation: request.instance_generation,
                request_id: request.request_id,
                window_generation: request.window_generation,
                expected_state_version: request.expected_state_version,
                xid: request.xid,
                x: request.x,
                y: request.y,
                width: request.width,
                height: request.height,
            })
        }
        EVENT_WINDOW_CLOSE_REQUEST => {
            // SAFETY: tag-selected member of the validated record.
            let request = unsafe { event.payload.window_close_request };
            Ok(BackendEvent::WindowCloseRequest {
                protocol: request.protocol,
                instance_generation: request.instance_generation,
                request_id: request.request_id,
                window_generation: request.window_generation,
                xid: request.xid,
                monotonic_ns: request.monotonic_ns,
            })
        }
        EVENT_SURFACE_UPSERT => {
            // SAFETY: tag-selected member of the validated record.
            let upsert = unsafe { event.payload.surface_upsert };
            let transient =
                if upsert.transient_instance_generation != 0 && upsert.transient_xid != 0 {
                    Some((upsert.transient_xid, upsert.transient_window_generation))
                } else {
                    None
                };
            Ok(BackendEvent::SurfaceUpsert {
                instance_generation: event.instance_generation,
                surface: event.object_id,
                xid: upsert.xid,
                window_generation: upsert.window_generation,
                x: upsert.x,
                y: upsert.y,
                width: upsert.width,
                height: upsert.height,
                stacking: upsert.stacking,
                flags: upsert.flags,
                transient,
            })
        }
        EVENT_SURFACE_HIDE => Ok(BackendEvent::SurfaceHide {
            instance_generation: event.instance_generation,
            surface: event.object_id,
            xid: event.xid,
            window_generation: event.object_generation,
        }),
        EVENT_SURFACE_DESTROY => Ok(BackendEvent::SurfaceDestroy {
            instance_generation: event.instance_generation,
            surface: event.object_id,
            xid: event.xid,
            window_generation: event.object_generation,
        }),
        other => Err(X11Error::Status(other)),
    }
}

/// Number of bytes of the fixed event header. Kept for layout assertions in
/// tests.
pub const EVENT_HEADER_BYTES: usize = 112;

/// Layout expectations verified against `include/libxserver.h`.
pub fn abi_layout_ok() -> bool {
    std::mem::size_of::<XsvConfigV2>() == 112
        && std::mem::size_of::<XsvWindowRequestV2>() == 80
        && std::mem::size_of::<XsvWindowCloseRequestV2>() == 56
        && std::mem::size_of::<XsvSurfaceUpsertV2>() == 72
        && std::mem::size_of::<XsvWindowResultV2>() == 72
        && std::mem::offset_of!(XsvEventV2, payload) == EVENT_HEADER_BYTES
}
