use std::collections::{HashMap, HashSet};

use thiserror::Error;

use crate::geometry::{logical_size, Point, Rect, Size, Transform};
use crate::region::Region;

const MAX_APP_ID_LEN: usize = 256;
const MAX_TITLE_LEN: usize = 1024;
const PROVISIONAL_PLACEMENT_STEP: i32 = 32;

/// Identifies one compositor instance's listening endpoint.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct EndpointGeneration(pub u64);

/// A client connection admitted by this endpoint generation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ClientId {
    pub endpoint_generation: EndpointGeneration,
    pub serial: u64,
}

/// A surface owned by one client connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SurfaceId {
    pub endpoint_generation: EndpointGeneration,
    pub serial: u64,
}

/// A window in the domain's single window authority.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct WindowId {
    pub endpoint_generation: EndpointGeneration,
    pub serial: u64,
}

/// Committed buffer metadata. The model never reads the pixels; it only keeps
/// the declared size and format so later stages can import the buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BufferInfo {
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub format: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClientSnapshot {
    pub id: ClientId,
    pub login_generation: u64,
    pub uid: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowSnapshot {
    pub id: WindowId,
    pub client: ClientId,
    pub surface: SurfaceId,
    pub parent: Option<WindowId>,
    pub app_id: Option<String>,
    pub title: Option<String>,
    pub wm_class: Option<WmClass>,
    pub geometry: Rect,
    pub mapped: bool,
    pub configured: bool,
    pub keyboard_focus: bool,
    pub pointer_focus: bool,
}

/// ICCCM `WM_CLASS` pair. It is a matching hint only, never an authorization
/// root: a client chooses both strings itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WmClass {
    pub instance: String,
    pub class: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SurfaceSnapshot {
    pub id: SurfaceId,
    pub client: ClientId,
    pub window: Option<WindowId>,
    pub revision: u64,
    pub buffer: Option<BufferInfo>,
    pub damage: Vec<Rect>,
    /// Buffer scale the committed content is expressed in. Damage mapping to
    /// logical coordinates needs it; 1 means one buffer pixel per logical unit.
    pub scale: u32,
    /// Buffer transform the committed content is expressed in.
    pub transform: Transform,
    pub input_region: Option<Region>,
    pub opaque_region: Option<Region>,
}

/// Result of one surface commit. A frame only records what the compositor
/// accepted from its source; it is not a presentation receipt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    pub client: ClientId,
    pub surface: SurfaceId,
    pub window: Option<WindowId>,
    pub revision: u64,
    pub buffer: Option<BufferInfo>,
    pub damage: Vec<Rect>,
    pub mapped: bool,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ModelError {
    #[error("client {0:?} is not admitted in this domain")]
    UnknownClient(ClientId),
    #[error("surface {0:?} is not in this domain")]
    UnknownSurface(SurfaceId),
    #[error("window {0:?} is not in this domain")]
    UnknownWindow(WindowId),
    #[error("surface {0:?} already carries a window role")]
    SurfaceAlreadyHasRole(SurfaceId),
    #[error("parent window {0:?} belongs to another client")]
    ParentInOtherClient(WindowId),
    #[error("parent window {0:?} would create a cycle")]
    ParentCycle(WindowId),
    #[error("window {0:?} is not mapped")]
    WindowNotMapped(WindowId),
    #[error("window {0:?} appears more than once in the requested stacking order")]
    DuplicateStackWindow(WindowId),
    #[error("buffer scale must be at least 1")]
    InvalidScale,
}

struct ClientRecord {
    login_generation: u64,
    uid: u32,
}

struct SurfaceState {
    client: ClientId,
    pending_buffer: Option<BufferInfo>,
    committed_buffer: Option<BufferInfo>,
    pending_damage: Vec<Rect>,
    committed_damage: Vec<Rect>,
    pending_scale: u32,
    committed_scale: u32,
    pending_transform: Transform,
    committed_transform: Transform,
    pending_input_region: Option<Region>,
    committed_input_region: Option<Region>,
    pending_opaque_region: Option<Region>,
    committed_opaque_region: Option<Region>,
    revision: u64,
    window: Option<WindowId>,
}

impl SurfaceState {
    fn new(client: ClientId) -> Self {
        SurfaceState {
            client,
            pending_buffer: None,
            committed_buffer: None,
            pending_damage: Vec::new(),
            committed_damage: Vec::new(),
            pending_scale: 1,
            committed_scale: 1,
            pending_transform: Transform::Normal,
            committed_transform: Transform::Normal,
            pending_input_region: None,
            committed_input_region: None,
            pending_opaque_region: None,
            committed_opaque_region: None,
            revision: 0,
            window: None,
        }
    }
}

struct WindowState {
    surface: SurfaceId,
    parent: Option<WindowId>,
    children: Vec<WindowId>,
    app_id: Option<String>,
    title: Option<String>,
    geometry: Rect,
    origin_placed: bool,
    wm_class: Option<WmClass>,
    mapped: bool,
    configured: bool,
}

/// The domain's only authority for window, surface, frame and focus facts.
pub struct SessionModel {
    endpoint_generation: EndpointGeneration,
    next_serial: u64,
    clients: HashMap<ClientId, ClientRecord>,
    surfaces: HashMap<SurfaceId, SurfaceState>,
    windows: HashMap<WindowId, WindowState>,
    /// Mapped windows in stacking order, bottom first.
    stack: Vec<WindowId>,
    keyboard_focus: Option<WindowId>,
    pointer_focus: Option<WindowId>,
    last_pointer: Option<Point>,
    placement_slots: i32,
    commits: u64,
}

impl SessionModel {
    pub fn new(endpoint_generation: u64) -> Self {
        SessionModel {
            endpoint_generation: EndpointGeneration(endpoint_generation),
            next_serial: 1,
            clients: HashMap::new(),
            surfaces: HashMap::new(),
            windows: HashMap::new(),
            stack: Vec::new(),
            keyboard_focus: None,
            pointer_focus: None,
            last_pointer: None,
            placement_slots: 0,
            commits: 0,
        }
    }

    /// Number of surface commits applied since this model was created. The
    /// output path uses it to tell whether the window tree may have changed.
    pub fn commit_count(&self) -> u64 {
        self.commits
    }

    pub fn endpoint_generation(&self) -> EndpointGeneration {
        self.endpoint_generation
    }

    /// Record a window-tree change that can affect the visible Domain image.
    fn touch(&mut self) {
        self.commits += 1;
    }

    fn allocate_serial(&mut self) -> u64 {
        let serial = self.next_serial;
        self.next_serial += 1;
        serial
    }

    pub fn begin_client(&mut self, login_generation: u64, uid: u32) -> ClientId {
        let id = ClientId {
            endpoint_generation: self.endpoint_generation,
            serial: self.allocate_serial(),
        };
        self.clients.insert(
            id,
            ClientRecord {
                login_generation,
                uid,
            },
        );
        id
    }

    pub fn client(&self, client: ClientId) -> Option<ClientSnapshot> {
        let record = self.clients.get(&client)?;
        Some(ClientSnapshot {
            id: client,
            login_generation: record.login_generation,
            uid: record.uid,
        })
    }

    /// Remove a disconnected client's surfaces, windows and input routing.
    ///
    /// Identities are never handed out again: the serial counter only moves
    /// forward, and a restarted compositor carries a different endpoint
    /// generation.
    pub fn end_client(&mut self, client: ClientId) -> Result<Vec<WindowId>, ModelError> {
        if self.clients.remove(&client).is_none() {
            return Err(ModelError::UnknownClient(client));
        }
        let mut removed = Vec::new();
        let owned_windows: Vec<WindowId> = self
            .windows
            .iter()
            .filter(|(_, window)| {
                self.surfaces
                    .get(&window.surface)
                    .is_some_and(|surface| surface.client == client)
            })
            .map(|(id, _)| *id)
            .collect();
        for window in owned_windows {
            if self.windows.contains_key(&window) {
                removed.extend(self.remove_window(window));
            }
        }
        self.surfaces.retain(|_, surface| surface.client != client);
        self.touch();
        Ok(removed)
    }

    /// Drop every live fact when the domain session ends. The serial counter
    /// keeps moving forward so no identity from the ended session is reused.
    pub fn clear(&mut self) {
        self.clients.clear();
        self.surfaces.clear();
        self.windows.clear();
        self.stack.clear();
        self.keyboard_focus = None;
        self.pointer_focus = None;
        self.last_pointer = None;
        self.touch();
    }

    pub fn create_surface(&mut self, client: ClientId) -> Result<SurfaceId, ModelError> {
        if !self.clients.contains_key(&client) {
            return Err(ModelError::UnknownClient(client));
        }
        let id = SurfaceId {
            endpoint_generation: self.endpoint_generation,
            serial: self.allocate_serial(),
        };
        self.surfaces.insert(id, SurfaceState::new(client));
        Ok(id)
    }

    pub fn destroy_surface(&mut self, surface: SurfaceId) -> Result<Vec<WindowId>, ModelError> {
        let state = self
            .surfaces
            .remove(&surface)
            .ok_or(ModelError::UnknownSurface(surface))?;
        let mut removed = Vec::new();
        if let Some(window) = state.window {
            if self.windows.contains_key(&window) {
                removed.extend(self.remove_window(window));
            }
        }
        self.touch();
        Ok(removed)
    }

    /// Remove a window role while keeping its surface and connection alive.
    /// Destroying a parent window also destroys its popup children.
    pub fn destroy_window(&mut self, window: WindowId) -> Result<Vec<WindowId>, ModelError> {
        if !self.windows.contains_key(&window) {
            return Err(ModelError::UnknownWindow(window));
        }
        let removed = self.remove_window(window);
        self.touch();
        Ok(removed)
    }

    pub fn attach_buffer(
        &mut self,
        surface: SurfaceId,
        buffer: Option<BufferInfo>,
    ) -> Result<(), ModelError> {
        let state = self
            .surfaces
            .get_mut(&surface)
            .ok_or(ModelError::UnknownSurface(surface))?;
        state.pending_buffer = buffer;
        Ok(())
    }

    pub fn damage(&mut self, surface: SurfaceId, rect: Rect) -> Result<(), ModelError> {
        let state = self
            .surfaces
            .get_mut(&surface)
            .ok_or(ModelError::UnknownSurface(surface))?;
        if !rect.is_empty() {
            state.pending_damage.push(rect);
        }
        Ok(())
    }

    pub fn set_buffer_scale(&mut self, surface: SurfaceId, scale: u32) -> Result<(), ModelError> {
        if scale == 0 {
            return Err(ModelError::InvalidScale);
        }
        let state = self
            .surfaces
            .get_mut(&surface)
            .ok_or(ModelError::UnknownSurface(surface))?;
        state.pending_scale = scale;
        Ok(())
    }

    pub fn set_buffer_transform(
        &mut self,
        surface: SurfaceId,
        transform: Transform,
    ) -> Result<(), ModelError> {
        let state = self
            .surfaces
            .get_mut(&surface)
            .ok_or(ModelError::UnknownSurface(surface))?;
        state.pending_transform = transform;
        Ok(())
    }

    pub fn set_input_region(
        &mut self,
        surface: SurfaceId,
        region: Option<Region>,
    ) -> Result<(), ModelError> {
        let state = self
            .surfaces
            .get_mut(&surface)
            .ok_or(ModelError::UnknownSurface(surface))?;
        state.pending_input_region = region;
        Ok(())
    }

    pub fn set_opaque_region(
        &mut self,
        surface: SurfaceId,
        region: Option<Region>,
    ) -> Result<(), ModelError> {
        let state = self
            .surfaces
            .get_mut(&surface)
            .ok_or(ModelError::UnknownSurface(surface))?;
        state.pending_opaque_region = region;
        Ok(())
    }

    /// Apply pending surface state atomically and report the frame.
    ///
    /// A toplevel maps only after its initial configure was acknowledged and a
    /// buffer is attached. Committing a null buffer unmaps it while keeping the
    /// window identity.
    pub fn commit_surface(&mut self, surface: SurfaceId) -> Result<Frame, ModelError> {
        let state = self
            .surfaces
            .get_mut(&surface)
            .ok_or(ModelError::UnknownSurface(surface))?;
        state.committed_buffer = state.pending_buffer;
        state.committed_scale = state.pending_scale;
        state.committed_transform = state.pending_transform;
        state.committed_input_region = state.pending_input_region.clone();
        state.committed_opaque_region = state.pending_opaque_region.clone();
        state.committed_damage = std::mem::take(&mut state.pending_damage);
        state.revision += 1;
        self.commits += 1;

        let client = state.client;
        let revision = state.revision;
        let buffer = state.committed_buffer;
        let damage = state.committed_damage.clone();
        let transform = state.committed_transform;
        let scale = state.committed_scale;
        let window = state.window;

        let mut mapped = false;
        if let Some(window_id) = window {
            let logical = buffer.map(|buffer| {
                logical_size(Size::new(buffer.width, buffer.height), scale, transform)
            });
            mapped = self.apply_window_commit(window_id, logical);
        }

        Ok(Frame {
            client,
            surface,
            window,
            revision,
            buffer,
            damage,
            mapped,
        })
    }

    fn apply_window_commit(&mut self, window: WindowId, logical: Option<Size>) -> bool {
        let Some(state) = self.windows.get_mut(&window) else {
            return false;
        };
        if let Some(size) = logical {
            state.geometry.width = size.width as i32;
            state.geometry.height = size.height as i32;
        }
        let should_map = state.configured && logical.is_some();
        let was_mapped = state.mapped;
        let already_placed = state.origin_placed;

        if should_map {
            if !already_placed {
                let slot = self.placement_slots;
                self.placement_slots += 1;
                let offset = PROVISIONAL_PLACEMENT_STEP.saturating_mul(slot);
                if let Some(state) = self.windows.get_mut(&window) {
                    state.geometry.x = offset;
                    state.geometry.y = offset;
                    state.origin_placed = true;
                }
            }
            let newly_mapped = !was_mapped;
            if let Some(state) = self.windows.get_mut(&window) {
                state.mapped = true;
            }
            if newly_mapped && !self.stack.contains(&window) {
                self.stack.push(window);
            }
            if self.keyboard_focus.is_none() {
                self.keyboard_focus = Some(window);
            }
            return true;
        }

        // No buffer yet or unmap: drop the window from hit testing and focus.
        if was_mapped {
            if let Some(state) = self.windows.get_mut(&window) {
                state.mapped = false;
            }
            self.remove_from_stack(window);
            if self.keyboard_focus == Some(window) {
                self.keyboard_focus = self.stack.last().copied();
            }
            if self.pointer_focus == Some(window) {
                self.pointer_focus = None;
            }
        }
        false
    }

    pub fn create_window(
        &mut self,
        surface: SurfaceId,
        parent: Option<WindowId>,
        app_id: Option<String>,
    ) -> Result<WindowId, ModelError> {
        let surface_state = self
            .surfaces
            .get(&surface)
            .ok_or(ModelError::UnknownSurface(surface))?;
        let client = surface_state.client;
        if surface_state.window.is_some() {
            return Err(ModelError::SurfaceAlreadyHasRole(surface));
        }
        if let Some(parent_id) = parent {
            let parent_window = self
                .windows
                .get(&parent_id)
                .ok_or(ModelError::UnknownWindow(parent_id))?;
            let parent_client = self
                .surfaces
                .get(&parent_window.surface)
                .map(|state| state.client);
            if parent_client != Some(client) {
                return Err(ModelError::ParentInOtherClient(parent_id));
            }
        }
        let id = WindowId {
            endpoint_generation: self.endpoint_generation,
            serial: self.allocate_serial(),
        };
        self.windows.insert(
            id,
            WindowState {
                surface,
                parent,
                children: Vec::new(),
                app_id: app_id.map(|value| truncate(value, MAX_APP_ID_LEN)),
                title: None,
                wm_class: None,
                geometry: Rect::default(),
                origin_placed: false,
                mapped: false,
                configured: false,
            },
        );
        if let Some(state) = self.surfaces.get_mut(&surface) {
            state.window = Some(id);
        }
        if let Some(parent_id) = parent {
            if let Some(parent_window) = self.windows.get_mut(&parent_id) {
                parent_window.children.push(id);
            }
        }
        Ok(id)
    }

    pub fn set_window_parent(
        &mut self,
        window: WindowId,
        parent: Option<WindowId>,
    ) -> Result<(), ModelError> {
        let client = self
            .windows
            .get(&window)
            .and_then(|state| self.surfaces.get(&state.surface))
            .map(|surface| surface.client)
            .ok_or(ModelError::UnknownWindow(window))?;
        let old_parent = self.windows.get(&window).and_then(|state| state.parent);
        if let Some(parent_id) = parent {
            if parent_id == window {
                return Err(ModelError::ParentCycle(parent_id));
            }
            let parent_window = self
                .windows
                .get(&parent_id)
                .ok_or(ModelError::UnknownWindow(parent_id))?;
            let parent_client = self
                .surfaces
                .get(&parent_window.surface)
                .map(|surface| surface.client);
            if parent_client != Some(client) {
                return Err(ModelError::ParentInOtherClient(parent_id));
            }
            if self.is_ancestor(window, parent_id) {
                return Err(ModelError::ParentCycle(parent_id));
            }
        }
        if let Some(old) = old_parent {
            if let Some(old_window) = self.windows.get_mut(&old) {
                old_window.children.retain(|child| *child != window);
            }
        }
        if let Some(parent_id) = parent {
            if let Some(parent_window) = self.windows.get_mut(&parent_id) {
                parent_window.children.push(window);
            }
        }
        if let Some(state) = self.windows.get_mut(&window) {
            state.parent = parent;
        }
        self.touch();
        Ok(())
    }

    fn is_ancestor(&self, candidate_ancestor: WindowId, mut node: WindowId) -> bool {
        loop {
            if node == candidate_ancestor {
                return true;
            }
            match self.windows.get(&node).and_then(|state| state.parent) {
                Some(parent) => node = parent,
                None => return false,
            }
        }
    }

    pub fn set_window_app_id(
        &mut self,
        window: WindowId,
        app_id: Option<String>,
    ) -> Result<(), ModelError> {
        let state = self
            .windows
            .get_mut(&window)
            .ok_or(ModelError::UnknownWindow(window))?;
        state.app_id = app_id.map(|value| truncate(value, MAX_APP_ID_LEN));
        Ok(())
    }

    pub fn set_window_title(
        &mut self,
        window: WindowId,
        title: Option<String>,
    ) -> Result<(), ModelError> {
        let state = self
            .windows
            .get_mut(&window)
            .ok_or(ModelError::UnknownWindow(window))?;
        state.title = title.map(|value| truncate(value, MAX_TITLE_LEN));
        Ok(())
    }

    /// Record a window's ICCCM `WM_CLASS` hint.
    pub fn set_window_wm_class(
        &mut self,
        window: WindowId,
        wm_class: Option<WmClass>,
    ) -> Result<(), ModelError> {
        let state = self
            .windows
            .get_mut(&window)
            .ok_or(ModelError::UnknownWindow(window))?;
        state.wm_class = wm_class.map(|value| WmClass {
            instance: truncate(value.instance, MAX_APP_ID_LEN),
            class: truncate(value.class, MAX_APP_ID_LEN),
        });
        Ok(())
    }

    /// Record the client's acknowledgement of the current configure sequence.
    pub fn ack_window_configure(&mut self, window: WindowId) -> Result<(), ModelError> {
        let state = self
            .windows
            .get_mut(&window)
            .ok_or(ModelError::UnknownWindow(window))?;
        state.configured = true;
        Ok(())
    }

    /// Set a window's layout origin. Layout policy belongs to a later stage;
    /// this primitive only records the position that policy chose.
    pub fn place_window(&mut self, window: WindowId, point: Point) -> Result<(), ModelError> {
        let state = self
            .windows
            .get_mut(&window)
            .ok_or(ModelError::UnknownWindow(window))?;
        state.geometry.x = point.x;
        state.geometry.y = point.y;
        state.origin_placed = true;
        self.touch();
        Ok(())
    }

    /// Map a window with the geometry its source protocol reported.
    ///
    /// This entry carries no buffer metadata: the X11 adapter supplies the
    /// geometry directly and its pixels arrive through its own frame source.
    pub fn map_window(&mut self, window: WindowId, geometry: Rect) -> Result<(), ModelError> {
        if !self.windows.contains_key(&window) {
            return Err(ModelError::UnknownWindow(window));
        }
        let state = self.windows.get_mut(&window).expect("window exists");
        state.geometry = geometry;
        state.origin_placed = true;
        state.configured = true;
        let was_mapped = state.mapped;
        state.mapped = true;
        if !was_mapped && !self.stack.contains(&window) {
            self.stack.push(window);
        }
        if self.keyboard_focus.is_none() {
            self.keyboard_focus = Some(window);
        }
        self.touch();
        Ok(())
    }

    /// Apply a source-reported geometry change to an existing window.
    pub fn configure_window(&mut self, window: WindowId, geometry: Rect) -> Result<(), ModelError> {
        let state = self
            .windows
            .get_mut(&window)
            .ok_or(ModelError::UnknownWindow(window))?;
        state.geometry = geometry;
        state.origin_placed = true;
        self.touch();
        Ok(())
    }

    /// Remove a window from presentation and input routing while keeping its
    /// identity, as an unmap does.
    pub fn unmap_window(&mut self, window: WindowId) -> Result<(), ModelError> {
        let state = self
            .windows
            .get_mut(&window)
            .ok_or(ModelError::UnknownWindow(window))?;
        if state.mapped {
            state.mapped = false;
            self.remove_from_stack(window);
            if self.keyboard_focus == Some(window) {
                self.keyboard_focus = self.stack.last().copied();
            }
            if self.pointer_focus == Some(window) {
                self.pointer_focus = None;
            }
            self.touch();
        }
        Ok(())
    }

    /// Advance a surface's committed revision without Wayland buffer fields.
    pub fn bump_surface_revision(&mut self, surface: SurfaceId) -> Result<u64, ModelError> {
        let state = self
            .surfaces
            .get_mut(&surface)
            .ok_or(ModelError::UnknownSurface(surface))?;
        state.revision += 1;
        self.commits += 1;
        Ok(state.revision)
    }

    pub fn raise_window(&mut self, window: WindowId) -> Result<(), ModelError> {
        let state = self
            .windows
            .get(&window)
            .ok_or(ModelError::UnknownWindow(window))?;
        if !state.mapped {
            return Err(ModelError::WindowNotMapped(window));
        }
        self.remove_from_stack(window);
        self.stack.push(window);
        self.touch();
        Ok(())
    }

    /// Reorder the mapped windows named in `bottom_to_top` without moving the
    /// other mapped windows. A source protocol that owns its own sibling order
    /// (X11 stacking) uses this to keep the domain stack and its input target
    /// on one decision.
    pub fn reorder_windows(&mut self, bottom_to_top: &[WindowId]) -> Result<(), ModelError> {
        let mut seen = HashSet::new();
        for window in bottom_to_top {
            if !seen.insert(*window) {
                return Err(ModelError::DuplicateStackWindow(*window));
            }
            if !self.windows.get(window).is_some_and(|state| state.mapped) {
                return Err(ModelError::WindowNotMapped(*window));
            }
        }
        let slots: Vec<usize> = self
            .stack
            .iter()
            .enumerate()
            .filter(|(_, window)| seen.contains(window))
            .map(|(index, _)| index)
            .collect();
        if slots.len() != bottom_to_top.len() {
            let missing = bottom_to_top
                .iter()
                .find(|window| !self.stack.contains(window))
                .copied();
            return Err(ModelError::WindowNotMapped(
                missing.unwrap_or(bottom_to_top[0]),
            ));
        }
        if slots.is_empty() {
            return Ok(());
        }
        for (slot, window) in slots.into_iter().zip(bottom_to_top) {
            self.stack[slot] = *window;
        }
        self.touch();
        Ok(())
    }

    pub fn set_keyboard_focus(&mut self, window: Option<WindowId>) -> Result<(), ModelError> {
        match window {
            None => {
                self.keyboard_focus = None;
                self.touch();
                Ok(())
            }
            Some(id) => {
                let state = self.windows.get(&id).ok_or(ModelError::UnknownWindow(id))?;
                if !state.mapped {
                    return Err(ModelError::WindowNotMapped(id));
                }
                self.keyboard_focus = Some(id);
                self.touch();
                Ok(())
            }
        }
    }

    pub fn keyboard_focus(&self) -> Option<WindowId> {
        self.keyboard_focus
    }

    pub fn pointer_focus(&self) -> Option<WindowId> {
        self.pointer_focus
    }

    /// Topmost mapped window whose geometry and client input region contain
    /// the point. A window without an input region accepts its whole geometry.
    pub fn hit_test(&self, point: Point) -> Option<WindowId> {
        for window_id in self.stack.iter().rev() {
            let Some(window) = self.windows.get(window_id) else {
                continue;
            };
            if !window.mapped || !window.geometry.contains(point) {
                continue;
            }
            let surface = self.surfaces.get(&window.surface);
            let accepts = match surface.and_then(|state| state.committed_input_region.as_ref()) {
                Some(region) => region.contains(point),
                None => true,
            };
            if accepts {
                return Some(*window_id);
            }
        }
        None
    }

    /// Route pointer motion. Returns the window now under the pointer, if any.
    pub fn pointer_motion(&mut self, point: Point) -> Option<WindowId> {
        self.last_pointer = Some(point);
        let hit = self.hit_test(point);
        self.pointer_focus = hit;
        hit
    }

    /// Pointer button press/release. A press focuses and raises the hit window;
    /// release changes no focus. Returns the window under the pointer.
    pub fn pointer_button(&mut self, pressed: bool) -> Option<WindowId> {
        let hit = self.last_pointer.and_then(|point| self.hit_test(point));
        if pressed {
            if let Some(window) = hit {
                if self.is_mapped(window) {
                    self.keyboard_focus = Some(window);
                    self.remove_from_stack(window);
                    self.stack.push(window);
                }
            }
        }
        self.pointer_focus = hit;
        hit
    }

    fn is_mapped(&self, window: WindowId) -> bool {
        self.windows.get(&window).is_some_and(|state| state.mapped)
    }

    fn remove_from_stack(&mut self, window: WindowId) {
        self.stack.retain(|id| *id != window);
    }

    fn remove_window(&mut self, window: WindowId) -> Vec<WindowId> {
        let mut removed = Vec::new();
        let children = self
            .windows
            .get(&window)
            .map(|state| state.children.clone())
            .unwrap_or_default();
        for child in children {
            if self.windows.contains_key(&child) {
                removed.extend(self.remove_window(child));
            }
        }
        let state = match self.windows.remove(&window) {
            Some(state) => state,
            None => return removed,
        };
        if let Some(parent) = state.parent {
            if let Some(parent_window) = self.windows.get_mut(&parent) {
                parent_window.children.retain(|child| *child != window);
            }
        }
        if let Some(surface) = self.surfaces.get_mut(&state.surface) {
            if surface.window == Some(window) {
                surface.window = None;
            }
        }
        self.remove_from_stack(window);
        if self.keyboard_focus == Some(window) {
            self.keyboard_focus = self.stack.last().copied();
        }
        if self.pointer_focus == Some(window) {
            self.pointer_focus = None;
        }
        removed.push(window);
        removed
    }

    pub fn window(&self, window: WindowId) -> Option<WindowSnapshot> {
        let state = self.windows.get(&window)?;
        let surface = self.surfaces.get(&state.surface)?;
        Some(self.snapshot_window(window, state, surface))
    }

    pub fn surface(&self, surface: SurfaceId) -> Option<SurfaceSnapshot> {
        let state = self.surfaces.get(&surface)?;
        Some(SurfaceSnapshot {
            id: surface,
            client: state.client,
            window: state.window,
            revision: state.revision,
            buffer: state.committed_buffer,
            damage: state.committed_damage.clone(),
            scale: state.committed_scale,
            transform: state.committed_transform,
            input_region: state.committed_input_region.clone(),
            opaque_region: state.committed_opaque_region.clone(),
        })
    }

    pub fn windows(&self) -> Vec<WindowSnapshot> {
        let mut ids: Vec<WindowId> = self.windows.keys().copied().collect();
        ids.sort();
        ids.into_iter().filter_map(|id| self.window(id)).collect()
    }

    pub fn surfaces(&self) -> Vec<SurfaceSnapshot> {
        let mut ids: Vec<SurfaceId> = self.surfaces.keys().copied().collect();
        ids.sort();
        ids.into_iter().filter_map(|id| self.surface(id)).collect()
    }

    pub fn surface_of_window(&self, window: WindowId) -> Option<SurfaceId> {
        self.windows.get(&window).map(|state| state.surface)
    }

    pub fn window_of_surface(&self, surface: SurfaceId) -> Option<WindowId> {
        self.surfaces.get(&surface).and_then(|state| state.window)
    }

    pub fn client_of_window(&self, window: WindowId) -> Option<ClientId> {
        let state = self.windows.get(&window)?;
        self.surfaces
            .get(&state.surface)
            .map(|surface| surface.client)
    }

    fn snapshot_window(
        &self,
        id: WindowId,
        state: &WindowState,
        surface: &SurfaceState,
    ) -> WindowSnapshot {
        WindowSnapshot {
            id,
            client: surface.client,
            surface: state.surface,
            parent: state.parent,
            app_id: state.app_id.clone(),
            wm_class: state.wm_class.clone(),
            title: state.title.clone(),
            geometry: state.geometry,
            mapped: state.mapped,
            configured: state.configured,
            keyboard_focus: self.keyboard_focus == Some(id),
            pointer_focus: self.pointer_focus == Some(id),
        }
    }
}

impl SessionModel {
    /// Window ids currently mapped in stacking order (bottom first).
    pub fn stacking_order(&self) -> &[WindowId] {
        &self.stack
    }

    /// Whether a window id was issued by this model instance.
    pub fn owns_window(&self, window: WindowId) -> bool {
        self.windows.contains_key(&window)
    }

    /// Check that every live surface belongs to a live client.
    pub fn is_consistent(&self) -> bool {
        let clients: HashSet<ClientId> = self.clients.keys().copied().collect();
        let surfaces_ok = self
            .surfaces
            .values()
            .all(|surface| clients.contains(&surface.client));
        let stack_ok = self
            .stack
            .iter()
            .all(|window| self.windows.get(window).is_some_and(|state| state.mapped));
        surfaces_ok && stack_ok
    }
}

fn truncate(mut value: String, max: usize) -> String {
    if value.len() <= max {
        return value;
    }
    let mut end = max;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    value.truncate(end);
    value
}

#[cfg(test)]
#[path = "model_tests.rs"]
mod tests;
