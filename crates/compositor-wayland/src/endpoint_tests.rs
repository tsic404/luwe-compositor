//! Protocol-level checks of the native Wayland endpoint against a real client
//! library: admission attribution, window mapping, focus, hit testing,
//! disconnect cleanup and endpoint isolation.

use std::collections::HashSet;
use std::fs;
use std::os::fd::AsFd;
use std::os::unix::fs::FileExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use compositor_core::{FrameSources, Point, Rect, Region, WindowId};
use nix::poll::{poll, PollFd, PollFlags, PollTimeout};
use wayland_client::globals::{registry_queue_init, GlobalListContents};
use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_keyboard, wl_output, wl_pointer, wl_region, wl_registry, wl_seat,
    wl_shm, wl_shm_pool, wl_surface, wl_touch,
};
use wayland_client::{Connection, Dispatch, QueueHandle};
use wayland_protocols::xdg::shell::client::{
    xdg_popup, xdg_positioner, xdg_surface, xdg_toplevel, xdg_wm_base,
};

use crate::endpoint::{Endpoint, EndpointConfig};
use crate::protocols::EndpointState;

const WINDOW_WIDTH: i32 = 64;
const WINDOW_HEIGHT: i32 = 48;

#[derive(Clone, Default)]
struct RegionScript {
    add: (i32, i32, i32, i32),
    subtract: Option<(i32, i32, i32, i32)>,
}

#[derive(Clone)]
struct Script {
    auto_ack: bool,
    bogus_ack: bool,
    region: Option<RegionScript>,
    exercise_extra: bool,
}

impl Default for Script {
    fn default() -> Self {
        Script {
            auto_ack: true,
            bogus_ack: false,
            region: None,
            exercise_extra: false,
        }
    }
}

struct ClientState {
    keyboard_entered: Arc<AtomicBool>,
    keyboard_left: Arc<AtomicBool>,
    configure_serial: Option<u32>,
    auto_ack: bool,
    bogus_ack: bool,
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for ClientState {
    fn event(
        _state: &mut Self,
        _proxy: &wl_registry::WlRegistry,
        _event: wl_registry::Event,
        _data: &GlobalListContents,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_compositor::WlCompositor, ()> for ClientState {
    fn event(
        _state: &mut Self,
        _proxy: &wl_compositor::WlCompositor,
        _event: wl_compositor::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_surface::WlSurface, ()> for ClientState {
    fn event(
        _state: &mut Self,
        _proxy: &wl_surface::WlSurface,
        _event: wl_surface::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_region::WlRegion, ()> for ClientState {
    fn event(
        _state: &mut Self,
        _proxy: &wl_region::WlRegion,
        _event: wl_region::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_shm::WlShm, ()> for ClientState {
    fn event(
        _state: &mut Self,
        _proxy: &wl_shm::WlShm,
        _event: wl_shm::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_shm_pool::WlShmPool, ()> for ClientState {
    fn event(
        _state: &mut Self,
        _proxy: &wl_shm_pool::WlShmPool,
        _event: wl_shm_pool::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_buffer::WlBuffer, ()> for ClientState {
    fn event(
        _state: &mut Self,
        _proxy: &wl_buffer::WlBuffer,
        _event: wl_buffer::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_touch::WlTouch, ()> for ClientState {
    fn event(
        _state: &mut Self,
        _proxy: &wl_touch::WlTouch,
        _event: wl_touch::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for ClientState {
    fn event(
        _state: &mut Self,
        _proxy: &wl_seat::WlSeat,
        _event: wl_seat::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for ClientState {
    fn event(
        _state: &mut Self,
        _proxy: &wl_pointer::WlPointer,
        _event: wl_pointer::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for ClientState {
    fn event(
        state: &mut Self,
        _proxy: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_keyboard::Event::Enter { .. } => {
                state.keyboard_entered.store(true, Ordering::SeqCst);
            }
            wl_keyboard::Event::Leave { .. } => {
                state.keyboard_left.store(true, Ordering::SeqCst);
            }
            _ => {}
        }
    }
}

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for ClientState {
    fn event(
        _state: &mut Self,
        proxy: &xdg_wm_base::XdgWmBase,
        event: xdg_wm_base::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            proxy.pong(serial);
        }
    }
}

impl Dispatch<xdg_surface::XdgSurface, ()> for ClientState {
    fn event(
        state: &mut Self,
        proxy: &xdg_surface::XdgSurface,
        event: xdg_surface::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            state.configure_serial = Some(serial);
            if state.auto_ack {
                proxy.ack_configure(serial);
            }
            if state.bogus_ack {
                proxy.ack_configure(serial.wrapping_add(4242));
            }
        }
    }
}

impl Dispatch<xdg_toplevel::XdgToplevel, ()> for ClientState {
    fn event(
        _state: &mut Self,
        _proxy: &xdg_toplevel::XdgToplevel,
        _event: xdg_toplevel::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<xdg_popup::XdgPopup, ()> for ClientState {
    fn event(
        _state: &mut Self,
        _proxy: &xdg_popup::XdgPopup,
        _event: xdg_popup::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<xdg_positioner::XdgPositioner, ()> for ClientState {
    fn event(
        _state: &mut Self,
        _proxy: &xdg_positioner::XdgPositioner,
        _event: xdg_positioner::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

/// Open one toplevel window, map it and wait for a shutdown signal.
fn run_window_client(
    socket: PathBuf,
    app_id: &str,
    script: Script,
    signals: (Arc<AtomicBool>, Arc<AtomicBool>),
    quit: Receiver<()>,
) -> Result<(), String> {
    let stream = UnixStream::connect(&socket).map_err(|error| format!("connect: {error}"))?;
    let conn = Connection::from_socket(stream).map_err(|error| format!("backend: {error}"))?;
    let mut state = ClientState {
        keyboard_entered: signals.0.clone(),
        keyboard_left: signals.1.clone(),
        configure_serial: None,
        auto_ack: script.auto_ack,
        bogus_ack: script.bogus_ack,
    };
    let (globals, mut queue) =
        registry_queue_init::<ClientState>(&conn).map_err(|error| error.to_string())?;
    let qh = queue.handle();
    let compositor: wl_compositor::WlCompositor = globals
        .bind(&qh, 1..=4, ())
        .map_err(|error| error.to_string())?;
    let shm: wl_shm::WlShm = globals
        .bind(&qh, 1..=1, ())
        .map_err(|error| error.to_string())?;
    let wm_base: xdg_wm_base::XdgWmBase = globals
        .bind(&qh, 1..=2, ())
        .map_err(|error| error.to_string())?;
    let seat: wl_seat::WlSeat = globals
        .bind(&qh, 1..=4, ())
        .map_err(|error| error.to_string())?;
    let keyboard = seat.get_keyboard(&qh, ());
    let _pointer = seat.get_pointer(&qh, ());

    let surface = compositor.create_surface(&qh, ());
    let xdg = wm_base.get_xdg_surface(&surface, &qh, ());
    let toplevel = xdg.get_toplevel(&qh, ());
    toplevel.set_app_id(app_id.to_string());
    surface.commit();
    queue
        .roundtrip(&mut state)
        .map_err(|error| format!("configure: {error}"))?;

    if let Some(region_script) = &script.region {
        let region = compositor.create_region(&qh, ());
        let (x, y, width, height) = region_script.add;
        region.add(x, y, width, height);
        if let Some((sx, sy, sw, sh)) = region_script.subtract {
            region.subtract(sx, sy, sw, sh);
        }
        surface.set_input_region(Some(&region));
        region.destroy();
    }

    let file = tempfile::tempfile().map_err(|error| error.to_string())?;
    let stride = WINDOW_WIDTH * 4;
    let size = stride * WINDOW_HEIGHT;
    file.set_len(size as u64)
        .map_err(|error| error.to_string())?;
    let pool = shm.create_pool(file.as_fd(), size, &qh, ());
    let buffer = pool.create_buffer(
        0,
        WINDOW_WIDTH,
        WINDOW_HEIGHT,
        stride,
        wl_shm::Format::Xrgb8888,
        &qh,
        (),
    );
    surface.attach(Some(&buffer), 0, 0);
    surface.damage(0, 0, WINDOW_WIDTH, WINDOW_HEIGHT);
    surface.commit();
    let mapped = queue
        .roundtrip(&mut state)
        .map_err(|error| format!("map: {error}"))?;

    if script.exercise_extra {
        toplevel.set_title("protocol exercise".to_string());
        toplevel.set_parent(None);
        toplevel.set_maximized();
        toplevel.unset_maximized();
        toplevel.set_minimized();
        toplevel.set_fullscreen(None);
        toplevel.unset_fullscreen();
        surface.set_buffer_scale(1);
        surface.set_buffer_transform(wl_output::Transform::Normal);
        let opaque = compositor.create_region(&qh, ());
        opaque.add(0, 0, WINDOW_WIDTH, WINDOW_HEIGHT);
        surface.set_opaque_region(Some(&opaque));
        opaque.destroy();
        pool.resize(size + 4096);
        let pointer = seat.get_pointer(&qh, ());
        pointer.set_cursor(0, None, 0, 0);
        pointer.release();
        let _touch = seat.get_touch(&qh, ());
        keyboard.release();
        let positioner = wm_base.create_positioner(&qh, ());
        positioner.set_size(16, 16);
        positioner.set_anchor_rect(0, 0, 16, 16);
        let popup_surface = compositor.create_surface(&qh, ());
        let popup_xdg = wm_base.get_xdg_surface(&popup_surface, &qh, ());
        let _popup = popup_xdg.get_popup(Some(&xdg), &positioner, &qh, ());
        popup_surface.commit();
        let _ = queue.roundtrip(&mut state);
        popup_xdg.destroy();
        let _ = queue.roundtrip(&mut state);
        popup_surface.destroy();
        surface.destroy();
        buffer.destroy();
        pool.destroy();
        let _ = queue.roundtrip(&mut state);
        let _ = mapped;
        return Ok(());
    }

    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match quit.try_recv() {
            Ok(()) | Err(mpsc::TryRecvError::Disconnected) => break,
            Err(mpsc::TryRecvError::Empty) => {}
        }
        if Instant::now() >= deadline {
            break;
        }
        queue
            .roundtrip(&mut state)
            .map_err(|error| format!("wait: {error}"))?;
    }
    drop(queue);
    drop(globals);
    Ok(())
}

fn pump(endpoint: &mut Endpoint, state: &mut EndpointState) {
    let mut fds = [
        PollFd::new(endpoint.listener_fd(), PollFlags::POLLIN),
        PollFd::new(endpoint.display_fd(), PollFlags::POLLIN),
    ];
    let _ = poll(&mut fds, PollTimeout::from(10u16));
    endpoint.accept_pending(state).expect("accept endpoint");
    endpoint.dispatch(state).expect("dispatch endpoint");
}

fn run_until(
    endpoint: &mut Endpoint,
    state: &mut EndpointState,
    mut done: impl FnMut(&EndpointState) -> bool,
    timeout: Duration,
) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        pump(endpoint, state);
        if done(state) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
    }
}

fn write_peer_env(
    proc_root: &Path,
    login_generation: u64,
    endpoint_generation: u64,
    login_session: &str,
) {
    let pid = std::process::id();
    let dir = proc_root.join(pid.to_string());
    fs::create_dir_all(&dir).expect("create fake proc entry");
    let uid = nix::unistd::geteuid().as_raw();
    fs::write(
        dir.join("status"),
        format!("Name:\ttest\nUid:\t{uid}\t{uid}\t{uid}\t{uid}\n"),
    )
    .expect("write status");
    fs::write(
        dir.join("cgroup"),
        format!("0::/user.slice/user-{uid}.slice/{login_session}\n"),
    )
    .expect("write cgroup");
    let environ = format!(
        "PATH=/usr/bin\0LUWE_LOGIN_GENERATION={login_generation}\0LUWE_COMPOSITOR_ENDPOINT_GENERATION={endpoint_generation}\0"
    );
    fs::write(dir.join("environ"), environ).expect("write environ");
}

fn bind_with_session(
    path: &Path,
    login_session: &str,
) -> (Endpoint, EndpointState, tempfile::TempDir) {
    let proc_root = tempfile::tempdir().expect("proc root");
    let (endpoint, state) = Endpoint::bind_with_proc_root(
        EndpointConfig {
            socket_path: path.to_path_buf(),
            login_generation: 1,
            login_session: login_session.to_string(),
            session_uid: nix::unistd::geteuid().as_raw(),
        },
        proc_root.path().to_path_buf(),
    )
    .expect("endpoint binds");
    write_peer_env(
        proc_root.path(),
        1,
        endpoint.identity().endpoint_generation,
        login_session,
    );
    (endpoint, state, proc_root)
}

fn bind(path: &Path) -> (Endpoint, EndpointState, tempfile::TempDir) {
    bind_with_session(path, "session-1.scope")
}

type WindowClient = (
    thread::JoinHandle<Result<(), String>>,
    Arc<AtomicBool>,
    Arc<AtomicBool>,
    Sender<()>,
);

fn spawn_window_with(socket: PathBuf, app_id: &'static str, script: Script) -> WindowClient {
    let entered = Arc::new(AtomicBool::new(false));
    let left = Arc::new(AtomicBool::new(false));
    let (quit_tx, quit_rx) = mpsc::channel();
    let entered_out = entered.clone();
    let left_out = left.clone();
    let handle = thread::spawn(move || {
        run_window_client(socket, app_id, script, (entered_out, left_out), quit_rx)
    });
    (handle, entered, left, quit_tx)
}

fn spawn_window(socket: PathBuf, app_id: &'static str) -> WindowClient {
    spawn_window_with(socket, app_id, Script::default())
}

fn finish_client(
    endpoint: &mut Endpoint,
    state: &mut EndpointState,
    quit: Sender<()>,
    client: thread::JoinHandle<Result<(), String>>,
) -> Result<(), String> {
    quit.send(()).expect("send quit");
    while !client.is_finished() {
        pump(endpoint, state);
    }
    client.join().expect("join client")
}

fn mapped_count(state: &EndpointState) -> usize {
    state
        .model()
        .windows()
        .iter()
        .filter(|window| window.mapped)
        .count()
}

fn app_id_of(state: &EndpointState, id: WindowId) -> Option<String> {
    state.model().window(id).and_then(|window| window.app_id)
}

/// Pick a point inside `want` that the model's hit test maps to `want`.
fn exclusive_point(state: &EndpointState, want: WindowId) -> Point {
    let geometry = state.model().window(want).expect("window exists").geometry;
    for y in 0..geometry.height {
        for x in 0..geometry.width {
            let point = Point::new(geometry.x + x, geometry.y + y);
            if state.model().hit_test(point) == Some(want) {
                return point;
            }
        }
    }
    panic!("no exclusive point for window {want:?}");
}

#[test]
fn two_mapped_windows_are_one_domain_fact_with_switchable_focus() {
    let dir = tempfile::tempdir().expect("temp dir");
    let socket = dir.path().join("wayland-0");
    let (mut endpoint, mut state, _proc) = bind(&socket);

    let (client_a, entered_a, left_a, quit_a) = spawn_window(socket.clone(), "test-app-a");
    let (client_b, entered_b, _left_b, quit_b) = spawn_window(socket.clone(), "test-app-b");

    assert!(
        run_until(
            &mut endpoint,
            &mut state,
            |state| mapped_count(state) == 2 && state.connected_clients() == 2,
            Duration::from_secs(10)
        ),
        "two windows did not enter the domain model"
    );

    let mut app_ids: HashSet<String> = state
        .model()
        .windows()
        .iter()
        .filter_map(|window| window.app_id.clone())
        .collect();
    app_ids.remove("test-app-a");
    app_ids.remove("test-app-b");
    assert!(
        app_ids.is_empty(),
        "expected only the two declared app ids, got {app_ids:?}"
    );
    assert!(state.model().windows().iter().all(|window| window.mapped));

    let window_a = state
        .model()
        .windows()
        .iter()
        .find(|window| window.app_id.as_deref() == Some("test-app-a"))
        .expect("window a")
        .id;
    let window_b = state
        .model()
        .windows()
        .iter()
        .find(|window| window.app_id.as_deref() == Some("test-app-b"))
        .expect("window b")
        .id;

    entered_a.store(false, Ordering::SeqCst);
    entered_b.store(false, Ordering::SeqCst);
    state.focus_window(None).expect("clear focus");
    pump(&mut endpoint, &mut state);

    let point_a = exclusive_point(&state, window_a);
    state.pointer_motion(point_a).expect("hit window a");
    state.pointer_button(0x110, true).expect("press on a");
    assert!(
        run_until(
            &mut endpoint,
            &mut state,
            |_| entered_a.load(Ordering::SeqCst),
            Duration::from_secs(5)
        ),
        "keyboard focus did not reach window a"
    );
    assert_eq!(state.model().keyboard_focus(), Some(window_a));
    assert_eq!(app_id_of(&state, window_a).as_deref(), Some("test-app-a"));

    entered_b.store(false, Ordering::SeqCst);
    let point_b = exclusive_point(&state, window_b);
    state.pointer_motion(point_b).expect("hit window b");
    state.pointer_button(0x110, true).expect("press on b");
    assert!(
        run_until(
            &mut endpoint,
            &mut state,
            |_| entered_b.load(Ordering::SeqCst),
            Duration::from_secs(5)
        ),
        "keyboard focus did not reach window b"
    );
    assert_eq!(state.model().keyboard_focus(), Some(window_b));
    assert!(
        run_until(
            &mut endpoint,
            &mut state,
            |_| left_a.load(Ordering::SeqCst),
            Duration::from_secs(5)
        ),
        "window a did not receive keyboard leave"
    );

    finish_client(&mut endpoint, &mut state, quit_a, client_a).expect("client a exits cleanly");
    assert!(
        run_until(
            &mut endpoint,
            &mut state,
            |state| state.model().windows().len() == 1 && state.connected_clients() == 1,
            Duration::from_secs(5)
        ),
        "disconnected client's window was not cleaned up"
    );
    assert!(state.model().window(window_a).is_none());
    assert_eq!(state.model().keyboard_focus(), Some(window_b));
    assert_eq!(app_id_of(&state, window_b).as_deref(), Some("test-app-b"));

    let (client_c, entered_c, left_c, quit_c) = spawn_window(socket.clone(), "test-app-c");
    let _ = (entered_c, left_c);
    assert!(
        run_until(
            &mut endpoint,
            &mut state,
            |state| mapped_count(state) == 2,
            Duration::from_secs(5)
        ),
        "the replacement client did not map a window"
    );
    let window_c = state
        .model()
        .windows()
        .iter()
        .find(|window| window.app_id.as_deref() == Some("test-app-c"))
        .expect("window c")
        .id;
    assert_ne!(window_c, window_a, "a destroyed window id was reused");
    assert_eq!(
        window_c.endpoint_generation,
        state.model().endpoint_generation()
    );
    assert!(state.model().window(window_a).is_none());

    finish_client(&mut endpoint, &mut state, quit_b, client_b).expect("client b clean");
    finish_client(&mut endpoint, &mut state, quit_c, client_c).expect("client c clean");
    run_until(
        &mut endpoint,
        &mut state,
        |state| state.model().windows().is_empty(),
        Duration::from_secs(5),
    );
}

#[test]
fn second_endpoint_does_not_admit_this_domain() {
    let dir = tempfile::tempdir().expect("temp dir");
    let socket_a = dir.path().join("a.sock");
    let socket_b = dir.path().join("b.sock");
    let (mut endpoint_a, mut state_a, _proc_a) = bind_with_session(&socket_a, "session-1.scope");
    let (mut endpoint_b, mut state_b, proc_b) = bind_with_session(&socket_b, "session-2.scope");

    let (client_a, _entered_a, _left_a, quit_a) = spawn_window(socket_a.clone(), "test-app-a");
    assert!(
        run_until(
            &mut endpoint_a,
            &mut state_a,
            |state| mapped_count(state) == 1,
            Duration::from_secs(5)
        ),
        "window did not enter domain a"
    );
    let window_a = state_a.model().windows()[0].id;

    // A peer launched with domain A's login and endpoint generations must not
    // open a session on domain B, even though it is the same uid.
    write_peer_env(
        proc_b.path(),
        state_a.identity().login_generation,
        state_a.identity().endpoint_generation,
        "session-1.scope",
    );
    let (wrong_client, _entered, _left, _quit) = spawn_window(socket_b.clone(), "test-app-wrong");
    assert!(
        run_until(
            &mut endpoint_b,
            &mut state_b,
            |_| wrong_client.is_finished(),
            Duration::from_secs(5)
        ),
        "cross-domain connection was not rejected"
    );
    let wrong_result = wrong_client.join().expect("join wrong client");
    assert!(
        wrong_result.is_err(),
        "cross-domain client unexpectedly completed a round trip"
    );
    assert_eq!(state_b.connected_clients(), 0);
    assert!(state_b.model().windows().is_empty());
    assert!(!state_b.model().owns_window(window_a));

    // The correct launch environment for domain B is admitted and isolated.
    write_peer_env(
        proc_b.path(),
        state_b.identity().login_generation,
        state_b.identity().endpoint_generation,
        "session-2.scope",
    );
    let (client_b, _entered_b, _left_b, quit_b) = spawn_window(socket_b.clone(), "test-app-b");
    assert!(
        run_until(
            &mut endpoint_b,
            &mut state_b,
            |state| mapped_count(state) == 1,
            Duration::from_secs(5)
        ),
        "valid connection to domain b was not admitted"
    );
    assert_eq!(state_b.connected_clients(), 1);
    assert_ne!(
        state_a.identity().endpoint_generation,
        state_b.identity().endpoint_generation
    );
    let window_b = state_b.model().windows()[0].id;
    assert_ne!(window_a, window_b);
    assert!(!state_b.model().owns_window(window_a));
    assert!(state_a.model().window(window_a).is_some());
    assert_eq!(state_b.model().windows().len(), 1);

    finish_client(&mut endpoint_a, &mut state_a, quit_a, client_a).expect("clean exit");
    finish_client(&mut endpoint_b, &mut state_b, quit_b, client_b).expect("clean exit");
}

#[test]
fn restarted_endpoint_does_not_reuse_window_identities() {
    let dir = tempfile::tempdir().expect("temp dir");
    let socket = dir.path().join("wayland-0");

    let (mut endpoint, mut state, _proc) = bind(&socket);
    let (client, _entered, _left, quit) = spawn_window(socket.clone(), "test-app-old");
    assert!(
        run_until(
            &mut endpoint,
            &mut state,
            |state| mapped_count(state) == 1,
            Duration::from_secs(5)
        ),
        "first window did not map"
    );
    let old_window = state.model().windows()[0].id;
    let old_generation = state.model().endpoint_generation();
    finish_client(&mut endpoint, &mut state, quit, client).expect("clean exit");
    run_until(
        &mut endpoint,
        &mut state,
        |state| state.model().windows().is_empty(),
        Duration::from_secs(5),
    );
    drop(state);
    drop(endpoint);

    let (mut endpoint, mut state, _proc) = bind(&socket);
    let (client, _entered, _left, quit) = spawn_window(socket.clone(), "test-app-new");
    assert!(
        run_until(
            &mut endpoint,
            &mut state,
            |state| mapped_count(state) == 1,
            Duration::from_secs(5)
        ),
        "second window did not map"
    );
    let new_window = state.model().windows()[0].id;
    assert_ne!(new_window, old_window, "restart reused an old window id");
    assert_ne!(state.model().endpoint_generation(), old_generation);
    assert!(state.model().window(old_window).is_none());
    assert_eq!(
        new_window.endpoint_generation,
        state.model().endpoint_generation()
    );

    finish_client(&mut endpoint, &mut state, quit, client).expect("clean exit");
}

#[test]
fn stale_socket_path_admits_no_client() {
    let dir = tempfile::tempdir().expect("temp dir");
    let socket = dir.path().join("wayland-0");
    let linked = dir.path().join("wayland-link");
    let (mut endpoint, mut state, _proc) = bind(&socket);

    fs::hard_link(&socket, &linked).expect("hard link socket");
    fs::remove_file(&socket).expect("remove endpoint path");

    let (client, _entered, _left, _quit) = spawn_window(linked, "test-app-a");
    run_until(
        &mut endpoint,
        &mut state,
        |state| state.connected_clients() > 0,
        Duration::from_millis(500),
    );
    assert_eq!(
        state.connected_clients(),
        0,
        "stale endpoint admitted a client"
    );
    assert!(state.model().windows().is_empty());
    run_until(
        &mut endpoint,
        &mut state,
        |_| client.is_finished(),
        Duration::from_secs(5),
    );
    let result = client.join().expect("join client");
    assert!(result.is_err(), "the client did not observe rejection");
}

#[test]
fn geometry_and_input_region_facts_are_reported_from_the_model() {
    let dir = tempfile::tempdir().expect("temp dir");
    let socket = dir.path().join("wayland-0");
    let (mut endpoint, mut state, _proc) = bind(&socket);
    let script = Script {
        region: Some(RegionScript {
            add: (0, 0, WINDOW_WIDTH, WINDOW_HEIGHT),
            subtract: Some((20, 0, 24, WINDOW_HEIGHT)),
        }),
        ..Script::default()
    };
    let (client, _entered, _left, quit) = spawn_window_with(socket.clone(), "test-app-a", script);
    assert!(
        run_until(
            &mut endpoint,
            &mut state,
            |state| mapped_count(state) == 1,
            Duration::from_secs(5)
        ),
        "window did not map"
    );
    let window = state.model().windows()[0].id;
    let geometry = state.model().window(window).expect("window").geometry;
    assert_eq!(
        Rect::new(geometry.x, geometry.y, geometry.width, geometry.height),
        Rect::new(0, 0, WINDOW_WIDTH, WINDOW_HEIGHT)
    );
    let surface = state.model().window(window).unwrap().surface;
    let surface_fact = state.model().surface(surface).expect("surface fact");
    assert_eq!(
        surface_fact
            .buffer
            .map(|buffer| (buffer.width, buffer.height)),
        Some((WINDOW_WIDTH as u32, WINDOW_HEIGHT as u32))
    );
    assert_eq!(surface_fact.revision, 2);
    let region = surface_fact
        .input_region
        .expect("committed input region reached the model");
    assert!(region.contains(Point::new(10, 10)));
    assert!(!region.contains(Point::new(30, 10)));
    assert!(region.contains(Point::new(50, 10)));

    assert_eq!(state.model().hit_test(Point::new(10, 10)), Some(window));
    assert_eq!(state.model().hit_test(Point::new(30, 10)), None);
    assert_eq!(state.model().hit_test(Point::new(50, 10)), Some(window));
    assert_eq!(state.model().hit_test(Point::new(64, 10)), None);

    let mut expected = Region::new();
    expected.add(Rect::new(0, 0, WINDOW_WIDTH, WINDOW_HEIGHT));
    expected.subtract(Rect::new(20, 0, 24, WINDOW_HEIGHT));
    assert_eq!(region, expected);

    finish_client(&mut endpoint, &mut state, quit, client).expect("clean exit");
}

#[test]
fn invalid_configure_ack_does_not_map_window() {
    let dir = tempfile::tempdir().expect("temp dir");
    let socket = dir.path().join("wayland-0");
    let (mut endpoint, mut state, _proc) = bind(&socket);
    let script = Script {
        auto_ack: false,
        bogus_ack: true,
        region: None,
        exercise_extra: false,
    };
    let (client, _entered, _left, _quit) =
        spawn_window_with(socket.clone(), "test-app-bad-ack", script);
    assert!(
        run_until(
            &mut endpoint,
            &mut state,
            |_| client.is_finished(),
            Duration::from_secs(5)
        ),
        "client with an invalid configure acknowledgement was not rejected"
    );
    let result = client.join().expect("join client");
    assert!(result.is_err(), "invalid acknowledgement was accepted");
    assert!(state.model().windows().is_empty());
    assert_eq!(state.model().keyboard_focus(), None);
    assert_eq!(state.model().pointer_focus(), None);
    assert_eq!(state.connected_clients(), 0);
}

#[test]
fn absent_configure_ack_keeps_window_unmapped() {
    let dir = tempfile::tempdir().expect("temp dir");
    let socket = dir.path().join("wayland-0");
    let (mut endpoint, mut state, _proc) = bind(&socket);
    let script = Script {
        auto_ack: false,
        bogus_ack: false,
        region: None,
        exercise_extra: false,
    };
    let (client, _entered, _left, quit) =
        spawn_window_with(socket.clone(), "test-app-no-ack", script);
    assert!(
        run_until(
            &mut endpoint,
            &mut state,
            |state| state.model().windows().len() == 1,
            Duration::from_secs(5)
        ),
        "window role was not created"
    );
    let window = state.model().windows()[0].id;
    assert!(!state.model().window(window).unwrap().mapped);
    assert_eq!(state.model().hit_test(Point::new(1, 1)), None);
    assert_eq!(state.model().keyboard_focus(), None);
    assert_eq!(state.model().pointer_focus(), None);
    finish_client(&mut endpoint, &mut state, quit, client).expect("clean exit");
}

#[test]
fn shutdown_clears_clients_and_closes_admission() {
    let dir = tempfile::tempdir().expect("temp dir");
    let socket = dir.path().join("wayland-0");
    let (mut endpoint, mut state, _proc) = bind(&socket);
    let (client, _entered, _left, _quit) = spawn_window(socket.clone(), "test-app-a");
    assert!(
        run_until(
            &mut endpoint,
            &mut state,
            |state| mapped_count(state) == 1 && state.connected_clients() == 1,
            Duration::from_secs(5)
        ),
        "window did not map"
    );

    endpoint.shutdown(&mut state);
    assert_eq!(state.connected_clients(), 0);
    assert!(state.model().windows().is_empty());
    assert_eq!(state.model().keyboard_focus(), None);
    assert!(!socket.exists(), "shutdown left the socket path behind");
    assert!(UnixStream::connect(&socket).is_err());
    assert_eq!(endpoint.accept_pending(&mut state).expect("accept"), 0);
    endpoint.shutdown(&mut state);

    assert!(
        run_until(
            &mut endpoint,
            &mut state,
            |_| client.is_finished(),
            Duration::from_secs(5)
        ),
        "client stayed connected after shutdown"
    );
    let result = client.join().expect("join client");
    assert!(result.is_err(), "client did not observe endpoint shutdown");
}

#[test]
fn forged_current_generations_from_another_login_are_refused() {
    let dir = tempfile::tempdir().expect("temp dir");
    let socket = dir.path().join("wayland-0");
    let (mut endpoint, mut state, proc_root) = bind(&socket);
    // The peer knows this endpoint's current login and endpoint generations
    // and forges them, but its kernel cgroup belongs to another login.
    write_peer_env(
        proc_root.path(),
        state.identity().login_generation,
        state.identity().endpoint_generation,
        "session-2.scope",
    );

    let (client, _entered, _left, _quit) = spawn_window(socket.clone(), "test-app-forged");
    assert!(
        run_until(
            &mut endpoint,
            &mut state,
            |_| client.is_finished(),
            Duration::from_secs(5)
        ),
        "client from another login with forged generations was not rejected"
    );
    let result = client.join().expect("join client");
    assert!(
        result.is_err(),
        "forged-generation client unexpectedly completed a round trip"
    );
    assert_eq!(state.connected_clients(), 0);
    assert!(state.model().windows().is_empty());
    assert_eq!(state.model().keyboard_focus(), None);
    assert_eq!(state.model().pointer_focus(), None);
}

#[test]
fn same_named_scope_outside_the_login_authority_is_refused() {
    let dir = tempfile::tempdir().expect("temp dir");
    let socket = dir.path().join("wayland-0");
    let (mut endpoint, mut state, proc_root) = bind(&socket);
    // Same-uid peer with correct generations, but the session name sits under
    // the user manager's app slice instead of the logind user slice.
    write_peer_env(
        proc_root.path(),
        state.identity().login_generation,
        state.identity().endpoint_generation,
        "session-1.scope",
    );
    fs::write(
        proc_root
            .path()
            .join(std::process::id().to_string())
            .join("cgroup"),
        format!(
            "0::/user.slice/user-{}.slice/user@{}.service/app.slice/session-1.scope\n",
            nix::unistd::geteuid().as_raw(),
            nix::unistd::geteuid().as_raw()
        ),
    )
    .expect("cgroup");

    let (client, _entered, _left, _quit) = spawn_window(socket.clone(), "test-app-foreign-scope");
    assert!(
        run_until(
            &mut endpoint,
            &mut state,
            |_| client.is_finished(),
            Duration::from_secs(5)
        ),
        "non-authoritative session scope was not rejected"
    );
    assert!(client.join().expect("join client").is_err());
    assert_eq!(state.connected_clients(), 0);
    assert!(state.model().windows().is_empty());
    assert_eq!(state.model().keyboard_focus(), None);
    assert_eq!(state.model().pointer_focus(), None);
}

#[test]
fn other_login_cannot_forge_this_scope_by_nesting_it() {
    let dir = tempfile::tempdir().expect("temp dir");
    let socket = dir.path().join("wayland-0");
    let (mut endpoint, mut state, proc_root) = bind(&socket);
    // A same-uid client in another login creates a nested cgroup carrying
    // this login's scope name and forges the current generations.
    write_peer_env(
        proc_root.path(),
        state.identity().login_generation,
        state.identity().endpoint_generation,
        "session-2.scope/session-1.scope",
    );

    let (client, _entered, _left, _quit) = spawn_window(socket.clone(), "test-app-nested-scope");
    assert!(
        run_until(
            &mut endpoint,
            &mut state,
            |_| client.is_finished(),
            Duration::from_secs(5)
        ),
        "nested same-named scope from another login was not rejected"
    );
    assert!(client.join().expect("join client").is_err());
    assert_eq!(state.connected_clients(), 0);
    assert!(state.model().windows().is_empty());
    assert_eq!(state.model().keyboard_focus(), None);
    assert_eq!(state.model().pointer_focus(), None);
}

#[test]
fn protocol_lifecycle_requests_are_handled() {
    let dir = tempfile::tempdir().expect("temp dir");
    let socket = dir.path().join("wayland-0");
    let (mut endpoint, mut state, _proc) = bind(&socket);
    let script = Script {
        exercise_extra: true,
        ..Script::default()
    };
    let (client, _entered, _left, _quit) =
        spawn_window_with(socket.clone(), "test-app-extra", script);
    assert!(
        run_until(
            &mut endpoint,
            &mut state,
            |_| client.is_finished(),
            Duration::from_secs(5)
        ),
        "protocol exercise client did not finish"
    );
    client
        .join()
        .expect("join client")
        .expect("protocol exercise client completes");
    let _ = run_until(
        &mut endpoint,
        &mut state,
        |state| state.connected_clients() == 0 && state.model().windows().is_empty(),
        Duration::from_secs(5),
    );
    assert!(state.model().windows().is_empty());
    assert_eq!(state.connected_clients(), 0);
}

fn run_attach_sequence(
    socket: PathBuf,
    stages: Sender<u32>,
    acks: Receiver<()>,
) -> Result<(), String> {
    let stream = UnixStream::connect(&socket).map_err(|error| error.to_string())?;
    let conn = Connection::from_socket(stream).map_err(|error| error.to_string())?;
    let mut state = ClientState {
        keyboard_entered: Arc::new(AtomicBool::new(false)),
        keyboard_left: Arc::new(AtomicBool::new(false)),
        configure_serial: None,
        auto_ack: true,
        bogus_ack: false,
    };
    let (globals, mut queue) =
        registry_queue_init::<ClientState>(&conn).map_err(|error| error.to_string())?;
    let qh = queue.handle();
    let compositor: wl_compositor::WlCompositor = globals
        .bind(&qh, 1..=4, ())
        .map_err(|error| error.to_string())?;
    let shm: wl_shm::WlShm = globals
        .bind(&qh, 1..=1, ())
        .map_err(|error| error.to_string())?;
    let wm_base: xdg_wm_base::XdgWmBase = globals
        .bind(&qh, 1..=2, ())
        .map_err(|error| error.to_string())?;
    let surface = compositor.create_surface(&qh, ());
    let xdg = wm_base.get_xdg_surface(&surface, &qh, ());
    let _toplevel = xdg.get_toplevel(&qh, ());
    surface.commit();
    queue.roundtrip(&mut state).map_err(|e| e.to_string())?;

    let stride = WINDOW_WIDTH as u32 * 4;
    let size = stride * WINDOW_HEIGHT as u32;
    let file = tempfile::tempfile().map_err(|e| e.to_string())?;
    file.set_len(size as u64).map_err(|e| e.to_string())?;
    let mut pixels = vec![0u8; size as usize];
    for y in 0..WINDOW_HEIGHT as u32 {
        for x in 0..WINDOW_WIDTH as u32 {
            let offset = (y * stride + x * 4) as usize;
            pixels[offset..offset + 4]
                .copy_from_slice(&(0xff00_0000u32 | (y << 8) | x).to_le_bytes());
        }
    }
    file.write_all_at(&pixels, 0).map_err(|e| e.to_string())?;
    let pool = shm.create_pool(file.as_fd(), size as i32, &qh, ());
    let buffer = pool.create_buffer(
        0,
        WINDOW_WIDTH,
        WINDOW_HEIGHT,
        stride as i32,
        wl_shm::Format::Xrgb8888,
        &qh,
        (),
    );
    surface.attach(Some(&buffer), 0, 0);
    surface.damage(0, 0, WINDOW_WIDTH, WINDOW_HEIGHT);
    surface.commit();
    queue.roundtrip(&mut state).map_err(|e| e.to_string())?;
    stages.send(1).ok();
    acks.recv().ok();

    // Attribute-only commit: no attach means the current buffer stays current.
    let region = compositor.create_region(&qh, ());
    region.add(0, 0, WINDOW_WIDTH / 2, WINDOW_HEIGHT / 2);
    surface.set_input_region(Some(&region));
    region.destroy();
    surface.commit();
    queue.roundtrip(&mut state).map_err(|e| e.to_string())?;
    stages.send(2).ok();
    acks.recv().ok();

    // An explicit null attach detaches the buffer.
    surface.attach(None, 0, 0);
    surface.commit();
    queue.roundtrip(&mut state).map_err(|e| e.to_string())?;
    stages.send(3).ok();
    acks.recv().ok();
    Ok(())
}

fn wait_stage(
    endpoint: &mut Endpoint,
    state: &mut EndpointState,
    stages: &Receiver<u32>,
    want: u32,
) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        pump(endpoint, state);
        if let Ok(stage) = stages.try_recv() {
            assert_eq!(stage, want);
            return;
        }
        assert!(Instant::now() < deadline, "stage {want} not reached");
    }
}

#[test]
fn a_commit_without_attach_keeps_the_captured_pixels() {
    let dir = tempfile::tempdir().expect("dir");
    let path = dir.path().join("wayland-attach");
    let (mut endpoint, mut state, _proc) = bind(&path);
    let socket = endpoint.socket_path().to_path_buf();
    let (stage_tx, stage_rx) = mpsc::channel();
    let (ack_tx, ack_rx) = mpsc::channel();
    let client = thread::spawn(move || run_attach_sequence(socket, stage_tx, ack_rx));

    wait_stage(&mut endpoint, &mut state, &stage_rx, 1);
    assert!(run_until(
        &mut endpoint,
        &mut state,
        |state| !state.model().surfaces().is_empty(),
        Duration::from_secs(5)
    ));
    let surface = state.model().surfaces()[0].id;
    let revision = state.model().surface(surface).expect("surface").revision;
    let captured = {
        let source = state.source(surface, revision).expect("captured pixels");
        (source.width, source.height, source.bytes[0..4].to_vec())
    };
    assert_eq!(captured.0, WINDOW_WIDTH as u32);
    assert_eq!(captured.2, 0xff00_0000u32.to_le_bytes().to_vec());
    ack_tx.send(()).expect("ack");

    wait_stage(&mut endpoint, &mut state, &stage_rx, 2);
    assert!(run_until(
        &mut endpoint,
        &mut state,
        |state| state
            .model()
            .surface(surface)
            .is_some_and(|snapshot| snapshot.revision > revision),
        Duration::from_secs(5)
    ));
    let newer = state.model().surface(surface).expect("surface").revision;
    assert!(
        newer > revision,
        "the attribute commit advances the revision"
    );
    let retained = {
        let source = state.source(surface, newer).expect("pixels retained");
        source.bytes[0..4].to_vec()
    };
    assert_eq!(
        retained, captured.2,
        "a commit without attach keeps the current buffer pixels"
    );
    let window = state.model().windows()[0].clone();
    assert!(window.mapped, "the window stays mapped");
    ack_tx.send(()).expect("ack");

    wait_stage(&mut endpoint, &mut state, &stage_rx, 3);
    assert!(run_until(
        &mut endpoint,
        &mut state,
        |state| !state.model().windows().iter().any(|window| window.mapped),
        Duration::from_secs(5)
    ));
    let detached_revision = state.model().surface(surface).expect("surface").revision;
    assert!(
        state.source(surface, detached_revision).is_none(),
        "an explicit null attach detaches the pixels"
    );
    assert!(!state.model().windows()[0].mapped);
    ack_tx.send(()).expect("ack");
    client.join().expect("client").expect("attach sequence");
}
