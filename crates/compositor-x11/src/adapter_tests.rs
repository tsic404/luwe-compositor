use std::collections::{HashMap, VecDeque};
use std::fs;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::{Arc, Mutex};

use compositor_core::{Point, WmClass};
use nix::unistd::geteuid;

use super::*;
use crate::backend::{
    BackendEvent, InjectInput, WindowResolution, X11Error, XServerBackend, DECISION_ACCEPT,
    DECISION_REJECT,
};
use crate::capabilities::{WindowProperties, CAPABILITY_X11_CORE};

#[derive(Default)]
struct BackendState {
    events: VecDeque<BackendEvent>,
    resolutions: Vec<WindowResolution>,
    resolution_status: u32,
    injected: Vec<InjectInput>,
    delivered: Vec<InjectInput>,
    queue: Vec<InjectInput>,
    capacity: Option<usize>,
    adopted_roles: Vec<u32>,
    shutdown: bool,
}

struct FakeBackend(Arc<Mutex<BackendState>>);

impl XServerBackend for FakeBackend {
    fn adopt_stream(&mut self, _stream: UnixStream, role: u32) -> Result<(), X11Error> {
        self.0.lock().unwrap().adopted_roles.push(role);
        Ok(())
    }

    fn dispatch(&mut self, budget: u32) -> u32 {
        let mut state = self.0.lock().unwrap();
        let take = (budget as usize).min(state.queue.len());
        let taken: Vec<InjectInput> = state.queue.drain(..take).collect();
        state.delivered.extend(taken);
        0
    }

    fn next_event(&mut self) -> Result<Option<BackendEvent>, X11Error> {
        Ok(self.0.lock().unwrap().events.pop_front())
    }

    fn resolve_window(&mut self, result: &WindowResolution) -> u32 {
        let mut state = self.0.lock().unwrap();
        state.resolutions.push(result.clone());
        state.resolution_status
    }

    fn inject(&mut self, input: InjectInput) -> u32 {
        let mut state = self.0.lock().unwrap();
        if state
            .capacity
            .is_some_and(|capacity| state.queue.len() >= capacity)
        {
            return crate::backend::INJECT_LIMIT;
        }
        state.queue.push(input);
        state.injected.push(input);
        0
    }

    fn push_event(&mut self, event: BackendEvent) {
        self.0.lock().unwrap().events.push_back(event);
    }

    fn shutdown(&mut self) {
        self.0.lock().unwrap().shutdown = true;
    }
}

#[derive(Default)]
struct FactsState {
    properties: HashMap<u32, WindowProperties>,
    /// Window width in pixels and its full-window BGRX bytes.
    pixels: HashMap<u32, (u32, Vec<u8>)>,
    captures: Vec<(u32, i32, i32, u32, u32)>,
    fail_capture: bool,
    focus: Vec<Option<(u32, u64)>>,
    closes: Vec<(u32, bool)>,
    button_releases: Vec<(u32, u32, Point, Point)>,
    key_releases: Vec<(u32, u32)>,
    close_effects: HashMap<u32, Vec<BackendEvent>>,
    capture_effect: Option<BackendEvent>,
}

struct FakeFacts(Arc<Mutex<FactsState>>);

impl WindowFacts for FakeFacts {
    fn properties(&mut self, _backend: &mut dyn XServerBackend, xid: u32) -> WindowProperties {
        self.0
            .lock()
            .unwrap()
            .properties
            .get(&xid)
            .cloned()
            .unwrap_or_default()
    }

    fn request_close(
        &mut self,
        backend: &mut dyn XServerBackend,
        xid: u32,
        declarations: bool,
    ) -> bool {
        let effects = {
            let mut state = self.0.lock().unwrap();
            state.closes.push((xid, declarations));
            state.close_effects.remove(&xid).unwrap_or_default()
        };
        for event in effects {
            backend.push_event(event);
        }
        declarations
    }

    fn focus(&mut self, _backend: &mut dyn XServerBackend, target: Option<(u32, u64)>) {
        self.0.lock().unwrap().focus.push(target);
    }
    fn send_button_release(
        &mut self,
        backend: &mut dyn XServerBackend,
        xid: u32,
        button: u32,
        root: Point,
        local: Point,
    ) {
        self.0
            .lock()
            .unwrap()
            .button_releases
            .push((xid, button, root, local));
        let _ = backend.inject(InjectInput::Button {
            x: -1,
            y: -1,
            button,
            pressed: false,
        });
    }

    fn send_key_release(
        &mut self,
        backend: &mut dyn XServerBackend,
        xid: u32,
        keycode: u32,
        _point: Point,
    ) {
        self.0.lock().unwrap().key_releases.push((xid, keycode));
        let _ = backend.inject(InjectInput::Key {
            x: 0,
            y: 0,
            keycode,
            pressed: false,
        });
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
        let mut state = self.0.lock().unwrap();
        state.captures.push((xid, x, y, width, height));
        if state.fail_capture {
            return None;
        }
        let (window_width, data) = state.pixels.get(&xid)?.clone();
        let window_height = data.len() as u32 / (window_width * 4);
        if x < 0 || y < 0 || x as u32 + width > window_width || y as u32 + height > window_height {
            return None;
        }
        let source_stride = window_width as usize * 4;
        let row_bytes = width as usize * 4;
        let mut block = vec![0u8; row_bytes * height as usize];
        for row in 0..height as usize {
            let source = (y as usize + row) * source_stride + x as usize * 4;
            block[row * row_bytes..(row + 1) * row_bytes]
                .copy_from_slice(&data[source..source + row_bytes]);
        }
        let effect = state.capture_effect.take();
        drop(state);
        if let Some(event) = effect {
            backend.push_event(event);
        }
        Some(block)
    }
}

fn config(directory: &Path) -> X11Config {
    X11Config {
        display: 42,
        socket_dir: directory.to_path_buf(),
        authority_path: directory.join("Xauthority"),
        login_generation: 3,
        endpoint_generation: 99,
        login_session: "session-7.scope".to_string(),
        session_uid: geteuid().as_raw(),
        proc_root: directory.join("proc"),
        root_width: 640,
        root_height: 480,
        max_queued_input: 64,
    }
}

struct Fixture {
    model: SessionModel,
    adapter: X11Adapter,
    backend: Arc<Mutex<BackendState>>,
    facts: Arc<Mutex<FactsState>>,
    _directory: tempfile::TempDir,
}

fn fixture() -> Fixture {
    let directory = tempfile::tempdir().expect("temp dir");
    let mut model = SessionModel::new(1);
    let backend = Arc::new(Mutex::new(BackendState::default()));
    let facts = Arc::new(Mutex::new(FactsState::default()));
    let adapter = X11Adapter::start_with_components(
        config(directory.path()),
        &mut model,
        Box::new(FakeBackend(backend.clone())),
        Box::new(FakeFacts(facts.clone())),
    )
    .expect("adapter");
    Fixture {
        model,
        adapter,
        backend,
        facts,
        _directory: directory,
    }
}

#[allow(clippy::too_many_arguments)]
fn upsert_at(
    xid: u32,
    generation: u64,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    stacking: u32,
    transient: Option<(u32, u64)>,
) -> BackendEvent {
    BackendEvent::SurfaceUpsert {
        instance_generation: 1,
        surface: u64::from(xid),
        xid,
        window_generation: generation,
        x,
        y,
        width,
        height,
        stacking,
        flags: 0,
        transient,
    }
}

fn upsert(xid: u32, generation: u64, width: u32, height: u32) -> BackendEvent {
    upsert_at(xid, generation, 10, 20, width, height, 0, None)
}

#[test]
fn surface_upsert_projects_geometry_title_and_class() {
    let mut fixture = fixture();
    let xid = 0x20_0000;
    fixture.facts.lock().unwrap().properties.insert(
        xid,
        WindowProperties {
            title: Some("Clock".to_string()),
            wm_class: Some(WmClass {
                instance: "xclock".to_string(),
                class: "XClock".to_string(),
            }),
            declares_delete_window: true,
        },
    );
    fixture
        .facts
        .lock()
        .unwrap()
        .pixels
        .insert(xid, (2, vec![0x10; 4 * 2 * 2]));
    fixture
        .backend
        .lock()
        .unwrap()
        .events
        .push_back(upsert(xid, 7, 2, 2));

    fixture.adapter.poll(&mut fixture.model).expect("poll");

    let windows = fixture.model.windows();
    assert_eq!(windows.len(), 1);
    let window = &windows[0];
    assert_eq!(window.geometry, Rect::new(10, 20, 2, 2));
    assert!(window.mapped);
    assert_eq!(window.title.as_deref(), Some("Clock"));
    assert_eq!(
        window.wm_class,
        Some(WmClass {
            instance: "xclock".to_string(),
            class: "XClock".to_string()
        })
    );
    assert_eq!(fixture.model.keyboard_focus(), Some(window.id));
    let surface = fixture.model.surface(window.surface).expect("surface");
    assert_eq!(surface.revision, 1);
    let source = fixture
        .adapter
        .source(window.surface, surface.revision)
        .expect("source");
    assert_eq!(source.width, 2);
    assert_eq!(source.height, 2);
    assert_eq!(source.format, crate::SOURCE_FORMAT_XRGB8888);
    assert_eq!(source.bytes, &[0x10; 16]);
    assert_eq!(fixture.adapter.config().display_name(), ":42");
    assert!(fixture
        .adapter
        .source_profile()
        .announces(CAPABILITY_X11_CORE));
}

#[test]
fn map_and_configure_requests_are_resolved_with_the_request_identity() {
    let mut fixture = fixture();
    fixture
        .backend
        .lock()
        .unwrap()
        .events
        .push_back(BackendEvent::WindowRequest {
            request_kind: crate::backend::REQUEST_KIND_MAP,
            requested_state: 0,
            state_mask: 0,
            instance_generation: 4,
            request_id: 5,
            window_generation: 6,
            expected_state_version: 0,
            xid: 0x30_0000,
            x: 1,
            y: 2,
            width: 3,
            height: 4,
        });
    fixture
        .backend
        .lock()
        .unwrap()
        .events
        .push_back(BackendEvent::WindowRequest {
            request_kind: crate::backend::REQUEST_KIND_CONFIGURE,
            requested_state: 0,
            state_mask: 0,
            instance_generation: 4,
            request_id: 6,
            window_generation: 6,
            expected_state_version: 0,
            xid: 0x30_0000,
            x: 0,
            y: 0,
            width: 0,
            height: 4,
        });

    fixture.adapter.poll(&mut fixture.model).expect("poll");

    let resolutions = &fixture.backend.lock().unwrap().resolutions;
    assert_eq!(resolutions.len(), 2);
    assert_eq!(resolutions[0].decision, DECISION_ACCEPT);
    assert_eq!(resolutions[0].request_id, 5);
    assert_eq!(resolutions[0].window_generation, 6);
    assert_eq!(resolutions[0].xid, 0x30_0000);
    assert_eq!(resolutions[1].decision, DECISION_REJECT);
}

#[test]
fn reusing_an_xid_in_a_new_generation_does_not_map_the_old_window() {
    let mut fixture = fixture();
    let xid = 0x40_0000;
    fixture
        .backend
        .lock()
        .unwrap()
        .events
        .push_back(upsert(xid, 7, 4, 4));
    fixture.adapter.poll(&mut fixture.model).expect("poll");
    let old = fixture.model.windows()[0].id;
    let old_surface = fixture.model.windows()[0].surface;

    fixture
        .backend
        .lock()
        .unwrap()
        .events
        .push_back(upsert(xid, 8, 4, 4));
    fixture.adapter.poll(&mut fixture.model).expect("poll");

    let windows = fixture.model.windows();
    assert_eq!(windows.len(), 1);
    assert_ne!(windows[0].id, old);
    assert!(fixture.model.window(old).is_none());
    assert!(fixture.adapter.source(old_surface, 1).is_none());
    assert!(windows[0].mapped);
}

#[test]
fn hide_keeps_the_identity_and_destroy_removes_it() {
    let mut fixture = fixture();
    let xid = 0x50_0000;
    fixture
        .backend
        .lock()
        .unwrap()
        .events
        .push_back(upsert(xid, 1, 4, 4));
    fixture.adapter.poll(&mut fixture.model).expect("poll");
    let window = fixture.model.windows()[0].id;

    fixture
        .backend
        .lock()
        .unwrap()
        .events
        .push_back(BackendEvent::SurfaceHide {
            instance_generation: 1,
            surface: 1,
            xid,
            window_generation: 1,
        });
    fixture.adapter.poll(&mut fixture.model).expect("poll");
    assert!(!fixture.model.window(window).expect("window").mapped);
    assert_eq!(fixture.model.keyboard_focus(), None);

    fixture
        .backend
        .lock()
        .unwrap()
        .events
        .push_back(BackendEvent::SurfaceDestroy {
            instance_generation: 1,
            surface: 1,
            xid,
            window_generation: 1,
        });
    fixture.adapter.poll(&mut fixture.model).expect("poll");
    assert!(fixture.model.windows().is_empty());
}

#[test]
fn close_requests_route_icccm_delete_only_when_declared() {
    let mut fixture = fixture();
    let declared = 0x60_0000;
    let undeclared = 0x60_0001;
    fixture.facts.lock().unwrap().properties.insert(
        declared,
        WindowProperties {
            declares_delete_window: true,
            ..WindowProperties::default()
        },
    );
    fixture
        .backend
        .lock()
        .unwrap()
        .events
        .push_back(upsert(declared, 1, 4, 4));
    fixture
        .backend
        .lock()
        .unwrap()
        .events
        .push_back(upsert(undeclared, 1, 4, 4));
    fixture.adapter.poll(&mut fixture.model).expect("poll");
    fixture
        .backend
        .lock()
        .unwrap()
        .events
        .push_back(BackendEvent::WindowCloseRequest {
            protocol: 1,
            instance_generation: 1,
            request_id: 8,
            window_generation: 1,
            xid: declared,
            monotonic_ns: 0,
        });
    fixture
        .backend
        .lock()
        .unwrap()
        .events
        .push_back(BackendEvent::WindowCloseRequest {
            protocol: 1,
            instance_generation: 1,
            request_id: 9,
            window_generation: 1,
            xid: undeclared,
            monotonic_ns: 0,
        });
    fixture.adapter.poll(&mut fixture.model).expect("poll");

    assert_eq!(
        fixture.facts.lock().unwrap().closes,
        vec![(declared, true), (undeclared, false)]
    );
    assert_eq!(fixture.model.windows().len(), 2);
}

#[test]
fn pointer_and_key_input_follow_the_domain_hit_and_focus() {
    let mut fixture = fixture();
    let xid = 0x70_0000;
    fixture
        .backend
        .lock()
        .unwrap()
        .events
        .push_back(upsert_at(xid, 1, 0, 0, 4, 5, 0, None));
    fixture.adapter.poll(&mut fixture.model).expect("poll");
    let window = fixture.model.windows()[0].id;

    fixture
        .adapter
        .pointer_motion(&fixture.model, Some(window), Point::new(3, 4));
    fixture
        .adapter
        .pointer_button(&fixture.model, Some(window), Some(1), true);
    fixture.adapter.key(&fixture.model, 38, true);
    fixture.adapter.poll(&mut fixture.model).expect("poll");
    let injected = fixture.backend.lock().unwrap().injected.clone();
    assert!(injected.contains(&InjectInput::Motion { x: 3, y: 4 }));
    assert!(injected.contains(&InjectInput::Button {
        x: 3,
        y: 4,
        button: 1,
        pressed: true
    }));
    assert!(injected.contains(&InjectInput::Key {
        x: 3,
        y: 4,
        keycode: 38,
        pressed: true
    }));
    assert!(injected.contains(&InjectInput::Activate { x: 0, y: 0 }));

    fixture
        .adapter
        .pointer_motion(&fixture.model, None, Point::new(5, 6));
    fixture.model.set_keyboard_focus(None).expect("clear focus");
    fixture.adapter.key(&fixture.model, 39, true);
    fixture.adapter.poll(&mut fixture.model).expect("poll");
    let injected = fixture.backend.lock().unwrap().injected.clone();
    assert!(injected.contains(&InjectInput::Motion { x: -1, y: -1 }));
    assert!(!injected
        .iter()
        .any(|input| matches!(input, InjectInput::Key { keycode: 39, .. })));
}

#[test]
fn input_over_a_wayland_window_is_not_injected_into_x11() {
    let mut fixture = fixture();
    let xid = 0x7a_0000;
    fixture
        .backend
        .lock()
        .unwrap()
        .events
        .push_back(upsert(xid, 1, 4, 4));
    fixture.adapter.poll(&mut fixture.model).expect("poll");
    let client = fixture.model.begin_client(9, geteuid().as_raw());
    let surface = fixture.model.create_surface(client).expect("surface");
    let wayland = fixture
        .model
        .create_window(surface, None, None)
        .expect("wayland window");
    fixture
        .model
        .map_window(wayland, Rect::new(0, 0, 10, 10))
        .expect("map");
    fixture.backend.lock().unwrap().injected.clear();
    fixture
        .adapter
        .pointer_button(&fixture.model, Some(wayland), Some(1), true);
    assert!(
        fixture.backend.lock().unwrap().injected.is_empty(),
        "domain input on a Wayland window was injected into X11"
    );
}

#[test]
fn shutdown_removes_the_owned_socket_and_authority() {
    let mut fixture = fixture();
    let socket = fixture.adapter.config().socket_path();
    let authority = fixture.adapter.config().authority_path.clone();
    assert!(socket.exists());
    assert!(authority.exists());
    fixture.adapter.shutdown(&mut fixture.model);
    assert!(!socket.exists());
    assert!(!authority.exists());
    assert!(fixture.backend.lock().unwrap().shutdown);
}

#[test]
fn equal_pixel_bytes_with_a_new_shape_bump_the_revision() {
    let mut fixture = fixture();
    let xid = 0x82_0000;
    fixture
        .facts
        .lock()
        .unwrap()
        .pixels
        .insert(xid, (2, vec![0x10; 16]));
    fixture
        .backend
        .lock()
        .unwrap()
        .events
        .push_back(upsert(xid, 1, 2, 2));
    fixture.adapter.poll(&mut fixture.model).expect("poll");
    let window = fixture.model.windows()[0].clone();
    let first = fixture
        .model
        .surface(window.surface)
        .expect("surface")
        .revision;

    // A 4x1 window has the same 16 bytes as the 2x2 one.
    fixture
        .facts
        .lock()
        .unwrap()
        .pixels
        .insert(xid, (4, vec![0x10; 16]));
    fixture
        .backend
        .lock()
        .unwrap()
        .events
        .push_back(upsert(xid, 1, 4, 1));
    fixture.adapter.poll(&mut fixture.model).expect("poll");

    let surface = fixture.model.surface(window.surface).expect("surface");
    assert!(surface.revision > first);
    let source = fixture
        .adapter
        .source(window.surface, surface.revision)
        .expect("source");
    assert_eq!((source.width, source.height, source.stride), (4, 1, 16));
}

#[test]
fn admission_is_decided_at_the_listener_for_each_peer_generation() {
    let directory = tempfile::tempdir().expect("temp dir");

    let (config, mut adapter, backend) = listener_fixture(directory.path(), 3, 99, 3, 99);
    let stream = UnixStream::connect(config.socket_path()).expect("connect");
    adapter.poll(&mut SessionModel::new(1)).expect("poll");
    assert_eq!(
        backend.lock().unwrap().adopted_roles,
        vec![ROLE_APPLICATION],
        "a peer carrying this login and endpoint generation was not adopted"
    );
    drop(stream);
    let _ = adapter;

    let (config, mut adapter, backend) = listener_fixture(directory.path(), 3, 99, 3, 98);
    UnixStream::connect(config.socket_path()).expect("connect");
    let mut model = SessionModel::new(1);
    adapter.poll(&mut model).expect("poll");
    assert!(
        backend.lock().unwrap().adopted_roles.is_empty(),
        "a peer from another endpoint generation was adopted"
    );
    assert!(model.windows().is_empty());

    let (config, mut adapter, backend) = listener_fixture(directory.path(), 3, 99, 4, 99);
    UnixStream::connect(config.socket_path()).expect("connect");
    let mut model = SessionModel::new(1);
    adapter.poll(&mut model).expect("poll");
    assert!(
        backend.lock().unwrap().adopted_roles.is_empty(),
        "a peer from another login generation was adopted"
    );
    assert!(model.windows().is_empty());
}

fn listener_fixture(
    root: &Path,
    config_login: u64,
    config_endpoint: u64,
    peer_login: u64,
    peer_endpoint: u64,
) -> (X11Config, X11Adapter, Arc<Mutex<BackendState>>) {
    let directory = root.join(format!(
        "display-{config_login}-{config_endpoint}-{peer_login}-{peer_endpoint}"
    ));
    fs::create_dir_all(&directory).expect("display dir");
    let config = config(&directory);
    let config = X11Config {
        login_generation: config_login,
        endpoint_generation: config_endpoint,
        ..config
    };
    write_process_fixture(&config, peer_login, peer_endpoint);
    let backend = Arc::new(Mutex::new(BackendState::default()));
    let facts = Arc::new(Mutex::new(FactsState::default()));
    let mut model = SessionModel::new(1);
    let adapter = X11Adapter::start_with_components(
        config.clone(),
        &mut model,
        Box::new(FakeBackend(backend.clone())),
        Box::new(FakeFacts(facts)),
    )
    .expect("adapter");
    (config, adapter, backend)
}

fn write_process_fixture(config: &X11Config, login_generation: u64, endpoint_generation: u64) {
    let pid = std::process::id();
    let process = config.proc_root.join(pid.to_string());
    fs::create_dir_all(&process).expect("process dir");
    fs::write(
        process.join("status"),
        format!("Uid:\t{0}\t{0}\t{0}\t{0}\n", config.session_uid),
    )
    .expect("status");
    fs::write(
        process.join("cgroup"),
        format!(
            "0::/user.slice/user-{}.slice/session-7.scope\n",
            config.session_uid
        ),
    )
    .expect("cgroup");
    fs::write(
        process.join("environ"),
        format!(
            "LUWE_LOGIN_GENERATION={login_generation}\0LUWE_COMPOSITOR_ENDPOINT_GENERATION={endpoint_generation}\0"
        ),
    )
    .expect("environ");
}

fn window_request(
    request_kind: u32,
    requested_state: u32,
    state_mask: u32,
    xid: u32,
    generation: u64,
) -> BackendEvent {
    BackendEvent::WindowRequest {
        request_kind,
        requested_state,
        state_mask,
        instance_generation: 1,
        request_id: 10,
        window_generation: generation,
        expected_state_version: 0,
        xid,
        x: 10,
        y: 20,
        width: 4,
        height: 4,
    }
}

#[test]
fn edge_window_captures_only_its_visible_region() {
    let mut fixture = fixture();
    let xid = 0x80_0000;
    fixture
        .facts
        .lock()
        .unwrap()
        .pixels
        .insert(xid, (32, vec![0x22; 32 * 32 * 4]));
    fixture
        .backend
        .lock()
        .unwrap()
        .events
        .push_back(upsert_at(xid, 1, 630, 470, 32, 32, 0, None));

    fixture.adapter.poll(&mut fixture.model).expect("poll");

    assert_eq!(
        fixture.facts.lock().unwrap().captures,
        vec![(xid, 0, 0, 10, 10)],
        "capture must stay inside the X root instead of reading across it"
    );
    let window = fixture.model.windows()[0].clone();
    let surface = fixture.model.surface(window.surface).expect("surface");
    let source = fixture
        .adapter
        .source(window.surface, surface.revision)
        .expect("source");
    assert_eq!((source.width, source.height), (32, 32));
    assert_eq!(source.bytes.len(), 32 * 32 * 4);
    assert_eq!(&source.bytes[..4], &[0x22; 4]);
}

#[test]
fn failed_capture_invalidates_the_source_and_recovery_updates_shape() {
    let mut fixture = fixture();
    let xid = 0x81_0000;
    fixture
        .facts
        .lock()
        .unwrap()
        .pixels
        .insert(xid, (2, vec![0x10; 2 * 2 * 4]));
    fixture
        .backend
        .lock()
        .unwrap()
        .events
        .push_back(upsert(xid, 1, 2, 2));
    fixture.adapter.poll(&mut fixture.model).expect("poll");
    let window = fixture.model.windows()[0].clone();
    let surface = fixture.model.surface(window.surface).expect("surface");
    let first_revision = surface.revision;
    assert!(fixture
        .adapter
        .source(window.surface, first_revision)
        .is_some());

    fixture.facts.lock().unwrap().fail_capture = true;
    fixture.adapter.poll(&mut fixture.model).expect("poll");
    assert!(
        fixture
            .adapter
            .source(window.surface, first_revision)
            .is_none(),
        "a failed capture left the old image current"
    );

    {
        let mut facts = fixture.facts.lock().unwrap();
        facts.fail_capture = false;
        facts.pixels.insert(xid, (4, vec![0x10; 16]));
    }
    fixture
        .backend
        .lock()
        .unwrap()
        .events
        .push_back(upsert(xid, 1, 4, 1));
    fixture.adapter.poll(&mut fixture.model).expect("poll");

    let surface = fixture.model.surface(window.surface).expect("surface");
    assert!(surface.revision > first_revision);
    let source = fixture
        .adapter
        .source(window.surface, surface.revision)
        .expect("recovered source");
    assert_eq!((source.width, source.height, source.stride), (4, 1, 16));
}

#[test]
fn transient_for_does_not_give_the_parent_ownership() {
    let mut fixture = fixture();
    let parent = 0x90_0000;
    let child = 0x90_0001;
    fixture
        .facts
        .lock()
        .unwrap()
        .pixels
        .insert(parent, (4, vec![0x30; 4 * 4 * 4]));
    fixture
        .facts
        .lock()
        .unwrap()
        .pixels
        .insert(child, (4, vec![0x40; 4 * 4 * 4]));
    fixture
        .backend
        .lock()
        .unwrap()
        .events
        .push_back(upsert_at(parent, 1, 10, 20, 4, 4, 0, None));
    fixture.backend.lock().unwrap().events.push_back(upsert_at(
        child,
        1,
        20,
        30,
        4,
        4,
        1,
        Some((parent, 1)),
    ));
    fixture.adapter.poll(&mut fixture.model).expect("poll");
    let child_window = fixture
        .model
        .windows()
        .into_iter()
        .find(|window| window.geometry.x == 20)
        .expect("child");
    assert_eq!(child_window.parent, None);

    fixture
        .backend
        .lock()
        .unwrap()
        .events
        .push_back(BackendEvent::SurfaceDestroy {
            instance_generation: 1,
            surface: u64::from(parent),
            xid: parent,
            window_generation: 1,
        });
    fixture.adapter.poll(&mut fixture.model).expect("poll");

    let survivor = fixture.model.window(child_window.id).expect("child window");
    assert!(survivor.mapped);
    assert_eq!(
        fixture.model.hit_test(Point::new(22, 32)),
        Some(child_window.id)
    );
    let surface = fixture
        .model
        .surface(child_window.surface)
        .expect("surface");
    assert!(fixture
        .adapter
        .source(child_window.surface, surface.revision)
        .is_some());

    fixture
        .backend
        .lock()
        .unwrap()
        .events
        .push_back(BackendEvent::SurfaceDestroy {
            instance_generation: 1,
            surface: u64::from(child),
            xid: child,
            window_generation: 1,
        });
    fixture.adapter.poll(&mut fixture.model).expect("poll");
    assert!(fixture.model.windows().is_empty());
}

#[test]
fn x_stacking_drives_the_domain_stack_and_hit_test() {
    let mut fixture = fixture();
    let lower = 0xa0_0000;
    let upper = 0xa0_0001;
    for xid in [lower, upper] {
        fixture
            .facts
            .lock()
            .unwrap()
            .pixels
            .insert(xid, (4, vec![0x50; 4 * 4 * 4]));
    }
    fixture
        .backend
        .lock()
        .unwrap()
        .events
        .push_back(upsert_at(lower, 1, 10, 20, 4, 4, 0, None));
    fixture
        .backend
        .lock()
        .unwrap()
        .events
        .push_back(upsert_at(upper, 1, 10, 20, 4, 4, 1, None));
    fixture.adapter.poll(&mut fixture.model).expect("poll");
    let upper_window = fixture
        .model
        .stacking_order()
        .last()
        .copied()
        .expect("upper window");
    assert_eq!(
        fixture.model.hit_test(Point::new(11, 21)),
        Some(upper_window)
    );

    // The X server restacked the rows without changing geometry.
    fixture
        .backend
        .lock()
        .unwrap()
        .events
        .push_back(upsert_at(lower, 1, 10, 20, 4, 4, 1, None));
    fixture
        .backend
        .lock()
        .unwrap()
        .events
        .push_back(upsert_at(upper, 1, 10, 20, 4, 4, 0, None));
    fixture.adapter.poll(&mut fixture.model).expect("poll");
    let top = fixture
        .model
        .stacking_order()
        .last()
        .copied()
        .expect("top window");
    assert_ne!(top, upper_window);
    assert_eq!(fixture.model.hit_test(Point::new(11, 21)), Some(top));
}

#[test]
fn ewmh_actions_map_to_abi_action_semantics_or_are_rejected() {
    let mut fixture = fixture();
    let xid = 0xb0_0000;
    fixture
        .facts
        .lock()
        .unwrap()
        .pixels
        .insert(xid, (4, vec![0x60; 4 * 4 * 4]));
    fixture.adapter.poll(&mut fixture.model).expect("poll");

    for (action, mask) in [(1, 8), (2, 8), (0, 4), (1, 1 | 2)] {
        fixture
            .backend
            .lock()
            .unwrap()
            .events
            .push_back(window_request(
                REQUEST_KIND_EWMH_STATE,
                action,
                mask,
                xid,
                1,
            ));
    }
    fixture.adapter.poll(&mut fixture.model).expect("poll");
    let resolutions = fixture.backend.lock().unwrap().resolutions.clone();
    assert_eq!(resolutions.len(), 4);
    for resolution in &resolutions {
        assert_eq!(resolution.decision, DECISION_ACCEPT);
        // A zero state_mask selects the request's own remove/add/toggle
        // action; a non-zero mask would be a target bitmap.
        assert_eq!(resolution.state_mask, 0);
    }

    fixture.backend.lock().unwrap().resolutions.clear();
    for (action, mask) in [(3, 8), (1, 0), (1, 0x40)] {
        fixture
            .backend
            .lock()
            .unwrap()
            .events
            .push_back(window_request(
                REQUEST_KIND_EWMH_STATE,
                action,
                mask,
                xid,
                1,
            ));
    }
    fixture.adapter.poll(&mut fixture.model).expect("poll");
    let resolutions = fixture.backend.lock().unwrap().resolutions.clone();
    assert_eq!(resolutions.len(), 3);
    for resolution in &resolutions {
        assert_eq!(resolution.decision, DECISION_REJECT);
    }
}

#[test]
fn stale_requests_and_stale_closes_have_no_effect() {
    let mut fixture = fixture();
    let xid = 0xc0_0000;
    fixture
        .facts
        .lock()
        .unwrap()
        .pixels
        .insert(xid, (4, vec![0x70; 4 * 4 * 4]));
    fixture
        .backend
        .lock()
        .unwrap()
        .events
        .push_back(upsert(xid, 7, 4, 4));
    fixture.adapter.poll(&mut fixture.model).expect("poll");
    let window = fixture.model.windows()[0].clone();
    let focus = fixture.model.keyboard_focus();

    fixture
        .backend
        .lock()
        .unwrap()
        .events
        .push_back(window_request(REQUEST_KIND_CONFIGURE, 0, 0, xid, 8));
    fixture
        .backend
        .lock()
        .unwrap()
        .events
        .push_back(window_request(REQUEST_KIND_ACTIVATE, 0, 0, xid, 8));
    fixture.adapter.poll(&mut fixture.model).expect("poll");
    let resolutions = fixture.backend.lock().unwrap().resolutions.clone();
    assert_eq!(resolutions[0].decision, DECISION_ACCEPT);
    assert_eq!(resolutions[1].decision, DECISION_REJECT);
    assert_eq!(
        fixture.model.window(window.id).expect("window").geometry,
        Rect::new(10, 20, 4, 4),
        "a stale configure changed the model"
    );
    assert_eq!(fixture.model.keyboard_focus(), focus);

    fixture
        .backend
        .lock()
        .unwrap()
        .events
        .push_back(BackendEvent::WindowCloseRequest {
            protocol: 1,
            instance_generation: 1,
            request_id: 11,
            window_generation: 8,
            xid,
            monotonic_ns: 0,
        });
    fixture.adapter.poll(&mut fixture.model).expect("poll");
    assert!(fixture.facts.lock().unwrap().closes.is_empty());

    // A new XID generation must resend focus for the same XID.
    fixture
        .facts
        .lock()
        .unwrap()
        .pixels
        .insert(xid, (4, vec![0x71; 4 * 4 * 4]));
    fixture
        .backend
        .lock()
        .unwrap()
        .events
        .push_back(upsert(xid, 8, 4, 4));
    fixture.adapter.poll(&mut fixture.model).expect("poll");
    let focus = fixture.facts.lock().unwrap().focus.clone();
    assert!(focus.contains(&Some((xid, 7))));
    assert!(focus.contains(&Some((xid, 8))));
}

#[test]
fn wayland_and_x11_windows_share_one_model_with_independent_lifetimes() {
    let mut fixture = fixture();
    let client = fixture.model.begin_client(9, geteuid().as_raw());
    let surface = fixture.model.create_surface(client).expect("surface");
    let wayland = fixture
        .model
        .create_window(surface, None, None)
        .expect("window");
    fixture
        .model
        .map_window(wayland, Rect::new(0, 0, 8, 8))
        .expect("map");

    let xid = 0xd0_0000;
    fixture
        .facts
        .lock()
        .unwrap()
        .pixels
        .insert(xid, (4, vec![0x80; 4 * 4 * 4]));
    fixture
        .backend
        .lock()
        .unwrap()
        .events
        .push_back(upsert(xid, 1, 4, 4));
    fixture.adapter.poll(&mut fixture.model).expect("poll");

    let x11 = fixture
        .model
        .windows()
        .into_iter()
        .find(|window| window.id != wayland)
        .expect("x11 window");
    assert!(fixture.model.window(wayland).is_some());
    assert!(fixture.model.window(x11.id).is_some());
    assert_ne!(
        fixture.model.surface_of_window(wayland),
        fixture.model.surface_of_window(x11.id)
    );

    fixture
        .backend
        .lock()
        .unwrap()
        .events
        .push_back(BackendEvent::SurfaceHide {
            instance_generation: 1,
            surface: u64::from(xid),
            xid,
            window_generation: 1,
        });
    fixture.adapter.poll(&mut fixture.model).expect("poll");
    assert!(!fixture.model.window(x11.id).expect("x11").mapped);
    assert!(fixture.model.window(wayland).expect("wayland").mapped);

    let _ = fixture.model.end_client(client);
    assert!(fixture.model.window(wayland).is_none());
    assert!(fixture.model.window(x11.id).is_some());
}

#[test]
fn a_window_outside_the_x_root_drops_its_source_until_visible_again() {
    let mut fixture = fixture();
    let xid = 0x83_0000;
    fixture
        .facts
        .lock()
        .unwrap()
        .pixels
        .insert(xid, (2, vec![0x11; 16]));
    fixture
        .backend
        .lock()
        .unwrap()
        .events
        .push_back(upsert_at(xid, 1, 10, 20, 2, 2, 0, None));
    fixture.adapter.poll(&mut fixture.model).expect("poll");
    let window = fixture.model.windows()[0].clone();
    let revision = fixture
        .model
        .surface(window.surface)
        .expect("surface")
        .revision;
    assert!(fixture.adapter.source(window.surface, revision).is_some());

    fixture
        .facts
        .lock()
        .unwrap()
        .pixels
        .insert(xid, (2, vec![0x22; 16]));
    fixture
        .backend
        .lock()
        .unwrap()
        .events
        .push_back(upsert_at(xid, 1, 700, 20, 2, 2, 0, None));
    fixture.adapter.poll(&mut fixture.model).expect("poll");
    assert_eq!(
        fixture.model.window(window.id).expect("window").geometry.x,
        700
    );
    assert!(
        fixture.adapter.source(window.surface, revision).is_none(),
        "an older capture stayed current after the window left the X root"
    );

    fixture
        .facts
        .lock()
        .unwrap()
        .pixels
        .insert(xid, (2, vec![0x33; 16]));
    fixture
        .backend
        .lock()
        .unwrap()
        .events
        .push_back(upsert_at(xid, 1, 10, 20, 2, 2, 0, None));
    fixture.adapter.poll(&mut fixture.model).expect("poll");
    let restored = fixture
        .model
        .surface(window.surface)
        .expect("surface")
        .revision;
    assert!(restored > revision);
    let source = fixture
        .adapter
        .source(window.surface, restored)
        .expect("restored source");
    assert_eq!(source.bytes, &[0x33; 16]);
}

#[test]
fn input_queue_limit_keeps_every_key_transition_in_order() {
    let mut fixture = fixture();
    let xid = 0x84_0000;
    fixture
        .backend
        .lock()
        .unwrap()
        .events
        .push_back(upsert(xid, 1, 4, 4));
    fixture.adapter.poll(&mut fixture.model).expect("poll");
    {
        let mut backend = fixture.backend.lock().unwrap();
        backend.injected.clear();
        backend.delivered.clear();
        backend.queue.clear();
        backend.capacity = Some(2);
    }
    for keycode in [38, 39, 40, 41] {
        fixture.adapter.key(&fixture.model, keycode, true);
    }
    fixture.adapter.poll(&mut fixture.model).expect("poll");
    assert_eq!(fixture.backend.lock().unwrap().queue.len(), 2);
    for _ in 0..4 {
        fixture.adapter.poll(&mut fixture.model).expect("poll");
    }
    let delivered: Vec<(u32, bool)> = fixture
        .backend
        .lock()
        .unwrap()
        .delivered
        .iter()
        .filter_map(|input| match input {
            InjectInput::Key {
                keycode, pressed, ..
            } => Some((*keycode, *pressed)),
            _ => None,
        })
        .collect();
    assert_eq!(
        delivered,
        vec![(38, true), (39, true), (40, true), (41, true)],
        "key transitions were dropped or reordered at the queue limit"
    );
}

#[test]
fn releases_for_injected_presses_still_reach_x_after_switching_to_wayland() {
    let mut fixture = fixture();
    let xid = 0x85_0000;
    fixture
        .backend
        .lock()
        .unwrap()
        .events
        .push_back(upsert_at(xid, 1, 10, 20, 8, 8, 0, None));
    fixture.adapter.poll(&mut fixture.model).expect("poll");
    let x_window = fixture.model.windows()[0].clone();
    fixture
        .adapter
        .pointer_motion(&fixture.model, Some(x_window.id), Point::new(13, 24));
    fixture
        .adapter
        .pointer_button(&fixture.model, Some(x_window.id), Some(1), true);
    fixture.adapter.key(&fixture.model, 38, true);
    fixture.adapter.poll(&mut fixture.model).expect("poll");

    let client = fixture.model.begin_client(9, geteuid().as_raw());
    let surface = fixture.model.create_surface(client).expect("surface");
    let wayland = fixture
        .model
        .create_window(surface, None, None)
        .expect("wayland");
    fixture
        .model
        .map_window(wayland, Rect::new(0, 0, 10, 10))
        .expect("map");
    fixture
        .model
        .set_keyboard_focus(Some(wayland))
        .expect("focus wayland");

    fixture
        .adapter
        .pointer_motion(&fixture.model, Some(wayland), Point::new(5, 5));
    fixture
        .adapter
        .pointer_button(&fixture.model, Some(wayland), Some(1), false);
    fixture.adapter.key(&fixture.model, 38, false);
    fixture.adapter.poll(&mut fixture.model).expect("poll");
    fixture.adapter.poll(&mut fixture.model).expect("poll");

    let delivered = fixture.backend.lock().unwrap().delivered.clone();
    let position = delivered
        .iter()
        .rposition(|input| {
            matches!(
                input,
                InjectInput::Button {
                    button: 1,
                    pressed: true,
                    ..
                }
            )
        })
        .expect("button press was delivered");
    assert!(
        delivered[position + 1..].iter().any(|input| matches!(
            input,
            InjectInput::Button {
                button: 1,
                pressed: false,
                ..
            }
        )),
        "button release was left in X after switching to Wayland"
    );
    let key_press = delivered
        .iter()
        .rposition(|input| {
            matches!(
                input,
                InjectInput::Key {
                    keycode: 38,
                    pressed: true,
                    ..
                }
            )
        })
        .expect("key press was delivered");
    assert!(
        delivered[key_press + 1..].iter().any(|input| matches!(
            input,
            InjectInput::Key {
                keycode: 38,
                pressed: false,
                ..
            }
        )),
        "key release was left in X after switching to Wayland"
    );
    let releases = fixture.facts.lock().unwrap();
    assert_eq!(
        releases.button_releases,
        vec![(xid, 1, Point::new(13, 24), Point::new(3, 4))],
        "the original X window did not observe a paired button release"
    );
    assert_eq!(
        releases.key_releases,
        vec![(xid, 38)],
        "the original X focus did not observe a paired key release"
    );
    drop(releases);

    let before = fixture.backend.lock().unwrap().injected.len();
    fixture
        .adapter
        .pointer_button(&fixture.model, Some(wayland), Some(1), true);
    fixture.adapter.key(&fixture.model, 39, true);
    fixture.adapter.poll(&mut fixture.model).expect("poll");
    assert_eq!(
        fixture.backend.lock().unwrap().injected.len(),
        before,
        "new Wayland input was injected into X"
    );
}

#[test]
fn replacement_generation_drops_the_stale_close_and_old_pixels() {
    let mut fixture = fixture();
    let xid = 0x86_0000;
    fixture.facts.lock().unwrap().properties.insert(
        xid,
        WindowProperties {
            declares_delete_window: true,
            ..WindowProperties::default()
        },
    );
    fixture
        .facts
        .lock()
        .unwrap()
        .pixels
        .insert(xid, (2, vec![0x10; 16]));
    fixture
        .backend
        .lock()
        .unwrap()
        .events
        .push_back(upsert(xid, 1, 2, 2));
    fixture.adapter.poll(&mut fixture.model).expect("poll");
    let old = fixture.model.windows()[0].clone();
    let old_revision = fixture
        .model
        .surface(old.surface)
        .expect("surface")
        .revision;
    assert!(fixture.adapter.source(old.surface, old_revision).is_some());

    fixture
        .facts
        .lock()
        .unwrap()
        .pixels
        .insert(xid, (2, vec![0x20; 16]));
    {
        let mut backend = fixture.backend.lock().unwrap();
        backend.events.push_back(BackendEvent::WindowCloseRequest {
            protocol: 1,
            instance_generation: 1,
            request_id: 20,
            window_generation: 1,
            xid,
            monotonic_ns: 0,
        });
        backend.events.push_back(BackendEvent::SurfaceDestroy {
            instance_generation: 1,
            surface: u64::from(xid),
            xid,
            window_generation: 1,
        });
        backend.events.push_back(upsert(xid, 2, 2, 2));
    }
    fixture.adapter.poll(&mut fixture.model).expect("poll");

    assert!(
        fixture.facts.lock().unwrap().closes.is_empty(),
        "close for the old generation reached the replacement window"
    );
    assert!(
        fixture.adapter.source(old.surface, old_revision).is_none(),
        "old generation pixels were not cleared"
    );
    let windows = fixture.model.windows();
    assert_eq!(windows.len(), 1);
    let new = windows[0].clone();
    assert_ne!(new.id, old.id);
    let new_surface = fixture.model.surface(new.surface).expect("surface");
    let source = fixture
        .adapter
        .source(new.surface, new_surface.revision)
        .expect("source");
    assert_eq!(source.bytes, &[0x20; 16]);

    fixture
        .backend
        .lock()
        .unwrap()
        .events
        .push_back(BackendEvent::WindowCloseRequest {
            protocol: 1,
            instance_generation: 1,
            request_id: 21,
            window_generation: 2,
            xid,
            monotonic_ns: 0,
        });
    fixture.adapter.poll(&mut fixture.model).expect("poll");
    assert_eq!(fixture.facts.lock().unwrap().closes, vec![(xid, true)]);
}

#[test]
fn rejected_resolution_has_no_side_effects() {
    let mut fixture = fixture();
    let first = 0x87_0000;
    let second = 0x87_0001;
    fixture
        .backend
        .lock()
        .unwrap()
        .events
        .push_back(upsert_at(first, 1, 10, 20, 4, 4, 0, None));
    fixture
        .backend
        .lock()
        .unwrap()
        .events
        .push_back(upsert_at(second, 1, 30, 40, 4, 4, 1, None));
    fixture.adapter.poll(&mut fixture.model).expect("poll");
    let windows = fixture.model.windows();
    fixture
        .model
        .set_keyboard_focus(Some(windows[0].id))
        .expect("focus");
    {
        let mut backend = fixture.backend.lock().unwrap();
        backend.resolution_status = crate::backend::STATUS_V2_STALE;
        backend
            .events
            .push_back(window_request(REQUEST_KIND_CONFIGURE, 0, 0, first, 1));
        backend
            .events
            .push_back(window_request(REQUEST_KIND_ACTIVATE, 0, 0, second, 1));
    }
    fixture.adapter.poll(&mut fixture.model).expect("poll");

    assert_eq!(
        fixture
            .model
            .window(windows[0].id)
            .expect("window")
            .geometry,
        Rect::new(10, 20, 4, 4)
    );
    assert_eq!(fixture.model.keyboard_focus(), Some(windows[0].id));
    let resolutions = fixture.backend.lock().unwrap().resolutions.clone();
    assert_eq!(resolutions.len(), 2);
}

#[test]
fn a_move_after_capture_drops_the_source_before_composition() {
    let mut fixture = fixture();
    let xid = 0x87_0000;
    fixture
        .facts
        .lock()
        .unwrap()
        .pixels
        .insert(xid, (4, vec![0x33; 4 * 4 * 4]));
    fixture
        .backend
        .lock()
        .unwrap()
        .events
        .push_back(upsert_at(xid, 1, 0, 0, 4, 4, 0, None));
    fixture.adapter.poll(&mut fixture.model).expect("poll");
    let window = fixture.model.windows()[0].clone();
    let surface = fixture.model.surface(window.surface).expect("surface");
    assert!(fixture
        .adapter
        .source(window.surface, surface.revision)
        .is_some());

    // The move arrives while the capture is taken, so the final settle of
    // the same poll sees new geometry; this round must not expose the old
    // pixels to composition.
    fixture.facts.lock().unwrap().capture_effect = Some(upsert_at(xid, 1, 640, 0, 4, 4, 0, None));
    fixture.adapter.poll(&mut fixture.model).expect("poll");

    let revision = fixture
        .model
        .surface(window.surface)
        .expect("surface")
        .revision;
    assert!(
        fixture.adapter.source(window.surface, revision).is_none(),
        "pixels from the old geometry stayed current after the move"
    );
}

#[test]
fn a_close_sent_first_does_not_reuse_a_later_generation() {
    let mut fixture = fixture();
    let first = 0x88_0000;
    let second = 0x88_0001;
    for xid in [first, second] {
        fixture.facts.lock().unwrap().properties.insert(
            xid,
            WindowProperties {
                declares_delete_window: true,
                ..WindowProperties::default()
            },
        );
    }
    fixture
        .facts
        .lock()
        .unwrap()
        .pixels
        .insert(second, (2, vec![0x22; 16]));
    fixture
        .backend
        .lock()
        .unwrap()
        .events
        .push_back(upsert_at(first, 1, 10, 20, 2, 2, 0, None));
    fixture
        .backend
        .lock()
        .unwrap()
        .events
        .push_back(upsert_at(second, 1, 20, 20, 2, 2, 0, None));
    fixture.adapter.poll(&mut fixture.model).expect("poll");
    let old_second = fixture
        .model
        .windows()
        .into_iter()
        .find(|window| window.geometry.x == 20)
        .expect("second window")
        .clone();
    let old_revision = fixture
        .model
        .surface(old_second.surface)
        .expect("surface")
        .revision;

    fixture
        .facts
        .lock()
        .unwrap()
        .pixels
        .insert(second, (2, vec![0x44; 16]));
    fixture.facts.lock().unwrap().close_effects.insert(
        first,
        vec![
            BackendEvent::SurfaceDestroy {
                instance_generation: 1,
                surface: u64::from(second),
                xid: second,
                window_generation: 1,
            },
            upsert_at(second, 2, 20, 20, 2, 2, 0, None),
        ],
    );
    {
        let mut backend = fixture.backend.lock().unwrap();
        backend.events.push_back(BackendEvent::WindowCloseRequest {
            protocol: 1,
            instance_generation: 1,
            request_id: 30,
            window_generation: 1,
            xid: first,
            monotonic_ns: 0,
        });
        backend.events.push_back(BackendEvent::WindowCloseRequest {
            protocol: 1,
            instance_generation: 1,
            request_id: 31,
            window_generation: 1,
            xid: second,
            monotonic_ns: 0,
        });
    }
    fixture.adapter.poll(&mut fixture.model).expect("poll");

    assert_eq!(
        fixture.facts.lock().unwrap().closes,
        vec![(first, true)],
        "a later close was sent against a generation replaced mid-batch"
    );
    assert!(
        fixture
            .adapter
            .source(old_second.surface, old_revision)
            .is_none(),
        "the old surface's actual revision still served pixels"
    );
    let new_pixels = fixture.model.windows().into_iter().any(|window| {
        let revision = fixture
            .model
            .surface(window.surface)
            .map(|surface| surface.revision)
            .unwrap_or(0);
        fixture
            .adapter
            .source(window.surface, revision)
            .is_some_and(|source| source.bytes == [0x44; 16])
    });
    assert!(new_pixels, "the replacement generation was not recaptured");
}

#[test]
fn pending_press_keeps_the_latest_domain_pointer_across_a_full_queue_and_restack() {
    let mut fixture = fixture();
    let bottom = 0x89_0000;
    let top = 0x89_0001;
    let other = 0x89_0002;
    for xid in [bottom, top, other] {
        fixture
            .facts
            .lock()
            .unwrap()
            .pixels
            .insert(xid, (8, vec![0x77; 8 * 8 * 4]));
    }
    {
        let mut backend = fixture.backend.lock().unwrap();
        backend
            .events
            .push_back(upsert_at(bottom, 1, 0, 0, 8, 8, 0, None));
        backend
            .events
            .push_back(upsert_at(top, 1, 0, 0, 8, 8, 1, None));
        backend
            .events
            .push_back(upsert_at(other, 1, 20, 20, 8, 8, 0, None));
    }
    fixture.adapter.poll(&mut fixture.model).expect("poll");
    let initial = fixture.model.stacking_order().to_vec();
    assert_eq!(initial.len(), 3);
    let old_top = initial[2];
    let other_window = fixture
        .model
        .windows()
        .into_iter()
        .find(|window| window.geometry.x == 20)
        .expect("other window")
        .id;
    let p = Point::new(1, 1);
    let q = Point::new(22, 22);

    fixture
        .adapter
        .pointer_motion(&fixture.model, Some(old_top), p);
    fixture
        .adapter
        .pointer_button(&fixture.model, Some(old_top), Some(1), true);
    // The SDK has already moved to Q on the non-overlapping window; the old
    // press is still pending from P.
    let _ = fixture.model.pointer_motion(q);
    fixture
        .adapter
        .pointer_motion(&fixture.model, Some(other_window), q);

    fixture.backend.lock().unwrap().capacity = Some(1);
    assert!(fixture.adapter.flush_pending_input(&mut fixture.model));
    assert_eq!(
        fixture.backend.lock().unwrap().queue.len(),
        1,
        "the first input did not fill the seat queue"
    );
    assert!(
        fixture.adapter.pending_input.iter().any(|pending| matches!(
            pending.input,
            InjectInput::Button {
                button: 1,
                pressed: true,
                ..
            }
        )),
        "the press was not retained behind INJECT_LIMIT"
    );

    {
        let mut backend = fixture.backend.lock().unwrap();
        backend
            .events
            .push_back(upsert_at(bottom, 1, 0, 0, 8, 8, 1, None));
        backend
            .events
            .push_back(upsert_at(top, 1, 0, 0, 8, 8, 0, None));
    }
    fixture.adapter.poll(&mut fixture.model).expect("poll");

    assert_eq!(
        fixture.model.hit_test(q),
        Some(other_window),
        "the latest domain pointer was overwritten by the stale press"
    );
    assert_eq!(fixture.model.pointer_focus(), Some(other_window));
    assert_eq!(fixture.model.keyboard_focus(), Some(other_window));
    let injected = fixture.backend.lock().unwrap().injected.clone();
    assert!(
        !injected.iter().any(|input| matches!(
            input,
            InjectInput::Button {
                button: 1,
                pressed: true,
                ..
            }
        )),
        "the stale press was replayed against a later target"
    );
    let surface = fixture
        .model
        .surface(fixture.model.window(other_window).expect("window").surface)
        .expect("other surface");
    assert!(fixture
        .adapter
        .source(
            fixture.model.window(other_window).expect("window").surface,
            surface.revision
        )
        .is_some_and(|source| source.bytes.iter().all(|byte| *byte == 0x77)));

    fixture.backend.lock().unwrap().capacity = None;
    fixture
        .adapter
        .pointer_motion(&fixture.model, Some(other_window), q);
    fixture
        .adapter
        .pointer_button(&fixture.model, Some(other_window), Some(1), true);
    fixture.adapter.poll(&mut fixture.model).expect("poll");
    assert!(
        fixture
            .backend
            .lock()
            .unwrap()
            .injected
            .iter()
            .any(|input| matches!(
                input,
                InjectInput::Button {
                    button: 1,
                    pressed: true,
                    ..
                }
            )),
        "input decided on the latest target was not delivered"
    );
}
