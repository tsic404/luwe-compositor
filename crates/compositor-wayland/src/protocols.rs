//! Protocol adapter for the native Wayland endpoint.
//!
//! The adapter owns protocol objects and translates their requests into calls
//! on [`SessionModel`], which is the only owner of window facts. Nothing here
//! grants system authority: admission, login generation and endpoint identity
//! are checked before a client is inserted, and the compositor only reports
//! facts for the domain it runs in.

use std::collections::HashMap;
use std::os::fd::{AsFd, OwnedFd};
use std::sync::{Arc, Mutex};

use compositor_core::{
    BufferInfo, ClientId as CoreClientId, FrameSources, ModelError, Point, Rect, Region,
    SessionModel, SourceImage, SourcePixels, SurfaceId as CoreSurfaceId, Transform,
    WindowId as CoreWindowId,
};
use wayland_backend::server::ClientId as BackendClientId;
use wayland_protocols::xdg::shell::server::{
    xdg_popup, xdg_positioner, xdg_surface, xdg_toplevel, xdg_wm_base,
};
use wayland_server::protocol::{
    wl_buffer, wl_callback, wl_compositor, wl_keyboard, wl_output, wl_pointer, wl_region, wl_seat,
    wl_shm, wl_shm_pool, wl_surface, wl_touch,
};
use wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, WEnum,
};

use crate::endpoint::EndpointIdentity;

/// Initial configure size for toplevels. Layout policy belongs to a later
/// stage, so the endpoint only ensures a client can compute a size.
pub const DEFAULT_CONFIGURE_SIZE: (i32, i32) = (640, 480);

const MAX_SHM_POOL_BYTES: i32 = 256 * 1024 * 1024;
const FORMAT_ARGB8888: u32 = 0;
const FORMAT_XRGB8888: u32 = 1;

struct ClientRecord {
    core: CoreClientId,
}

#[derive(Clone, Default)]
struct SeatResources {
    pointer: Option<wl_pointer::WlPointer>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
}

#[derive(Clone, Copy)]
struct ClientToken(CoreClientId);

#[derive(Clone)]
struct SurfaceUserData {
    id: CoreSurfaceId,
    aux: Arc<SurfaceAux>,
}

/// What the pending commit will attach: nothing changed since the last commit,
/// an explicit buffer, or an explicit detachment. A commit without `attach`
/// keeps the current buffer and its pixels.
#[derive(Default)]
enum PendingAttach {
    #[default]
    Unchanged,
    Attached(wl_buffer::WlBuffer),
    Detached,
}

#[derive(Default)]
struct SurfaceAux {
    callbacks: Mutex<Vec<wl_callback::WlCallback>>,
    attach: Mutex<PendingAttach>,
}

struct BufferData {
    pool: Arc<OwnedFd>,
    offset: u32,
    width: u32,
    height: u32,
    stride: u32,
    format: u32,
}

struct RegionData {
    region: Mutex<Region>,
}

struct ShmPoolData {
    size: Mutex<i32>,
    fd: Arc<OwnedFd>,
}

struct XdgSurfaceData {
    surface: wl_surface::WlSurface,
    surface_id: CoreSurfaceId,
    configure_serial: Mutex<Option<u32>>,
}

#[derive(Clone, Copy)]
struct WindowData {
    id: CoreWindowId,
}

/// Domain state wired into the Wayland dispatch.
pub struct EndpointState {
    model: SessionModel,
    login_generation: u64,
    session_uid: u32,
    identity: Arc<EndpointIdentity>,
    clients: HashMap<BackendClientId, ClientRecord>,
    by_core: HashMap<CoreClientId, BackendClientId>,
    seats: HashMap<CoreClientId, SeatResources>,
    serial: u32,
    reported_keyboard_focus: Option<CoreWindowId>,
    reported_pointer_focus: Option<CoreWindowId>,
    last_pointer: Point,
    window_surfaces: HashMap<CoreWindowId, wl_surface::WlSurface>,
    /// Pixels copied from the buffer committed for each surface revision.
    images: HashMap<CoreSurfaceId, Arc<SourceImage>>,
}

impl EndpointState {
    pub fn new(identity: Arc<EndpointIdentity>, login_generation: u64) -> Self {
        let endpoint_generation = identity.endpoint_generation;
        let session_uid = identity.session_uid;
        EndpointState {
            model: SessionModel::new(endpoint_generation),
            login_generation,
            session_uid,
            identity,
            clients: HashMap::new(),
            by_core: HashMap::new(),
            seats: HashMap::new(),
            serial: 0,
            reported_keyboard_focus: None,
            reported_pointer_focus: None,
            last_pointer: Point::default(),
            window_surfaces: HashMap::new(),
            images: HashMap::new(),
        }
    }

    pub fn model(&self) -> &SessionModel {
        &self.model
    }

    pub fn model_mut(&mut self) -> &mut SessionModel {
        &mut self.model
    }

    pub fn identity(&self) -> &EndpointIdentity {
        &self.identity
    }

    pub fn session_uid(&self) -> u32 {
        self.session_uid
    }

    pub fn login_generation(&self) -> u64 {
        self.login_generation
    }

    /// Install the committed source pixels for one surface revision. The
    /// native Wayland adapter calls this on commit; another source adapter
    /// (for example X11) uses the same entry so composition reads one format.
    pub fn install_source(&mut self, surface: CoreSurfaceId, image: SourceImage) {
        self.images.insert(surface, Arc::new(image));
    }

    /// Register an admitted connection in the domain model.
    pub fn admit(&mut self, backend: BackendClientId, uid: u32) -> CoreClientId {
        let core = self.model.begin_client(self.login_generation, uid);
        self.clients.insert(backend.clone(), ClientRecord { core });
        self.by_core.insert(core, backend);
        self.seats.insert(core, SeatResources::default());
        core
    }

    /// Remove a disconnected client from the model, input routing and seat map.
    pub fn remove_client(&mut self, backend: BackendClientId) {
        let Some(record) = self.clients.remove(&backend) else {
            return;
        };
        self.by_core.remove(&record.core);
        self.seats.remove(&record.core);
        let _ = self.model.end_client(record.core);
        self.window_surfaces
            .retain(|window, _| self.model.owns_window(*window));
        self.images
            .retain(|surface, _| self.model.surface(*surface).is_some());
        self.sync_focus();
    }

    fn core_client(&self, backend: &BackendClientId) -> Option<CoreClientId> {
        self.clients.get(backend).map(|record| record.core)
    }

    fn next_serial(&mut self) -> u32 {
        self.serial = self.serial.wrapping_add(1);
        self.serial
    }

    fn keyboard_for(&self, window: CoreWindowId) -> Option<wl_keyboard::WlKeyboard> {
        let client = self.model.client_of_window(window)?;
        self.seats.get(&client)?.keyboard.clone()
    }

    fn pointer_for(&self, window: CoreWindowId) -> Option<wl_pointer::WlPointer> {
        let client = self.model.client_of_window(window)?;
        self.seats.get(&client)?.pointer.clone()
    }

    /// Send focus enter/leave for the model's current keyboard and pointer
    /// focus. Serial numbers advance per event.
    pub fn sync_focus(&mut self) {
        let keyboard_now = self
            .model
            .keyboard_focus()
            .filter(|window| self.keyboard_for(*window).is_some());
        if keyboard_now != self.reported_keyboard_focus {
            if let Some(previous) = self.reported_keyboard_focus {
                if let (Some(surface), Some(keyboard)) = (
                    self.window_surfaces.get(&previous).cloned(),
                    self.keyboard_for(previous),
                ) {
                    keyboard.leave(self.next_serial(), &surface);
                }
            }
            if let Some(next) = keyboard_now {
                if let (Some(surface), Some(keyboard)) = (
                    self.window_surfaces.get(&next).cloned(),
                    self.keyboard_for(next),
                ) {
                    keyboard.enter(self.next_serial(), &surface, Vec::new());
                }
            }
            self.reported_keyboard_focus = keyboard_now;
        }

        let pointer_now = self
            .model
            .pointer_focus()
            .filter(|window| self.pointer_for(*window).is_some());
        if pointer_now != self.reported_pointer_focus {
            if let Some(previous) = self.reported_pointer_focus {
                if let (Some(surface), Some(pointer)) = (
                    self.window_surfaces.get(&previous).cloned(),
                    self.pointer_for(previous),
                ) {
                    pointer.leave(self.next_serial(), &surface);
                }
            }
            if let Some(next) = pointer_now {
                if let (Some(surface), Some(pointer), Some(window)) = (
                    self.window_surfaces.get(&next).cloned(),
                    self.pointer_for(next),
                    self.model.window(next),
                ) {
                    let x = self.last_pointer.x - window.geometry.x;
                    let y = self.last_pointer.y - window.geometry.y;
                    pointer.enter(self.next_serial(), &surface, f64::from(x), f64::from(y));
                }
            }
            self.reported_pointer_focus = pointer_now;
        }
    }

    /// Route pointer motion from the current domain input to the window model.
    pub fn pointer_motion(&mut self, point: Point) -> Option<CoreWindowId> {
        self.last_pointer = point;
        let hit = self.model.pointer_motion(point);
        if self.reported_pointer_focus == hit && self.reported_pointer_focus.is_some() {
            if let Some(window) = hit {
                if let (Some(pointer), Some(snapshot)) =
                    (self.pointer_for(window), self.model.window(window))
                {
                    pointer.motion(
                        0,
                        f64::from(point.x - snapshot.geometry.x),
                        f64::from(point.y - snapshot.geometry.y),
                    );
                }
            }
        }
        self.sync_focus();
        hit
    }

    /// Route a pointer button event; a press focuses and raises the hit window.
    pub fn pointer_button(&mut self, button: u32, pressed: bool) -> Option<CoreWindowId> {
        let hit = self.model.pointer_button(pressed);
        self.sync_focus();
        if let Some(window) = hit {
            if self.reported_pointer_focus == Some(window) {
                if let Some(pointer) = self.pointer_for(window) {
                    pointer.button(
                        self.next_serial(),
                        0,
                        button,
                        if pressed {
                            wl_pointer::ButtonState::Pressed
                        } else {
                            wl_pointer::ButtonState::Released
                        },
                    );
                }
            }
        }
        hit
    }

    /// Change keyboard focus from the domain policy and deliver the change.
    pub fn focus_window(&mut self, window: Option<CoreWindowId>) -> Result<(), ModelError> {
        let result = self.model.set_keyboard_focus(window);
        self.sync_focus();
        result
    }

    /// Number of admitted connections in this endpoint instance.
    pub fn connected_clients(&self) -> usize {
        self.clients.len()
    }

    /// Backend ids of every currently admitted connection.
    pub fn client_ids(&self) -> Vec<BackendClientId> {
        self.clients.keys().cloned().collect()
    }

    /// Drop every connection, window and input route when the producer
    /// authorization ends. The endpoint generation and serial counter stay
    /// monotonic, so no identity from the revoked generation is reused.
    pub fn clear(&mut self) {
        self.model.clear();
        self.clients.clear();
        self.by_core.clear();
        self.seats.clear();
        self.window_surfaces.clear();
        self.images.clear();
        self.reported_keyboard_focus = None;
        self.reported_pointer_focus = None;
    }
}

fn surface_handle(resource: &wl_surface::WlSurface) -> Option<SurfaceItem> {
    let data = resource.data::<SurfaceUserData>()?;
    Some(SurfaceItem {
        id: data.id,
        aux: data.aux.clone(),
    })
}

#[derive(Clone)]
struct SurfaceItem {
    id: CoreSurfaceId,
    aux: Arc<SurfaceAux>,
}

fn apply_commit(state: &mut EndpointState, surface: SurfaceItem) {
    let frame = state.model.commit_surface(surface.id);
    let revision = frame.as_ref().ok().map(|frame| frame.revision);
    let pending = std::mem::replace(
        &mut *surface.aux.attach.lock().expect("attach lock"),
        PendingAttach::Unchanged,
    );
    match pending {
        PendingAttach::Attached(buffer) => {
            let captured = match (buffer.data::<BufferData>(), revision) {
                (Some(info), Some(revision)) => capture_source(info, revision),
                _ => None,
            };
            // The pixels are copied before the client may reuse its buffer.
            buffer.release();
            match captured {
                Some(image) => {
                    state.images.insert(surface.id, Arc::new(image));
                }
                None => {
                    state.images.remove(&surface.id);
                }
            }
        }
        PendingAttach::Detached => {
            state.images.remove(&surface.id);
        }
        PendingAttach::Unchanged => {
            // The commit changed attributes only; the current buffer and its
            // pixels stay current under the new revision.
            if let (Some(revision), Some(existing)) =
                (revision, state.images.get(&surface.id).cloned())
            {
                let updated = SourceImage {
                    revision,
                    ..(*existing).clone()
                };
                state.images.insert(surface.id, Arc::new(updated));
            }
        }
    }
    let callbacks: Vec<wl_callback::WlCallback> = surface
        .aux
        .callbacks
        .lock()
        .expect("callback lock")
        .drain(..)
        .collect();
    for callback in callbacks {
        callback.done(0);
    }
    state.sync_focus();
}

/// Copy the bounded region of a committed `wl_shm` buffer. A short or failed
/// read leaves no image, so the frame that needs it is refused instead of
/// being composed from stale pixels.
fn capture_source(info: &BufferData, revision: u64) -> Option<SourceImage> {
    if info.width == 0 || info.height == 0 || info.stride < info.width.saturating_mul(4) {
        return None;
    }
    let len = usize::try_from(u64::from(info.stride).checked_mul(u64::from(info.height))?).ok()?;
    let mut pixels = vec![0u8; len];
    let mut filled = 0usize;
    while filled < len {
        let offset = i64::from(info.offset).checked_add(filled as i64)?;
        let read = nix::sys::uio::pread(info.pool.as_fd(), &mut pixels[filled..], offset).ok()?;
        if read == 0 {
            return None;
        }
        filled += read;
    }
    Some(SourceImage {
        revision,
        width: info.width,
        height: info.height,
        stride: info.stride,
        format: info.format,
        pixels: pixels.into(),
    })
}

impl FrameSources for EndpointState {
    fn source(&self, surface: CoreSurfaceId, revision: u64) -> Option<SourcePixels<'_>> {
        let image = self.images.get(&surface)?;
        if image.revision != revision {
            return None;
        }
        Some(SourcePixels {
            width: image.width,
            height: image.height,
            stride: image.stride,
            format: image.format,
            valid: Rect::new(0, 0, image.width as i32, image.height as i32),
            bytes: &image.pixels,
        })
    }
}

impl GlobalDispatch<wl_compositor::WlCompositor, ()> for EndpointState {
    fn bind(
        _state: &mut Self,
        _handle: &DisplayHandle,
        _client: &Client,
        resource: New<wl_compositor::WlCompositor>,
        _global_data: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        data_init.init(resource, ());
    }
}

impl Dispatch<wl_compositor::WlCompositor, ()> for EndpointState {
    fn request(
        state: &mut Self,
        client: &Client,
        _resource: &wl_compositor::WlCompositor,
        request: wl_compositor::Request,
        _data: &(),
        _dhandle: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            wl_compositor::Request::CreateSurface { id } => {
                if let Some(core) = state.core_client(&client.id()) {
                    if let Ok(surface) = state.model.create_surface(core) {
                        data_init.init(
                            id,
                            SurfaceUserData {
                                id: surface,
                                aux: Arc::new(SurfaceAux::default()),
                            },
                        );
                    }
                }
            }
            wl_compositor::Request::CreateRegion { id } => {
                data_init.init(
                    id,
                    RegionData {
                        region: Mutex::new(Region::new()),
                    },
                );
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_region::WlRegion, RegionData> for EndpointState {
    fn request(
        _state: &mut Self,
        _client: &Client,
        _resource: &wl_region::WlRegion,
        request: wl_region::Request,
        data: &RegionData,
        _dhandle: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            wl_region::Request::Add {
                x,
                y,
                width,
                height,
            } => {
                data.region
                    .lock()
                    .expect("region lock")
                    .add(Rect::new(x, y, width, height));
            }
            wl_region::Request::Subtract {
                x,
                y,
                width,
                height,
            } => {
                data.region
                    .lock()
                    .expect("region lock")
                    .subtract(Rect::new(x, y, width, height));
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_surface::WlSurface, SurfaceUserData> for EndpointState {
    fn request(
        state: &mut Self,
        _client: &Client,
        _resource: &wl_surface::WlSurface,
        request: wl_surface::Request,
        data: &SurfaceUserData,
        _dhandle: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            wl_surface::Request::Attach { buffer, x: _, y: _ } => {
                let pending = buffer.as_ref().and_then(|buffer| {
                    let info = buffer.data::<BufferData>()?;
                    Some(BufferInfo {
                        width: info.width,
                        height: info.height,
                        stride: info.stride,
                        format: info.format,
                    })
                });
                let _ = state.model.attach_buffer(data.id, pending);
                *data.aux.attach.lock().expect("attach lock") = match buffer {
                    Some(buffer) => PendingAttach::Attached(buffer),
                    None => PendingAttach::Detached,
                };
            }
            wl_surface::Request::Damage {
                x,
                y,
                width,
                height,
            }
            | wl_surface::Request::DamageBuffer {
                x,
                y,
                width,
                height,
            } => {
                let _ = state.model.damage(data.id, Rect::new(x, y, width, height));
            }
            wl_surface::Request::Frame { callback } => {
                let resource = data_init.init::<wl_callback::WlCallback, ()>(callback, ());
                data.aux
                    .callbacks
                    .lock()
                    .expect("callback lock")
                    .push(resource);
            }
            wl_surface::Request::SetOpaqueRegion { region } => {
                let snapshot = region
                    .as_ref()
                    .and_then(|region| region.data::<RegionData>())
                    .map(|region| region.region.lock().expect("region lock").clone());
                let _ = state.model.set_opaque_region(data.id, snapshot);
            }
            wl_surface::Request::SetInputRegion { region } => {
                let snapshot = region
                    .as_ref()
                    .and_then(|region| region.data::<RegionData>())
                    .map(|region| region.region.lock().expect("region lock").clone());
                let _ = state.model.set_input_region(data.id, snapshot);
            }
            wl_surface::Request::SetBufferTransform { transform } => {
                let transform = match transform {
                    WEnum::Value(value) => transform_from_wl(value),
                    WEnum::Unknown(_) => Transform::Normal,
                };
                let _ = state.model.set_buffer_transform(data.id, transform);
            }
            wl_surface::Request::SetBufferScale { scale } => {
                if scale > 0 {
                    let _ = state.model.set_buffer_scale(data.id, scale as u32);
                }
            }
            wl_surface::Request::Commit => {
                apply_commit(
                    state,
                    SurfaceItem {
                        id: data.id,
                        aux: data.aux.clone(),
                    },
                );
            }
            _ => {}
        }
    }

    fn destroyed(
        state: &mut Self,
        _client: BackendClientId,
        _resource: &wl_surface::WlSurface,
        data: &SurfaceUserData,
    ) {
        if let Ok(removed) = state.model.destroy_surface(data.id) {
            for window in removed {
                state.window_surfaces.remove(&window);
            }
        }
        state.sync_focus();
    }
}

fn transform_from_wl(transform: wl_output::Transform) -> Transform {
    match transform {
        wl_output::Transform::Normal => Transform::Normal,
        wl_output::Transform::_90 => Transform::Rotate90,
        wl_output::Transform::_180 => Transform::Rotate180,
        wl_output::Transform::_270 => Transform::Rotate270,
        wl_output::Transform::Flipped => Transform::Flipped,
        wl_output::Transform::Flipped90 => Transform::FlippedRotate90,
        wl_output::Transform::Flipped180 => Transform::FlippedRotate180,
        wl_output::Transform::Flipped270 => Transform::FlippedRotate270,
        _ => Transform::Normal,
    }
}

impl Dispatch<wl_callback::WlCallback, ()> for EndpointState {
    fn request(
        _state: &mut Self,
        _client: &Client,
        _resource: &wl_callback::WlCallback,
        _request: wl_callback::Request,
        _data: &(),
        _dhandle: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
    }
}

impl GlobalDispatch<wl_shm::WlShm, ()> for EndpointState {
    fn bind(
        _state: &mut Self,
        _handle: &DisplayHandle,
        _client: &Client,
        resource: New<wl_shm::WlShm>,
        _global_data: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        let shm = data_init.init(resource, ());
        shm.format(wl_shm::Format::Argb8888);
        shm.format(wl_shm::Format::Xrgb8888);
    }
}

impl Dispatch<wl_shm::WlShm, ()> for EndpointState {
    fn request(
        _state: &mut Self,
        _client: &Client,
        _resource: &wl_shm::WlShm,
        request: wl_shm::Request,
        _data: &(),
        _dhandle: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        if let wl_shm::Request::CreatePool { id, fd, size } = request {
            let bounded = size.clamp(0, MAX_SHM_POOL_BYTES);
            data_init.init(
                id,
                ShmPoolData {
                    size: Mutex::new(bounded),
                    fd: Arc::new(fd),
                },
            );
        }
    }
}

impl Dispatch<wl_shm_pool::WlShmPool, ShmPoolData> for EndpointState {
    fn request(
        _state: &mut Self,
        _client: &Client,
        _resource: &wl_shm_pool::WlShmPool,
        request: wl_shm_pool::Request,
        data: &ShmPoolData,
        _dhandle: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            wl_shm_pool::Request::CreateBuffer {
                id,
                offset,
                width,
                height,
                stride,
                format,
            } => {
                let pool_size = *data.size.lock().expect("pool lock");
                let format_value = match format {
                    WEnum::Value(value) => value as u32,
                    WEnum::Unknown(raw) => raw,
                };
                let valid_format =
                    format_value == FORMAT_ARGB8888 || format_value == FORMAT_XRGB8888;
                let valid_bounds = offset >= 0
                    && width > 0
                    && height > 0
                    && stride >= width.saturating_mul(4)
                    && i64::from(offset)
                        .saturating_add(i64::from(stride).saturating_mul(i64::from(height)))
                        <= i64::from(pool_size);
                if valid_format && valid_bounds && width <= 16384 && height <= 16384 {
                    data_init.init(
                        id,
                        BufferData {
                            pool: data.fd.clone(),
                            offset: offset as u32,
                            width: width as u32,
                            height: height as u32,
                            stride: stride as u32,
                            format: format_value,
                        },
                    );
                } else {
                    data_init.init(
                        id,
                        BufferData {
                            pool: data.fd.clone(),
                            offset: 0,
                            width: 0,
                            height: 0,
                            stride: 0,
                            format: 0,
                        },
                    );
                }
            }
            wl_shm_pool::Request::Resize { size } => {
                *data.size.lock().expect("pool lock") = size.clamp(0, MAX_SHM_POOL_BYTES);
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_buffer::WlBuffer, BufferData> for EndpointState {
    fn request(
        _state: &mut Self,
        _client: &Client,
        _resource: &wl_buffer::WlBuffer,
        _request: wl_buffer::Request,
        _data: &BufferData,
        _dhandle: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
    }
}

impl GlobalDispatch<wl_seat::WlSeat, ()> for EndpointState {
    fn bind(
        _state: &mut Self,
        _handle: &DisplayHandle,
        _client: &Client,
        resource: New<wl_seat::WlSeat>,
        _global_data: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        let seat = data_init.init(resource, ());
        seat.capabilities(wl_seat::Capability::Pointer | wl_seat::Capability::Keyboard);
        if seat.version() >= 2 {
            seat.name("luwe-seat".to_string());
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for EndpointState {
    fn request(
        state: &mut Self,
        client: &Client,
        _resource: &wl_seat::WlSeat,
        request: wl_seat::Request,
        _data: &(),
        _dhandle: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        let Some(core) = state.core_client(&client.id()) else {
            return;
        };
        match request {
            wl_seat::Request::GetPointer { id } => {
                let pointer = data_init.init::<wl_pointer::WlPointer, _>(id, ClientToken(core));
                if let Some(seat) = state.seats.get_mut(&core) {
                    seat.pointer = Some(pointer);
                }
            }
            wl_seat::Request::GetKeyboard { id } => {
                let keyboard = data_init.init::<wl_keyboard::WlKeyboard, _>(id, ClientToken(core));
                if let Some(seat) = state.seats.get_mut(&core) {
                    seat.keyboard = Some(keyboard);
                }
                state.sync_focus();
            }
            wl_seat::Request::GetTouch { id } => {
                data_init.init::<wl_touch::WlTouch, _>(id, ClientToken(core));
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ClientToken> for EndpointState {
    fn request(
        _state: &mut Self,
        _client: &Client,
        _resource: &wl_pointer::WlPointer,
        request: wl_pointer::Request,
        _data: &ClientToken,
        _dhandle: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            // Cursor surface handling belongs to the pointer/cursor stage.
            wl_pointer::Request::SetCursor { .. } | wl_pointer::Request::Release => {}
            _ => {}
        }
    }

    fn destroyed(
        state: &mut Self,
        _client: BackendClientId,
        _resource: &wl_pointer::WlPointer,
        data: &ClientToken,
    ) {
        if let Some(seat) = state.seats.get_mut(&data.0) {
            seat.pointer = None;
        }
        state.sync_focus();
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ClientToken> for EndpointState {
    fn request(
        _state: &mut Self,
        _client: &Client,
        _resource: &wl_keyboard::WlKeyboard,
        _request: wl_keyboard::Request,
        _data: &ClientToken,
        _dhandle: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
    }

    fn destroyed(
        state: &mut Self,
        _client: BackendClientId,
        _resource: &wl_keyboard::WlKeyboard,
        data: &ClientToken,
    ) {
        if let Some(seat) = state.seats.get_mut(&data.0) {
            seat.keyboard = None;
        }
        state.sync_focus();
    }
}

impl Dispatch<wl_touch::WlTouch, ClientToken> for EndpointState {
    fn request(
        _state: &mut Self,
        _client: &Client,
        _resource: &wl_touch::WlTouch,
        _request: wl_touch::Request,
        _data: &ClientToken,
        _dhandle: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
    }
}

impl GlobalDispatch<xdg_wm_base::XdgWmBase, ()> for EndpointState {
    fn bind(
        _state: &mut Self,
        _handle: &DisplayHandle,
        _client: &Client,
        resource: New<xdg_wm_base::XdgWmBase>,
        _global_data: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        data_init.init(resource, ());
    }
}

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for EndpointState {
    fn request(
        _state: &mut Self,
        _client: &Client,
        _resource: &xdg_wm_base::XdgWmBase,
        request: xdg_wm_base::Request,
        _data: &(),
        _dhandle: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            xdg_wm_base::Request::GetXdgSurface { id, surface } => {
                if let Some(handle) = surface_handle(&surface) {
                    data_init.init(
                        id,
                        XdgSurfaceData {
                            surface,
                            surface_id: handle.id,
                            configure_serial: Mutex::new(None),
                        },
                    );
                }
            }
            xdg_wm_base::Request::CreatePositioner { id } => {
                data_init.init::<xdg_positioner::XdgPositioner, ()>(id, ());
            }
            _ => {}
        }
    }
}

impl Dispatch<xdg_surface::XdgSurface, XdgSurfaceData> for EndpointState {
    fn request(
        state: &mut Self,
        _client: &Client,
        resource: &xdg_surface::XdgSurface,
        request: xdg_surface::Request,
        data: &XdgSurfaceData,
        _dhandle: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            xdg_surface::Request::GetToplevel { id } => {
                let Ok(window) = state.model.create_window(data.surface_id, None, None) else {
                    return;
                };
                let toplevel =
                    data_init.init::<xdg_toplevel::XdgToplevel, _>(id, WindowData { id: window });
                state.window_surfaces.insert(window, data.surface.clone());
                let (width, height) = DEFAULT_CONFIGURE_SIZE;
                let serial = state.next_serial();
                *data.configure_serial.lock().expect("configure serial") = Some(serial);
                toplevel.configure(width, height, Vec::new());
                resource.configure(serial);
            }
            xdg_surface::Request::GetPopup {
                id,
                parent,
                positioner: _positioner,
            } => {
                let parent_window = parent
                    .as_ref()
                    .and_then(|parent| parent.data::<XdgSurfaceData>())
                    .and_then(|parent| state.model.window_of_surface(parent.surface_id));
                let Ok(window) = state
                    .model
                    .create_window(data.surface_id, parent_window, None)
                else {
                    return;
                };
                let popup = data_init.init::<xdg_popup::XdgPopup, _>(id, WindowData { id: window });
                state.window_surfaces.insert(window, data.surface.clone());
                let (width, height) = DEFAULT_CONFIGURE_SIZE;
                let serial = state.next_serial();
                *data.configure_serial.lock().expect("configure serial") = Some(serial);
                popup.configure(0, 0, width, height);
                resource.configure(serial);
            }
            xdg_surface::Request::AckConfigure { serial } => {
                let expected = data
                    .configure_serial
                    .lock()
                    .expect("configure serial")
                    .take();
                if expected != Some(serial) {
                    resource.post_error(4u32, "invalid configure serial");
                    return;
                }
                if let Some(window) = state.model.window_of_surface(data.surface_id) {
                    let _ = state.model.ack_window_configure(window);
                }
            }
            _ => {}
        }
    }

    fn destroyed(
        state: &mut Self,
        _client: BackendClientId,
        _resource: &xdg_surface::XdgSurface,
        data: &XdgSurfaceData,
    ) {
        if let Some(window) = state.model.window_of_surface(data.surface_id) {
            if let Ok(removed) = state.model.destroy_window(window) {
                for window in removed {
                    state.window_surfaces.remove(&window);
                }
            }
        }
        state.sync_focus();
    }
}

impl Dispatch<xdg_toplevel::XdgToplevel, WindowData> for EndpointState {
    fn request(
        state: &mut Self,
        _client: &Client,
        _resource: &xdg_toplevel::XdgToplevel,
        request: xdg_toplevel::Request,
        data: &WindowData,
        _dhandle: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            xdg_toplevel::Request::SetAppId { app_id } => {
                let _ = state.model.set_window_app_id(data.id, Some(app_id));
            }
            xdg_toplevel::Request::SetTitle { title } => {
                let _ = state.model.set_window_title(data.id, Some(title));
            }
            xdg_toplevel::Request::SetParent { parent } => {
                let parent = parent
                    .as_ref()
                    .and_then(|parent| parent.data::<WindowData>())
                    .map(|parent| parent.id);
                let _ = state.model.set_window_parent(data.id, parent);
            }
            _ => {}
        }
    }

    fn destroyed(
        state: &mut Self,
        _client: BackendClientId,
        _resource: &xdg_toplevel::XdgToplevel,
        data: &WindowData,
    ) {
        if let Ok(removed) = state.model.destroy_window(data.id) {
            for window in removed {
                state.window_surfaces.remove(&window);
            }
        }
        state.sync_focus();
    }
}

impl Dispatch<xdg_popup::XdgPopup, WindowData> for EndpointState {
    fn request(
        _state: &mut Self,
        _client: &Client,
        _resource: &xdg_popup::XdgPopup,
        _request: xdg_popup::Request,
        _data: &WindowData,
        _dhandle: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
    }

    fn destroyed(
        state: &mut Self,
        _client: BackendClientId,
        _resource: &xdg_popup::XdgPopup,
        data: &WindowData,
    ) {
        if let Ok(removed) = state.model.destroy_window(data.id) {
            for window in removed {
                state.window_surfaces.remove(&window);
            }
        }
        state.sync_focus();
    }
}

impl Dispatch<xdg_positioner::XdgPositioner, ()> for EndpointState {
    fn request(
        _state: &mut Self,
        _client: &Client,
        _resource: &xdg_positioner::XdgPositioner,
        _request: xdg_positioner::Request,
        _data: &(),
        _dhandle: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
    }
}
