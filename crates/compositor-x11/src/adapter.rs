//! X11 source adapter: one private X socket, one libxserver instance and one
//! XWM connection projected into the domain's single window model.
//!
//! The adapter owns no second window tree. Geometry, stacking, hide/destroy
//! and policy requests arrive through the ABI event stream and are applied to
//! `SessionModel`; X11 properties and close intentions come from the XWM
//! connection because the ABI record does not carry them. Pixels are read from
//! the X window only until the render backend stage consumes buffer leases.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs;
use std::io;
use std::os::fd::AsFd;
use std::os::unix::fs::MetadataExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use compositor_core::peer::verify_peer;
use compositor_core::{
    ClientId, FrameSources, Point, Rect, SessionModel, SourceImage, SourcePixels, SurfaceId,
    WindowId,
};
use nix::sys::socket::getsockopt;
use serde::Serialize;
use thiserror::Error;

use crate::backend::{
    BackendEvent, InjectInput, WindowResolution, X11Error, XServerBackend, DECISION_ACCEPT,
    DECISION_REJECT, INJECT_AGAIN, INJECT_BUSY, INJECT_LIMIT, INJECT_OK, REQUEST_KIND_ACTIVATE,
    REQUEST_KIND_CONFIGURE, REQUEST_KIND_EWMH_STATE, REQUEST_KIND_MAP, ROLE_APPLICATION, ROLE_XWM,
    STATUS_V2_OK,
};
use crate::capabilities::{SourceProfile, WindowProperties};
use crate::xauthority::{fresh_cookie, write_authority};
use crate::xwm::XwmClient;

pub const DEFAULT_ROOT_WIDTH: u32 = 1920;
pub const DEFAULT_ROOT_HEIGHT: u32 = 1080;
const SOCKET_MODE: u32 = 0o600;

#[derive(Debug, Error)]
pub enum AdapterError {
    #[error("libxserver backend: {0}")]
    Backend(#[from] X11Error),
    #[error("x11 configuration: {0}")]
    Configuration(String),
    #[error("x11 socket I/O: {0}")]
    Io(#[from] io::Error),
    #[error("x11 authority: {0}")]
    Authority(#[from] crate::xauthority::XAuthorityError),
    #[error("x11 window manager connection: {0}")]
    Xwm(#[from] crate::xwm::XwmError),
}

/// Everything the adapter needs from the trusted session supervisor.
#[derive(Clone, Debug)]
pub struct X11Config {
    pub display: u32,
    pub socket_dir: PathBuf,
    pub authority_path: PathBuf,
    pub login_generation: u64,
    pub endpoint_generation: u64,
    pub login_session: String,
    pub session_uid: u32,
    pub proc_root: PathBuf,
    pub root_width: u32,
    pub root_height: u32,
    pub max_queued_input: u32,
}

impl X11Config {
    pub fn socket_path(&self) -> PathBuf {
        self.socket_dir.join(format!("X{}", self.display))
    }

    pub fn display_name(&self) -> String {
        format!(":{}", self.display)
    }
}

/// Facts the XWM connection reads for one XID.
pub trait WindowFacts {
    fn properties(&mut self, backend: &mut dyn XServerBackend, xid: u32) -> WindowProperties;
    fn request_close(
        &mut self,
        backend: &mut dyn XServerBackend,
        xid: u32,
        declarations: bool,
    ) -> bool;
    fn focus(&mut self, backend: &mut dyn XServerBackend, target: Option<(u32, u64)>);
    fn capture(
        &mut self,
        backend: &mut dyn XServerBackend,
        xid: u32,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
    ) -> Option<Vec<u8>>;
    fn send_button_release(
        &mut self,
        backend: &mut dyn XServerBackend,
        xid: u32,
        button: u32,
        root: Point,
        local: Point,
    );
    fn send_key_release(
        &mut self,
        backend: &mut dyn XServerBackend,
        xid: u32,
        keycode: u32,
        point: Point,
    );
}

impl WindowFacts for XwmClient {
    fn properties(&mut self, backend: &mut dyn XServerBackend, xid: u32) -> WindowProperties {
        XwmClient::properties(self, backend, xid)
    }

    fn request_close(
        &mut self,
        backend: &mut dyn XServerBackend,
        xid: u32,
        declarations: bool,
    ) -> bool {
        XwmClient::request_close(self, backend, xid, declarations)
    }

    fn focus(&mut self, backend: &mut dyn XServerBackend, target: Option<(u32, u64)>) {
        self.set_input_focus(backend, target);
    }

    fn capture(
        &mut self,
        backend: &mut dyn XServerBackend,
        xid: u32,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
    ) -> Option<Vec<u8>> {
        XwmClient::capture(self, backend, xid, x, y, width, height)
    }
    fn send_button_release(
        &mut self,
        backend: &mut dyn XServerBackend,
        xid: u32,
        button: u32,
        root: Point,
        local: Point,
    ) {
        self.send_button_release(backend, xid, button, root, local);
    }

    fn send_key_release(
        &mut self,
        backend: &mut dyn XServerBackend,
        xid: u32,
        keycode: u32,
        point: Point,
    ) {
        self.send_key_release(backend, xid, keycode, point);
    }
}

/// Readiness facts published to the session supervisor.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct X11Ready {
    pub display: String,
    pub socket: String,
    pub xauthority: String,
    pub source_profile: SourceProfile,
}

struct X11Window {
    window: WindowId,
    surface: SurfaceId,
    generation: u64,
    properties: WindowProperties,
    stacking: u32,
}

/// Captured pixels and the window-local region they actually cover.
struct X11Image {
    image: Arc<SourceImage>,
    valid: Rect,
    geometry: Rect,
}
/// A button whose press reached the X seat. A press still waiting in
/// `pending_input` is not `delivered` and can be cancelled without a client
/// seeing an unpaired release.
#[derive(Clone, Copy)]
struct HeldButton {
    xid: u32,
    generation: u64,
    window: WindowId,
    point: Point,
    local: Point,
    delivered: bool,
}

#[derive(Clone, Copy)]
struct HeldKey {
    xid: u32,
    generation: u64,
    window: WindowId,
    delivered: bool,
    point: Point,
}

/// What the queued record was decided against. Replaying it is only valid
/// while that domain decision still matches; otherwise the record is dropped
/// and the model is re-synchronised to the current stack.
#[derive(Clone, Copy)]
enum PendingTarget {
    Pointer(Option<WindowId>),
    Key(Option<WindowId>),
    Unconditional,
}

#[derive(Clone, Copy)]
struct PendingInput {
    input: InjectInput,
    target: PendingTarget,
}

/// The per-login X11 source endpoint.
pub struct X11Adapter {
    config: X11Config,
    backend: Box<dyn XServerBackend>,
    facts: Box<dyn WindowFacts>,
    listener: UnixListener,
    socket_device: u64,
    socket_inode: u64,
    authority_device: Option<u64>,
    authority_inode: Option<u64>,
    client: ClientId,
    profile: SourceProfile,
    windows: BTreeMap<u32, X11Window>,
    images: HashMap<SurfaceId, X11Image>,
    pending_input: VecDeque<PendingInput>,
    pending_closes: VecDeque<(u32, u64)>,
    x_pressed_buttons: BTreeMap<u32, HeldButton>,
    x_pressed_keys: BTreeMap<u32, HeldKey>,
    last_pointer: Point,
    last_x11_pointer: Option<WindowId>,
    last_focus: Option<(u32, u64)>,
    closed: bool,
}

impl X11Adapter {
    /// Start the real adapter, loading `libxserver.so` from the loader path.
    pub fn start(config: X11Config, model: &mut SessionModel) -> Result<Self, AdapterError> {
        let cookie = fresh_cookie()?;
        let backend = Box::new(crate::backend::LibxServer::load(
            &cookie,
            config.root_width,
            config.root_height,
            config.max_queued_input,
        )?);
        Self::finish(config, model, cookie, backend, None)
    }

    /// Test seam: load the shared object from an explicit path.
    #[doc(hidden)]
    pub fn start_with_library_path(
        config: X11Config,
        model: &mut SessionModel,
        library: &Path,
    ) -> Result<Self, AdapterError> {
        let cookie = fresh_cookie()?;
        let backend = Box::new(crate::backend::LibxServer::load_path(
            library,
            &cookie,
            config.root_width,
            config.root_height,
            config.max_queued_input,
        )?);
        Self::finish(config, model, cookie, backend, None)
    }

    /// Test seam: inject a backend and its fact reader.
    #[doc(hidden)]
    pub fn start_with_components(
        config: X11Config,
        model: &mut SessionModel,
        backend: Box<dyn XServerBackend>,
        facts: Box<dyn WindowFacts>,
    ) -> Result<Self, AdapterError> {
        let cookie = fresh_cookie()?;
        Self::finish(config, model, cookie, backend, Some(facts))
    }

    fn finish(
        config: X11Config,
        model: &mut SessionModel,
        cookie: Vec<u8>,
        mut backend: Box<dyn XServerBackend>,
        supplied_facts: Option<Box<dyn WindowFacts>>,
    ) -> Result<Self, AdapterError> {
        if config.display > 65535 {
            return Err(AdapterError::Configuration(
                "X display number is outside 0..=65535".to_string(),
            ));
        }
        let facts: Box<dyn WindowFacts> = match supplied_facts {
            Some(facts) => facts,
            None => {
                let (host, library_end) = UnixStream::pair()?;
                backend
                    .adopt_stream(library_end, ROLE_XWM)
                    .map_err(AdapterError::Backend)?;
                Box::new(XwmClient::connect(host, backend.as_mut())?)
            }
        };

        let socket_path = config.socket_path();
        let listener = UnixListener::bind(&socket_path)?;
        listener.set_nonblocking(true)?;
        fs::set_permissions(&socket_path, fs::Permissions::from_mode(SOCKET_MODE))?;
        let metadata = fs::metadata(&socket_path)?;

        if let Err(error) = write_authority(&config.authority_path, config.display, &cookie) {
            let _ = fs::remove_file(&socket_path);
            return Err(AdapterError::Authority(error));
        }
        let authority_device = fs::metadata(&config.authority_path)
            .ok()
            .map(|metadata| metadata.dev());
        let authority_inode = fs::metadata(&config.authority_path)
            .ok()
            .map(|metadata| metadata.ino());
        let client = model.begin_client(config.login_generation, config.session_uid);
        let _ = backend.inject(InjectInput::Activate { x: 0, y: 0 });
        let _ = backend.dispatch(64);
        Ok(X11Adapter {
            config,
            backend,
            facts,
            listener,
            socket_device: metadata.dev(),
            socket_inode: metadata.ino(),
            authority_device,
            authority_inode,
            client,
            profile: SourceProfile::current(),
            windows: BTreeMap::new(),
            images: HashMap::new(),
            pending_input: VecDeque::new(),
            pending_closes: VecDeque::new(),
            x_pressed_buttons: BTreeMap::new(),
            x_pressed_keys: BTreeMap::new(),
            last_pointer: Point::new(0, 0),
            last_x11_pointer: None,
            last_focus: None,
            closed: false,
        })
    }

    pub fn config(&self) -> &X11Config {
        &self.config
    }

    pub fn ready(&self) -> X11Ready {
        X11Ready {
            display: self.config.display_name(),
            socket: self.config.socket_path().to_string_lossy().into_owned(),
            xauthority: self.config.authority_path.to_string_lossy().into_owned(),
            source_profile: self.profile.clone(),
        }
    }

    pub fn source_profile(&self) -> &SourceProfile {
        &self.profile
    }

    pub fn client(&self) -> ClientId {
        self.client
    }

    pub fn listener_fd(&self) -> std::os::fd::BorrowedFd<'_> {
        self.listener.as_fd()
    }

    /// Accept admitted X11 clients, drain ABI events and refresh source pixels.
    ///
    /// Every dispatch that requests, resolves or replies can advance the X
    /// server, so the three phases are separated and settled to a point where
    /// the model has consumed every event the current state produced. Input
    /// routing relies on this: the domain stack then matches the live X tree
    /// libxserver hit-tests when the next event is injected.
    /// Test seam: attempt one input flush without dispatching the seat queue,
    /// so a libxserver test can observe an `INJECT_LIMIT` boundary.
    #[doc(hidden)]
    pub fn flush_input_for_test(&mut self, model: &mut SessionModel) -> bool {
        self.flush_pending_input(model)
    }

    pub fn poll(&mut self, model: &mut SessionModel) -> Result<(), AdapterError> {
        if self.closed {
            return Ok(());
        }
        self.accept_pending();
        self.settle(model)?;
        self.sync_focus(model);
        self.refresh_sources(model);
        self.settle(model)?;
        self.flush_pending_input(model);
        self.invalidate_stale_sources(model);
        Ok(())
    }

    /// Drop captures whose model geometry moved during the final settle, so a
    /// submitted frame can never pair current window facts with pixels from an
    /// older geometry.
    fn invalidate_stale_sources(&mut self, model: &SessionModel) {
        let stale: Vec<SurfaceId> = self
            .images
            .iter()
            .filter_map(|(surface, image)| {
                let record = self
                    .windows
                    .values()
                    .find(|record| record.surface == *surface)?;
                let current = model.window(record.window)?;
                if current.mapped && current.geometry == image.geometry {
                    return None;
                }
                Some(*surface)
            })
            .collect();
        for surface in stale {
            self.images.remove(&surface);
        }
    }

    fn settle(&mut self, model: &mut SessionModel) -> Result<(), AdapterError> {
        // Bounded work slices: a peer that keeps producing requests cannot
        // starve the caller, and the next poll picks up the remainder.
        for _ in 0..16 {
            let _ = self.backend.dispatch(256);
            let mut progressed = false;
            loop {
                match self.backend.next_event() {
                    Ok(Some(event)) => {
                        self.apply_event(model, event);
                        progressed = true;
                    }
                    Ok(None) => break,
                    Err(X11Error::EventLimit) => break,
                    Err(error) => return Err(AdapterError::Backend(error)),
                }
            }
            if !self.pending_closes.is_empty() {
                self.process_pending_closes(model);
                progressed = true;
            }
            if !progressed {
                break;
            }
        }
        Ok(())
    }

    /// Inject queued transitions in order. A record decided against a domain
    /// target that no longer matches is dropped instead of being replayed at
    /// the same raw coordinates against a new stack.
    fn flush_pending_input(&mut self, model: &mut SessionModel) -> bool {
        let mut progressed = false;
        while let Some(pending) = self.pending_input.front().copied() {
            if !self.pending_matches(model, pending) {
                self.drop_pending(model, pending);
                self.pending_input.pop_front();
                progressed = true;
                continue;
            }
            match self.backend.inject(pending.input) {
                INJECT_OK => {
                    self.pending_input.pop_front();
                    self.mark_delivered(pending.input);
                    self.finish_release(pending.input);
                    progressed = true;
                }
                INJECT_AGAIN | INJECT_LIMIT | INJECT_BUSY => break,
                _ => {
                    self.drop_pending(model, pending);
                    self.pending_input.pop_front();
                    progressed = true;
                }
            }
        }
        progressed
    }

    fn pending_matches(&self, model: &SessionModel, pending: PendingInput) -> bool {
        match pending.target {
            PendingTarget::Pointer(target) => {
                let Some(point) = input_point(pending.input) else {
                    return true;
                };
                let current = model
                    .hit_test(point)
                    .filter(|window| self.is_x11_window(*window));
                current == target
            }
            PendingTarget::Key(target) => {
                model
                    .keyboard_focus()
                    .filter(|window| self.is_x11_window(*window))
                    == target
            }
            PendingTarget::Unconditional => true,
        }
    }

    fn drop_pending(&mut self, model: &mut SessionModel, pending: PendingInput) {
        let pointer_target = match pending.target {
            PendingTarget::Pointer(target) => Some(target),
            _ => None,
        };
        match pending.input {
            InjectInput::Motion { x, y } => {
                if pointer_target.is_some_and(|target| model.pointer_focus() == target) {
                    let _ = model.pointer_motion(Point::new(x, y));
                }
            }
            InjectInput::Button {
                button,
                pressed: false,
                ..
            } => {
                if let Some(held) = self.x_pressed_buttons.remove(&button) {
                    if held.delivered {
                        self.cancel_button(held, button);
                    }
                }
            }
            InjectInput::Button {
                button,
                pressed: true,
                ..
            } => {
                self.x_pressed_buttons.remove(&button);
                let stale = pointer_target.is_some_and(|target| model.pointer_focus() == target);
                if stale {
                    let point = input_point(pending.input).unwrap_or(self.last_pointer);
                    let hit = model.pointer_motion(point);
                    let _ = model.set_keyboard_focus(hit);
                } else if let Some(window) = model.pointer_focus() {
                    let _ = model.set_keyboard_focus(Some(window));
                }
            }
            InjectInput::Key {
                keycode,
                pressed: false,
                ..
            } => {
                if let Some(held) = self.x_pressed_keys.remove(&keycode) {
                    if held.delivered {
                        self.cancel_key(held, keycode);
                    }
                }
            }
            InjectInput::Key {
                keycode,
                pressed: true,
                ..
            } => {
                self.x_pressed_keys.remove(&keycode);
            }
            InjectInput::Activate { .. } => {}
        }
    }

    fn finish_release(&mut self, input: InjectInput) {
        match input {
            InjectInput::Button {
                button,
                pressed: false,
                ..
            } => {
                self.x_pressed_buttons.remove(&button);
            }
            InjectInput::Key {
                keycode,
                pressed: false,
                ..
            } => {
                self.x_pressed_keys.remove(&keycode);
            }
            _ => {}
        }
    }

    fn mark_delivered(&mut self, input: InjectInput) {
        match input {
            InjectInput::Button {
                button,
                pressed: true,
                ..
            } => {
                if let Some(held) = self.x_pressed_buttons.get_mut(&button) {
                    held.delivered = true;
                }
            }
            InjectInput::Key {
                keycode,
                pressed: true,
                ..
            } => {
                if let Some(held) = self.x_pressed_keys.get_mut(&keycode) {
                    held.delivered = true;
                }
            }
            _ => {}
        }
    }

    fn drain_events(&mut self, model: &mut SessionModel) {
        loop {
            match self.backend.next_event() {
                Ok(Some(event)) => self.apply_event(model, event),
                Ok(None) | Err(X11Error::EventLimit) => break,
                Err(_) => break,
            }
        }
    }

    /// Send queued closes only after the model has consumed every event from
    /// the dispatch that produced them. Events are drained again after each
    /// send because that send advances the server: a later close must resolve
    /// against the XID's generation at its own send, not the batch entry.
    fn process_pending_closes(&mut self, model: &mut SessionModel) {
        while let Some((xid, generation)) = self.pending_closes.pop_front() {
            self.drain_events(model);
            let declarations = self
                .windows
                .get(&xid)
                .filter(|record| record.generation == generation)
                .map(|record| record.properties.declares_delete_window);
            let Some(declarations) = declarations else {
                continue;
            };
            let _ = self
                .facts
                .request_close(self.backend.as_mut(), xid, declarations);
            self.drain_events(model);
        }
    }

    fn accept_pending(&mut self) {
        loop {
            match self.listener.accept() {
                Ok((stream, _address)) => {
                    if !self.admit(&stream) {
                        drop(stream);
                        continue;
                    }
                    let _ = self.backend.adopt_stream(stream, ROLE_APPLICATION);
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return,
                Err(_) => return,
            }
        }
    }

    fn admit(&self, stream: &UnixStream) -> bool {
        let Ok(credentials) = getsockopt(stream, nix::sys::socket::sockopt::PeerCredentials) else {
            return false;
        };
        if credentials.uid() != self.config.session_uid {
            return false;
        }
        verify_peer(
            credentials.pid(),
            credentials.uid(),
            self.config.login_generation,
            self.config.endpoint_generation,
            &self.config.login_session,
            &self.config.proc_root,
        )
        .is_ok()
    }

    fn apply_event(&mut self, model: &mut SessionModel, event: BackendEvent) {
        match event {
            BackendEvent::WindowRequest {
                request_kind,
                requested_state,
                state_mask,
                instance_generation,
                request_id,
                window_generation,
                xid,
                x,
                y,
                width,
                height,
                ..
            } => {
                let current = self
                    .windows
                    .get(&xid)
                    .filter(|record| record.generation == window_generation)
                    .map(|record| record.window);
                let geometry_requested = width > 0 && height > 0;
                let (decision, state, resolution_mask, focus) = match request_kind {
                    REQUEST_KIND_MAP | REQUEST_KIND_CONFIGURE => {
                        (decide(geometry_requested), 0, 0, 0)
                    }
                    REQUEST_KIND_EWMH_STATE => (
                        decide(ewmh_request_supported(requested_state, state_mask)),
                        0,
                        0,
                        0,
                    ),
                    REQUEST_KIND_ACTIVATE => (decide(current.is_some()), 0, 0, 1),
                    _ => (DECISION_REJECT, 0, 0, 0),
                };
                let resolution = WindowResolution {
                    decision,
                    state_mask: resolution_mask,
                    instance_generation,
                    request_id,
                    window_generation,
                    xid,
                    x,
                    y,
                    width,
                    height,
                    state,
                    focus,
                };
                // The model only changes after libxserver committed the
                // decision; a stale or rejected request has no side effect.
                if self.backend.resolve_window(&resolution) != STATUS_V2_OK
                    || decision != DECISION_ACCEPT
                {
                    return;
                }
                match request_kind {
                    REQUEST_KIND_CONFIGURE => {
                        if let Some(window) = current {
                            let _ = model.configure_window(
                                window,
                                Rect::new(x, y, width as i32, height as i32),
                            );
                        }
                    }
                    REQUEST_KIND_ACTIVATE => {
                        if let Some(window) = current {
                            let _ = model.set_keyboard_focus(Some(window));
                        }
                    }
                    _ => {}
                }
            }
            BackendEvent::WindowCloseRequest {
                xid,
                window_generation,
                ..
            } => {
                if self
                    .windows
                    .get(&xid)
                    .is_some_and(|record| record.generation == window_generation)
                {
                    // Deferred until the whole ABI batch is consumed; a
                    // replacement window with this XID makes it stale.
                    self.pending_closes.push_back((xid, window_generation));
                }
            }
            BackendEvent::SurfaceUpsert {
                xid,
                window_generation,
                x,
                y,
                width,
                height,
                stacking,
                ..
            } => self.upsert_surface(model, xid, window_generation, x, y, width, height, stacking),
            BackendEvent::SurfaceHide {
                xid,
                window_generation,
                ..
            } => {
                if self
                    .windows
                    .get(&xid)
                    .is_some_and(|record| record.generation == window_generation)
                {
                    if let Some(record) = self.windows.get(&xid) {
                        let _ = model.unmap_window(record.window);
                        self.images.remove(&record.surface);
                    }
                }
            }
            BackendEvent::SurfaceDestroy {
                xid,
                window_generation,
                ..
            } => self.destroy_surface(model, xid, window_generation),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn upsert_surface(
        &mut self,
        model: &mut SessionModel,
        xid: u32,
        generation: u64,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
        stacking: u32,
    ) {
        if let Some(record) = self.windows.get(&xid) {
            if record.generation != generation {
                self.destroy_surface(model, xid, record.generation);
            }
        }
        let geometry = Rect::new(x, y, width as i32, height as i32);
        if let Some(record) = self.windows.get_mut(&xid) {
            record.stacking = stacking;
            let _ = model.configure_window(record.window, geometry);
            if width > 0 && height > 0 {
                let _ = model.map_window(record.window, geometry);
            }
        } else {
            let Ok(surface) = model.create_surface(self.client) else {
                return;
            };
            // ICCCM transient-for only orders a dialog above its parent; the
            // two X windows remain independent root children, so it must not
            // become model parentage whose destroy cascades.
            let Ok(window) = model.create_window(surface, None, None) else {
                let _ = model.destroy_surface(surface);
                return;
            };
            let properties = self.facts.properties(self.backend.as_mut(), xid);
            let _ = model.set_window_title(window, properties.title.clone());
            let _ = model.set_window_wm_class(window, properties.wm_class.clone());
            self.windows.insert(
                xid,
                X11Window {
                    window,
                    surface,
                    generation,
                    properties,
                    stacking,
                },
            );
            if width > 0 && height > 0 {
                let _ = model.map_window(window, geometry);
            }
        }
        self.sync_x_stacking(model);
    }

    /// Put the X siblings' current stacking order into the domain stack, so
    /// rendering, hit testing and the X input target read one decision.
    pub fn sync_x_stacking(&self, model: &mut SessionModel) {
        let mut order: Vec<(u32, WindowId)> = self
            .windows
            .values()
            .filter(|record| {
                model
                    .window(record.window)
                    .is_some_and(|window| window.mapped)
            })
            .map(|record| (record.stacking, record.window))
            .collect();
        if order.len() < 2 {
            return;
        }
        order.sort_by_key(|(stacking, window)| (*stacking, *window));
        let windows: Vec<WindowId> = order.into_iter().map(|(_, window)| window).collect();
        let _ = model.reorder_windows(&windows);
    }

    fn destroy_surface(&mut self, model: &mut SessionModel, xid: u32, generation: u64) {
        let Some(record) = self.windows.get(&xid) else {
            return;
        };
        if record.generation != generation {
            return;
        }
        let record = self.windows.remove(&xid).expect("record exists");
        let _ = model.destroy_surface(record.surface);
        self.images.remove(&record.surface);
        if self.last_x11_pointer == Some(record.window) {
            self.last_x11_pointer = None;
        }
    }

    fn refresh_sources(&mut self, model: &mut SessionModel) {
        let mut facts_updates = Vec::new();
        let xids: Vec<u32> = self.windows.keys().copied().collect();
        for xid in xids {
            let (window, surface, previous) = match self.windows.get(&xid) {
                Some(record) => (record.window, record.surface, record.properties.clone()),
                None => continue,
            };
            let properties = self.facts.properties(self.backend.as_mut(), xid);
            if properties != previous {
                facts_updates.push((xid, window, properties.clone()));
            }
            let Some(snapshot) = model.window(window) else {
                self.images.remove(&surface);
                continue;
            };
            if !snapshot.mapped || snapshot.geometry.width <= 0 || snapshot.geometry.height <= 0 {
                continue;
            }
            let geometry = snapshot.geometry;
            let width = geometry.width as u32;
            let height = geometry.height as u32;
            let Some(visible) =
                visible_region(geometry, self.config.root_width, self.config.root_height)
            else {
                // Nothing of this window is inside the X root, so no output
                // may keep showing an older capture of it.
                self.images.remove(&surface);
                continue;
            };
            let Some(pixels) = self.capture_window(xid, geometry, visible) else {
                // A failed capture must not leave an older image current for
                // the next composition.
                self.images.remove(&surface);
                continue;
            };
            let valid = Rect::new(
                visible.x - geometry.x,
                visible.y - geometry.y,
                visible.width,
                visible.height,
            );
            if self.images.get(&surface).is_some_and(|captured| {
                captured.image.width == width
                    && captured.image.height == height
                    && captured.image.stride == width * 4
                    && captured.valid == valid
                    && captured.geometry == geometry
                    && captured.image.pixels.as_ref() == pixels.as_slice()
            }) {
                continue;
            }
            let Ok(revision) = model.bump_surface_revision(surface) else {
                self.images.remove(&surface);
                continue;
            };
            self.images.insert(
                surface,
                X11Image {
                    image: Arc::new(SourceImage {
                        revision,
                        width,
                        height,
                        stride: width * 4,
                        format: crate::SOURCE_FORMAT_XRGB8888,
                        pixels: pixels.into(),
                    }),
                    valid,
                    geometry,
                },
            );
        }
        for (xid, window, properties) in facts_updates {
            if let Some(record) = self.windows.get_mut(&xid) {
                record.properties = properties.clone();
            }
            let _ = model.set_window_title(window, properties.title);
            let _ = model.set_window_wm_class(window, properties.wm_class);
        }
    }

    /// Capture the visible part of a window into a full-window image. Pixels
    /// outside the X root are never blitted, so they stay zero; the visible
    /// part is the only region the server will return for a window at the edge.
    fn capture_window(&mut self, xid: u32, geometry: Rect, visible: Rect) -> Option<Vec<u8>> {
        let width = geometry.width as u32;
        let height = geometry.height as u32;
        let total = (width as usize)
            .checked_mul(height as usize)?
            .checked_mul(4)?;
        if total > crate::backend::CAPTURE_BUDGET {
            return None;
        }
        let offset_x = visible.x - geometry.x;
        let offset_y = visible.y - geometry.y;
        let block = self.facts.capture(
            self.backend.as_mut(),
            xid,
            offset_x,
            offset_y,
            visible.width as u32,
            visible.height as u32,
        )?;
        let block_stride = visible.width as usize * 4;
        if block.len() < block_stride * visible.height as usize {
            return None;
        }
        if visible.x == geometry.x
            && visible.y == geometry.y
            && visible.width == geometry.width
            && visible.height == geometry.height
        {
            return Some(block);
        }
        let stride = width as usize * 4;
        let mut pixels = vec![0u8; total];
        for row in 0..visible.height as usize {
            let target = (offset_y as usize + row) * stride + offset_x as usize * 4;
            let source = row * block_stride;
            pixels[target..target + block_stride]
                .copy_from_slice(&block[source..source + block_stride]);
        }
        Some(pixels)
    }

    pub fn source(&self, surface: SurfaceId, revision: u64) -> Option<SourcePixels<'_>> {
        let captured = self.images.get(&surface)?;
        if captured.image.revision != revision {
            return None;
        }
        Some(SourcePixels {
            width: captured.image.width,
            height: captured.image.height,
            stride: captured.image.stride,
            format: captured.image.format,
            valid: captured.valid,
            bytes: &captured.image.pixels,
        })
    }

    fn is_x11_window(&self, window: WindowId) -> bool {
        self.windows.values().any(|record| record.window == window)
    }

    fn xid_for(&self, window: WindowId) -> Option<(u32, u64)> {
        self.windows.iter().find_map(|(xid, record)| {
            (record.window == window).then_some((*xid, record.generation))
        })
    }

    pub fn pointer_motion(&mut self, model: &SessionModel, hit: Option<WindowId>, point: Point) {
        self.last_pointer = point;
        if let Some(window) = hit.filter(|window| self.is_x11_window(*window)) {
            self.queue_input(
                InjectInput::Motion {
                    x: point.x,
                    y: point.y,
                },
                PendingTarget::Pointer(Some(window)),
            );
            self.last_x11_pointer = Some(window);
        } else if self.last_x11_pointer.take().is_some() {
            self.queue_input(
                InjectInput::Motion { x: -1, y: -1 },
                PendingTarget::Unconditional,
            );
        }
        self.sync_focus(model);
    }

    /// `button` is already an X11 button number; `None` means the seat event
    /// carries no X11 equivalent. A release is always sent to the window that
    /// received the delivered press: a synthetic core release plus a neutral
    /// seat release clears the server state without steering it to a later
    /// stack or a different source.
    pub fn pointer_button(
        &mut self,
        model: &SessionModel,
        hit: Option<WindowId>,
        button: Option<u32>,
        pressed: bool,
    ) {
        let point = self.last_pointer;
        let Some(button) = button.filter(|button| (1..=255).contains(button)) else {
            self.sync_focus(model);
            return;
        };
        if pressed {
            let Some(window) = hit.filter(|window| self.is_x11_window(*window)) else {
                self.sync_focus(model);
                return;
            };
            let Some((xid, generation)) = self.xid_for(window) else {
                self.sync_focus(model);
                return;
            };
            let local = model
                .window(window)
                .map(|window| Point::new(point.x - window.geometry.x, point.y - window.geometry.y))
                .unwrap_or(point);
            self.x_pressed_buttons.insert(
                button,
                HeldButton {
                    xid,
                    generation,
                    window,
                    point,
                    local,
                    delivered: false,
                },
            );
            self.queue_input(
                InjectInput::Motion {
                    x: point.x,
                    y: point.y,
                },
                PendingTarget::Pointer(Some(window)),
            );
            self.queue_input(
                InjectInput::Button {
                    x: point.x,
                    y: point.y,
                    button,
                    pressed: true,
                },
                PendingTarget::Pointer(Some(window)),
            );
            self.last_x11_pointer = Some(window);
        } else if let Some(held) = self.x_pressed_buttons.get(&button).copied() {
            let current = hit.filter(|window| self.is_x11_window(*window));
            if held.delivered && current != Some(held.window) {
                self.x_pressed_buttons.remove(&button);
                self.cancel_button(held, button);
            } else {
                self.queue_input(
                    InjectInput::Button {
                        x: held.point.x,
                        y: held.point.y,
                        button,
                        pressed: false,
                    },
                    PendingTarget::Pointer(Some(held.window)),
                );
            }
        }
        self.last_x11_pointer = hit.filter(|window| self.is_x11_window(*window));
        self.sync_focus(model);
    }

    pub fn key(&mut self, model: &SessionModel, keycode: u32, pressed: bool) {
        let focus = model
            .keyboard_focus()
            .filter(|window| self.is_x11_window(*window));
        let point = self.last_pointer;
        if pressed {
            let Some(window) = focus else {
                return;
            };
            let Some((xid, generation)) = self.xid_for(window) else {
                return;
            };
            self.x_pressed_keys.insert(
                keycode,
                HeldKey {
                    xid,
                    generation,
                    window,
                    delivered: false,
                    point,
                },
            );
            self.queue_input(
                InjectInput::Key {
                    x: point.x,
                    y: point.y,
                    keycode,
                    pressed: true,
                },
                PendingTarget::Key(Some(window)),
            );
        } else if let Some(held) = self.x_pressed_keys.get(&keycode).copied() {
            if held.delivered && focus != Some(held.window) {
                self.x_pressed_keys.remove(&keycode);
                self.cancel_key(held, keycode);
            } else {
                self.queue_input(
                    InjectInput::Key {
                        x: held.point.x,
                        y: held.point.y,
                        keycode,
                        pressed: false,
                    },
                    PendingTarget::Key(Some(held.window)),
                );
            }
        }
    }

    fn queue_input(&mut self, input: InjectInput, target: PendingTarget) {
        self.pending_input.push_back(PendingInput { input, target });
    }

    fn cancel_button(&mut self, held: HeldButton, button: u32) {
        if self
            .windows
            .get(&held.xid)
            .is_some_and(|record| record.generation == held.generation)
        {
            self.facts.send_button_release(
                self.backend.as_mut(),
                held.xid,
                button,
                held.point,
                held.local,
            );
            return;
        }
        self.queue_input(
            InjectInput::Motion { x: -1, y: -1 },
            PendingTarget::Unconditional,
        );
        self.queue_input(
            InjectInput::Button {
                x: -1,
                y: -1,
                button,
                pressed: false,
            },
            PendingTarget::Unconditional,
        );
    }

    fn cancel_key(&mut self, held: HeldKey, keycode: u32) {
        if self
            .windows
            .get(&held.xid)
            .is_some_and(|record| record.generation == held.generation)
        {
            self.facts
                .send_key_release(self.backend.as_mut(), held.xid, keycode, held.point);
            self.last_focus = Some((held.xid, held.generation));
            return;
        }
        // The neutral seat release must be injected while X focus is None, so
        // it clears the server key state without delivering to a later focus.
        self.facts.focus(self.backend.as_mut(), None);
        self.last_focus = None;
        self.queue_input(
            InjectInput::Key {
                x: self.last_pointer.x,
                y: self.last_pointer.y,
                keycode,
                pressed: false,
            },
            PendingTarget::Unconditional,
        );
    }

    fn sync_focus(&mut self, model: &SessionModel) {
        let target = model.keyboard_focus().and_then(|window| {
            self.windows.iter().find_map(|(xid, record)| {
                (record.window == window).then_some((*xid, record.generation))
            })
        });
        if self.last_focus != target {
            self.facts.focus(self.backend.as_mut(), target);
            self.last_focus = target;
        }
    }

    /// Close admission and release this login's X socket, authority file and
    /// all windows that belonged to the endpoint.
    pub fn shutdown(&mut self, model: &mut SessionModel) {
        if self.closed {
            return;
        }
        self.closed = true;
        self.remove_owned(
            &self.config.socket_path(),
            self.socket_device,
            self.socket_inode,
        );
        if let (Some(device), Some(inode)) = (self.authority_device, self.authority_inode) {
            self.remove_owned(&self.config.authority_path.clone(), device, inode);
        }
        self.backend.shutdown();
        let _ = model.end_client(self.client);
        self.windows.clear();
        self.images.clear();
        self.pending_input.clear();
        self.pending_closes.clear();
        self.x_pressed_buttons.clear();
        self.x_pressed_keys.clear();
        self.last_x11_pointer = None;
        self.last_focus = None;
    }

    fn remove_owned(&self, path: &Path, device: u64, inode: u64) {
        if let Ok(metadata) = fs::metadata(path) {
            if metadata.dev() == device && metadata.ino() == inode {
                let _ = fs::remove_file(path);
            }
        }
    }
}

impl Drop for X11Adapter {
    fn drop(&mut self) {
        self.backend.shutdown();
        self.remove_owned(
            &self.config.socket_path(),
            self.socket_device,
            self.socket_inode,
        );
        if let (Some(device), Some(inode)) = (self.authority_device, self.authority_inode) {
            self.remove_owned(&self.config.authority_path.clone(), device, inode);
        }
    }
}

impl FrameSources for X11Adapter {
    fn source(&self, surface: SurfaceId, revision: u64) -> Option<SourcePixels<'_>> {
        X11Adapter::source(self, surface, revision)
    }
}

fn decide(accepted: bool) -> u32 {
    if accepted {
        DECISION_ACCEPT
    } else {
        DECISION_REJECT
    }
}

const STATE_KNOWN: u32 = 0x1f;
const EWMH_ACTION_REMOVE: u32 = 0;
const EWMH_ACTION_ADD: u32 = 1;
const EWMH_ACTION_TOGGLE: u32 = 2;

/// EWMH state actions this stage answers: remove/add/toggle of the state bits
/// the ABI defines. The decision leaves `state_mask` zero so libxserver applies
/// the request's own action; an action or bit outside this set is rejected
/// instead of being reported as accepted without effect.
fn ewmh_request_supported(action: u32, mask: u32) -> bool {
    matches!(
        action,
        EWMH_ACTION_REMOVE | EWMH_ACTION_ADD | EWMH_ACTION_TOGGLE
    ) && mask != 0
        && mask & !STATE_KNOWN == 0
}

fn input_point(input: InjectInput) -> Option<Point> {
    match input {
        InjectInput::Motion { x, y }
        | InjectInput::Button { x, y, .. }
        | InjectInput::Key { x, y, .. } => Some(Point::new(x, y)),
        InjectInput::Activate { .. } => None,
    }
}

fn visible_region(geometry: Rect, root_width: u32, root_height: u32) -> Option<Rect> {
    let left = geometry.x.max(0);
    let top = geometry.y.max(0);
    let right = (geometry.x as i64 + geometry.width as i64).min(i64::from(root_width)) as i32;
    let bottom = (geometry.y as i64 + geometry.height as i64).min(i64::from(root_height)) as i32;
    if right <= left || bottom <= top {
        return None;
    }
    Some(Rect::new(left, top, right - left, bottom - top))
}

#[cfg(test)]
#[path = "adapter_tests.rs"]
mod tests;
