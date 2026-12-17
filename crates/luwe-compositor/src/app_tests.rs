//! Startup and lifecycle checks against a fake Seatloom producer endpoint.
//!
//! The fake control plane speaks the real wire protocol, so these tests
//! exercise the actual `seatloom-sdk` handshake, the readiness ordering, the
//! revocation path and the input route into the window model.

use std::fs;
use std::io::IoSlice;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use compositor_core::{BufferInfo, FrameSources, Point, WindowId};
use compositor_wayland::protocols::EndpointState;
use nix::sys::socket::{
    accept, bind, listen, recvmsg, sendmsg, socket, AddressFamily, Backlog, MsgFlags, SockFlag,
    SockType, UnixAddr,
};
use seatloom_protocol::{
    encode_record, parse_record, ActivateProducer, InputEvent, InputEventKind, Message, Outputs,
    ProducerActive, ProtocolError, Reason, Revoked, TouchPhase, Welcome, HEADER_LEN, MAX_PAYLOAD,
};

use crate::app::{App, AppConfig};
use crate::startup::{
    StartupEnv, ENV_LOGIN_GENERATION, ENV_LOGIN_SESSION, ENV_READY_FILE, ENV_SEATLOOM_ENDPOINT,
    ENV_SOCKET,
};

const LOGIN_GENERATION: u64 = 5;
const LOGIN_SESSION: &str = "session-9.scope";
const BUFFER: BufferInfo = BufferInfo {
    width: 64,
    height: 48,
    stride: 256,
    format: 1,
};

struct FakeSeatloom {
    _dir: tempfile::TempDir,
    socket: PathBuf,
    activation_seen: Receiver<()>,
    release_activation: Sender<()>,
    events: Sender<Message>,
    server: thread::JoinHandle<()>,
}

impl FakeSeatloom {
    fn start(credential: &[u8], accept_credential: bool) -> FakeSeatloom {
        let dir = tempfile::tempdir().expect("temp dir");
        let socket_path = dir.path().join("producer.sock");
        let listener = socket(
            AddressFamily::Unix,
            SockType::SeqPacket,
            SockFlag::SOCK_CLOEXEC,
            None,
        )
        .expect("seqpacket socket");
        bind(
            listener.as_raw_fd(),
            &UnixAddr::new(&socket_path).expect("addr"),
        )
        .expect("bind fake seatloom");
        listen(&listener, Backlog::new(4).expect("backlog")).expect("listen");

        let (activation_tx, activation_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let (event_tx, event_rx) = mpsc::channel::<Message>();
        let expected = credential.to_vec();

        let server = thread::spawn(move || {
            let client = unsafe {
                OwnedFd::from_raw_fd(accept(listener.as_raw_fd()).expect("client accepts"))
            };
            let (hello_header, hello) = recv_message(&client);
            assert!(matches!(hello, Message::Hello(_)), "expected HELLO");
            send_message(
                &client,
                Message::Welcome(Welcome {
                    version_major: 1,
                    version_minor: 2,
                    capabilities: vec!["buffer.v1".to_string(), "input.v1".to_string()],
                    capability_generation: 1,
                }),
                hello_header.request_id,
                0,
            );
            let (activate_header, activate) = recv_message(&client);
            let credential_ok = matches!(
                &activate,
                Message::ActivateProducer(ActivateProducer { credential })
                    if credential == &expected
            );
            activation_tx.send(()).expect("announce activation");
            if !accept_credential || !credential_ok {
                send_message(
                    &client,
                    Message::Error(ProtocolError {
                        reason: Reason::Unavailable,
                        detail: None,
                        request_complete: true,
                    }),
                    activate_header.request_id,
                    0,
                );
                return;
            }
            release_rx.recv().expect("activation release");
            send_message(
                &client,
                Message::ProducerActive(ProducerActive {
                    producer_id: 11,
                    domain_id: 3,
                    seat_id: 2,
                    connection_generation: 4,
                    authorization_generation: 5,
                }),
                activate_header.request_id,
                1,
            );

            let forward_fd = client.try_clone().expect("clone client");
            thread::spawn(move || {
                for message in event_rx {
                    send_message(&forward_fd, message, 0, 1);
                }
            });

            // `App::drop` ignores a disconnect error by design, so the socket
            // may close without a final `CLOSE`; both ends are valid here.
            while let Some((header, message)) = recv_message_or_eof(&client) {
                match message {
                    Message::GetOutputs => send_message(
                        &client,
                        Message::Outputs(Outputs {
                            output_revision: 1,
                            outputs: Vec::new(),
                        }),
                        header.request_id,
                        1,
                    ),
                    Message::Close => {
                        send_message(&client, Message::CloseAck, header.request_id, 1);
                        break;
                    }
                    _ => {}
                }
            }
        });

        FakeSeatloom {
            _dir: dir,
            socket: socket_path,
            activation_seen: activation_rx,
            release_activation: release_tx,
            events: event_tx,
            server,
        }
    }
}

fn recv_message(fd: &OwnedFd) -> (seatloom_protocol::Header, Message) {
    recv_message_or_eof(fd).expect("peer closed before a record")
}

fn recv_message_or_eof(fd: &OwnedFd) -> Option<(seatloom_protocol::Header, Message)> {
    let mut buffer = vec![0u8; HEADER_LEN + MAX_PAYLOAD];
    let mut cmsg = Vec::with_capacity(1024);
    let read = {
        let mut iov = [std::io::IoSliceMut::new(&mut buffer)];
        let message = recvmsg::<()>(fd.as_raw_fd(), &mut iov, Some(&mut cmsg), MsgFlags::empty())
            .expect("recv record");
        message.bytes
    };
    if read == 0 {
        return None;
    }
    let (header, payload) = parse_record(&buffer[..read], 0).expect("parse record");
    let decoded = Message::decode_payload(header.kind, payload).expect("decode message");
    Some((header, decoded))
}

fn send_message(fd: &OwnedFd, message: Message, request_id: u64, generation: u32) {
    let bytes = encode_record(&message, request_id, generation, 0).expect("encode record");
    let iov = [IoSlice::new(&bytes)];
    sendmsg::<()>(fd.as_raw_fd(), &iov, &[], MsgFlags::MSG_NOSIGNAL, None).expect("send record");
}

fn startup_env(seatloom: &Path, socket: &Path, ready: &Path) -> StartupEnv {
    StartupEnv::from_pairs([
        (
            ENV_SEATLOOM_ENDPOINT.to_string(),
            seatloom.to_string_lossy().into_owned(),
        ),
        (
            ENV_SOCKET.to_string(),
            socket.to_string_lossy().into_owned(),
        ),
        (
            ENV_LOGIN_GENERATION.to_string(),
            LOGIN_GENERATION.to_string(),
        ),
        (ENV_LOGIN_SESSION.to_string(), LOGIN_SESSION.to_string()),
        (
            ENV_READY_FILE.to_string(),
            ready.to_string_lossy().into_owned(),
        ),
    ])
    .expect("startup env")
}

fn write_peer_process(
    proc_root: &Path,
    pid: u32,
    login_generation: u64,
    endpoint_generation: u64,
    login_session: &str,
) {
    let dir = proc_root.join(pid.to_string());
    fs::create_dir_all(&dir).expect("peer proc dir");
    let uid = nix::unistd::geteuid().as_raw();
    fs::write(
        dir.join("status"),
        format!("Name:\ttest\nUid:\t{uid}\t{uid}\t{uid}\t{uid}\n"),
    )
    .expect("peer status");
    fs::write(
        dir.join("cgroup"),
        format!("0::/user.slice/user-{uid}.slice/{login_session}\n"),
    )
    .expect("peer cgroup");
    fs::write(
        dir.join("environ"),
        format!(
            "PATH=/usr/bin\0LUWE_LOGIN_GENERATION={login_generation}\0LUWE_COMPOSITOR_ENDPOINT_GENERATION={endpoint_generation}\0"
        ),
    )
    .expect("peer environ");
}

fn wait_for(
    app: &mut App,
    mut done: impl FnMut(&EndpointState) -> bool,
    timeout: Duration,
) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        app.step(10).expect("app step");
        if done(app.state()) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
    }
}

fn mapped_window(app: &mut App, point: Point, app_id: &str) -> WindowId {
    let client = app
        .state_mut()
        .model_mut()
        .begin_client(LOGIN_GENERATION, nix::unistd::geteuid().as_raw());
    let model = app.state_mut().model_mut();
    let surface = model.create_surface(client).expect("surface");
    let window = model
        .create_window(surface, None, Some(app_id.to_string()))
        .expect("window");
    model.ack_window_configure(window).expect("configure ack");
    model.attach_buffer(surface, Some(BUFFER)).expect("buffer");
    model.commit_surface(surface).expect("commit");
    model.place_window(window, point).expect("place");
    window
}

fn input_event(
    event_id: u64,
    kind: InputEventKind,
    code: u32,
    pressed: bool,
    x: i32,
    y: i32,
) -> InputEvent {
    InputEvent {
        event_id,
        device_id: 1,
        kind,
        code,
        pressed,
        x,
        y,
        contact_id: 0,
        phase: TouchPhase::None,
    }
}

#[test]
fn readiness_follows_listening_endpoint_and_producer_connection() {
    let fake = FakeSeatloom::start(b"session-credential", true);
    let dir = tempfile::tempdir().expect("temp dir");
    let socket = dir.path().join("wayland-0");
    let ready = dir.path().join("ready.json");
    let env = startup_env(&fake.socket, &socket, &ready);

    let activation = fake.activation_seen;
    let release = fake.release_activation;
    let socket_check = socket.clone();
    let ready_check = ready.clone();
    let watcher = thread::spawn(move || {
        activation.recv().expect("activation seen");
        let ready_absent_while_connecting = !ready_check.exists();
        let connectable = UnixStream::connect(&socket_check).is_ok();
        release.send(()).expect("release activation");
        (ready_absent_while_connecting, connectable)
    });

    let config = AppConfig {
        env,
        credential: b"session-credential".to_vec(),
        session_uid: nix::unistd::geteuid().as_raw(),
    };
    let mut app = App::start(config).expect("compositor starts");
    let (ready_absent, connectable) = watcher.join().expect("watcher");
    assert!(
        connectable,
        "the Wayland address was not connectable during producer activation"
    );
    assert!(
        ready_absent,
        "the readiness file appeared before the producer handshake completed"
    );

    let report: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&ready).expect("readiness file"))
            .expect("readiness json");
    assert_eq!(report["login_generation"], LOGIN_GENERATION);
    assert_eq!(report["socket"], socket.to_string_lossy().as_ref());
    assert_eq!(report["producer_id"], 11);
    assert_eq!(report["domain_id"], 3);
    assert_eq!(report["seat_id"], 2);
    assert_eq!(report["seatloom_version_major"], 1);
    assert_eq!(report["seatloom_version_minor"], 2);
    let endpoint_generation = app.state().identity().endpoint_generation;
    assert_eq!(report["endpoint_generation"], endpoint_generation);

    let first = mapped_window(&mut app, Point::new(0, 0), "test-app-a");
    let second = mapped_window(&mut app, Point::new(200, 0), "test-app-b");
    app.state_mut().focus_window(None).expect("clear focus");

    let events = fake.events.clone();
    events
        .send(Message::InputEvent(input_event(
            1,
            InputEventKind::MotionAbsolute,
            0,
            false,
            10,
            10,
        )))
        .expect("event");
    events
        .send(Message::InputEvent(input_event(
            2,
            InputEventKind::Button,
            0x110,
            true,
            10,
            10,
        )))
        .expect("event");
    assert!(
        wait_for(
            &mut app,
            |state| state.model().keyboard_focus() == Some(first),
            Duration::from_secs(5)
        ),
        "seat input did not focus the first window"
    );
    assert_eq!(app.state().model().pointer_focus(), Some(first));

    events
        .send(Message::InputEvent(input_event(
            3,
            InputEventKind::MotionAbsolute,
            0,
            false,
            210,
            10,
        )))
        .expect("event");
    events
        .send(Message::InputEvent(input_event(
            4,
            InputEventKind::Button,
            0x110,
            true,
            210,
            10,
        )))
        .expect("event");
    assert!(
        wait_for(
            &mut app,
            |state| state.model().keyboard_focus() == Some(second),
            Duration::from_secs(5)
        ),
        "seat input did not switch focus to the second window"
    );
    assert_eq!(app.state().model().pointer_focus(), Some(second));

    // A raw local connection without the login launch environment is refused.
    let raw = UnixStream::connect(&socket).expect("connect to endpoint");
    drop(raw);
    let _ = wait_for(&mut app, |_| true, Duration::from_millis(50));
    assert_eq!(app.state().connected_clients(), 0);

    app.shutdown_flag().store(true, Ordering::SeqCst);
    app.run()
        .expect("run exits immediately when already shut down");
    drop(app);
    assert!(!ready.exists(), "readiness file survived compositor exit");
    assert!(!socket.exists(), "Wayland socket survived compositor exit");
    fake.server.join().expect("fake seatloom exits");
}

#[test]
fn rejected_producer_leaves_no_readiness_and_no_socket() {
    let fake = FakeSeatloom::start(b"expected", false);
    let dir = tempfile::tempdir().expect("temp dir");
    let socket = dir.path().join("wayland-0");
    let ready = dir.path().join("ready.json");
    let env = startup_env(&fake.socket, &socket, &ready);

    let config = AppConfig {
        env,
        credential: b"expected".to_vec(),
        session_uid: nix::unistd::geteuid().as_raw(),
    };
    let error = match App::start(config) {
        Ok(_) => panic!("a rejected producer must abort startup"),
        Err(error) => error,
    };
    assert!(
        error.to_string().contains("unavailable"),
        "unexpected error: {error}"
    );
    assert!(!ready.exists(), "a failed startup published readiness");
    assert!(!socket.exists(), "a failed startup kept its socket");
    fake.server.join().expect("fake seatloom exits");
}

#[test]
fn producer_revocation_closes_admission_and_invalidates_readiness() {
    let fake = FakeSeatloom::start(b"secret", true);
    let dir = tempfile::tempdir().expect("temp dir");
    let socket = dir.path().join("wayland-0");
    let ready = dir.path().join("ready.json");
    let env = startup_env(&fake.socket, &socket, &ready);
    let release = fake.release_activation.clone();
    let releaser = thread::spawn(move || {
        thread::sleep(Duration::from_millis(20));
        let _ = release.send(());
    });
    let config = AppConfig {
        env,
        credential: b"secret".to_vec(),
        session_uid: nix::unistd::geteuid().as_raw(),
    };
    let mut app = App::start(config).expect("compositor starts");
    releaser.join().expect("releaser");
    assert!(ready.exists());
    let _first = mapped_window(&mut app, Point::new(0, 0), "test-app-a");
    assert_eq!(app.state().model().windows().len(), 1);

    fake.events
        .send(Message::Revoked(Revoked {
            event_id: 1,
            domain_id: 3,
            authorization_generation: 6,
            barrier_id: 1,
            reason: Reason::Unavailable,
        }))
        .expect("revoked event");
    let shutdown = app.shutdown_flag();
    assert!(
        wait_for(
            &mut app,
            |_| shutdown.load(Ordering::SeqCst),
            Duration::from_secs(5)
        ),
        "producer revocation did not stop the compositor"
    );
    assert!(!ready.exists(), "readiness survived revocation");
    assert!(!socket.exists(), "socket survived revocation");
    assert_eq!(app.state().connected_clients(), 0);
    assert!(app.state().model().windows().is_empty());
    assert!(UnixStream::connect(&socket).is_err());
    app.step(10).expect("step after revocation is harmless");
    app.run().expect("run exits after revocation");
    drop(app);
    fake.server.join().expect("fake seatloom exits");
}

#[test]
fn weston_client_window_enters_the_domain_model_and_cleans_up() {
    if std::process::Command::new("weston-simple-shm")
        .arg("--help")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_err()
    {
        eprintln!("weston-simple-shm is not installed; skipping the real-client check");
        return;
    }

    let fake = FakeSeatloom::start(b"secret", true);
    let dir = tempfile::tempdir().expect("temp dir");
    let socket = dir.path().join("wayland-0");
    let ready = dir.path().join("ready.json");
    let env = startup_env(&fake.socket, &socket, &ready);
    let release = fake.release_activation.clone();
    let releaser = thread::spawn(move || {
        thread::sleep(Duration::from_millis(20));
        let _ = release.send(());
    });
    let config = AppConfig {
        env,
        credential: b"secret".to_vec(),
        session_uid: nix::unistd::geteuid().as_raw(),
    };
    let proc_root = tempfile::tempdir().expect("peer proc root");
    let mut app = App::start_with_proc_root(config, proc_root.path().to_path_buf())
        .expect("compositor starts");
    releaser.join().expect("releaser");
    let endpoint_generation = app.state().identity().endpoint_generation;

    let mut child = std::process::Command::new("weston-simple-shm")
        .env("WAYLAND_DISPLAY", &socket)
        .env("XDG_RUNTIME_DIR", dir.path())
        .env("LUWE_LOGIN_GENERATION", LOGIN_GENERATION.to_string())
        .env(
            "LUWE_COMPOSITOR_ENDPOINT_GENERATION",
            endpoint_generation.to_string(),
        )
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn weston-simple-shm");
    write_peer_process(
        proc_root.path(),
        child.id(),
        LOGIN_GENERATION,
        endpoint_generation,
        LOGIN_SESSION,
    );

    let mapped = wait_for(
        &mut app,
        |state| state.model().windows().iter().any(|window| window.mapped),
        Duration::from_secs(10),
    );
    if !mapped {
        let _ = child.kill();
        let output = child.wait_with_output().expect("collect weston output");
        panic!(
            "weston-simple-shm did not map a window: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let window = app
        .state()
        .model()
        .windows()
        .into_iter()
        .find(|window| window.mapped)
        .expect("mapped window");

    let _ = child.kill();
    let _ = child.wait();
    let cleaned = wait_for(
        &mut app,
        |state| state.model().window(window.id).is_none() && state.connected_clients() == 0,
        Duration::from_secs(5),
    );
    assert!(cleaned, "weston-simple-shm disconnect was not cleaned up");

    app.shutdown_flag().store(true, Ordering::SeqCst);
    drop(app);
    fake.server.join().expect("fake seatloom exits");
}

#[test]
fn weston_client_with_stale_generation_is_refused() {
    if std::process::Command::new("weston-simple-shm")
        .arg("--help")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_err()
    {
        eprintln!("weston-simple-shm is not installed; skipping the stale-generation check");
        return;
    }

    let fake = FakeSeatloom::start(b"secret", true);
    let dir = tempfile::tempdir().expect("temp dir");
    let socket = dir.path().join("wayland-0");
    let ready = dir.path().join("ready.json");
    let env = startup_env(&fake.socket, &socket, &ready);
    let release = fake.release_activation.clone();
    let releaser = thread::spawn(move || {
        thread::sleep(Duration::from_millis(20));
        let _ = release.send(());
    });
    let config = AppConfig {
        env,
        credential: b"secret".to_vec(),
        session_uid: nix::unistd::geteuid().as_raw(),
    };
    let proc_root = tempfile::tempdir().expect("peer proc root");
    let mut app = App::start_with_proc_root(config, proc_root.path().to_path_buf())
        .expect("compositor starts");
    releaser.join().expect("releaser");
    let endpoint_generation = app.state().identity().endpoint_generation;

    let mut child = std::process::Command::new("weston-simple-shm")
        .env("WAYLAND_DISPLAY", &socket)
        .env("XDG_RUNTIME_DIR", dir.path())
        .env("LUWE_LOGIN_GENERATION", (LOGIN_GENERATION - 1).to_string())
        .env(
            "LUWE_COMPOSITOR_ENDPOINT_GENERATION",
            (endpoint_generation.wrapping_add(1)).to_string(),
        )
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn weston-simple-shm");
    write_peer_process(
        proc_root.path(),
        child.id(),
        LOGIN_GENERATION - 1,
        endpoint_generation.wrapping_add(1),
        LOGIN_SESSION,
    );

    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        app.step(10).expect("app step");
        if child.try_wait().expect("wait child").is_some() {
            break;
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    let _ = wait_for(&mut app, |_| true, Duration::from_millis(50));
    assert_eq!(app.state().connected_clients(), 0);
    assert!(app.state().model().windows().is_empty());

    app.shutdown_flag().store(true, Ordering::SeqCst);
    drop(app);
    fake.server.join().expect("fake seatloom exits");
}

#[test]
fn seat_codes_convert_to_x11_values() {
    assert_eq!(super::x_button(0x110), Some(1));
    assert_eq!(super::x_button(0x111), Some(3));
    assert_eq!(super::x_button(0x112), Some(2));
    assert_eq!(super::x_button(0x115), None);
    assert_eq!(super::x_keycode(30), Some(38));
    assert_eq!(super::x_keycode(0), None);
    assert_eq!(super::x_keycode(300), None);
}

#[test]
fn relative_motion_accumulates_on_the_domain_pointer() {
    let point = super::seat_motion_relative(Point::new(10, 20), 12, -4);
    assert_eq!(point, Point::new(22, 16));
    let point = super::seat_motion_relative(point, -5, 9);
    assert_eq!(point, Point::new(17, 25));
}

struct FixedSource {
    surface: compositor_core::SurfaceId,
    revision: u64,
    bytes: Vec<u8>,
}

impl compositor_core::FrameSources for FixedSource {
    fn source(
        &self,
        surface: compositor_core::SurfaceId,
        revision: u64,
    ) -> Option<compositor_core::SourcePixels<'_>> {
        if surface != self.surface || revision != self.revision {
            return None;
        }
        Some(compositor_core::SourcePixels {
            width: 1,
            height: 1,
            stride: 4,
            format: 1,
            valid: compositor_core::Rect::new(0, 0, 1, 1),
            bytes: &self.bytes,
        })
    }
}

#[test]
fn domain_sources_resolve_each_surface_from_its_own_adapter() {
    let mut model = compositor_core::SessionModel::new(1);
    let client = model.begin_client(1, 1000);
    let wayland_surface = model.create_surface(client).expect("surface");
    let x11_surface = model.create_surface(client).expect("surface");
    let wayland = FixedSource {
        surface: wayland_surface,
        revision: 1,
        bytes: vec![1, 2, 3, 4],
    };
    let x11 = FixedSource {
        surface: x11_surface,
        revision: 1,
        bytes: vec![5, 6, 7, 8],
    };

    let sources = super::DomainSources {
        wayland: &wayland,
        x11: Some(&x11),
    };
    assert_eq!(
        sources.source(wayland_surface, 1).expect("wayland").bytes,
        &[1, 2, 3, 4]
    );
    assert_eq!(
        sources.source(x11_surface, 1).expect("x11").bytes,
        &[5, 6, 7, 8]
    );
    assert!(sources.source(wayland_surface, 2).is_none());
    assert!(sources.source(x11_surface, 2).is_none());

    let without_x11 = super::DomainSources {
        wayland: &wayland,
        x11: None,
    };
    assert!(without_x11.source(x11_surface, 1).is_none());
}

#[derive(Default)]
struct FakeXBackendState {
    events: std::collections::VecDeque<compositor_x11::backend::BackendEvent>,
    resolved: Vec<compositor_x11::backend::WindowResolution>,
    queue: Vec<compositor_x11::backend::InjectInput>,
    delivered: Vec<compositor_x11::backend::InjectInput>,
    capacity: Option<usize>,
}

struct FakeXBackend(Arc<std::sync::Mutex<FakeXBackendState>>);

impl compositor_x11::XServerBackend for FakeXBackend {
    fn adopt_stream(
        &mut self,
        _stream: UnixStream,
        _role: u32,
    ) -> Result<(), compositor_x11::X11Error> {
        Ok(())
    }

    fn dispatch(&mut self, budget: u32) -> u32 {
        let mut state = self.0.lock().unwrap();
        let take = (budget as usize).min(state.queue.len());
        let taken: Vec<compositor_x11::backend::InjectInput> = state.queue.drain(..take).collect();
        state.delivered.extend(taken);
        0
    }

    fn next_event(
        &mut self,
    ) -> Result<Option<compositor_x11::backend::BackendEvent>, compositor_x11::X11Error> {
        Ok(self.0.lock().unwrap().events.pop_front())
    }

    fn resolve_window(&mut self, result: &compositor_x11::backend::WindowResolution) -> u32 {
        self.0.lock().unwrap().resolved.push(result.clone());
        0
    }

    fn inject(&mut self, input: compositor_x11::backend::InjectInput) -> u32 {
        let mut state = self.0.lock().unwrap();
        if state
            .capacity
            .is_some_and(|capacity| state.queue.len() >= capacity)
        {
            return compositor_x11::backend::INJECT_LIMIT;
        }
        state.queue.push(input);
        0
    }

    fn shutdown(&mut self) {}
}

#[derive(Default)]
struct FakeXFactsState {
    properties: std::collections::HashMap<u32, compositor_x11::WindowProperties>,
    pixels: std::collections::HashMap<u32, (u32, Vec<u8>)>,
}

struct FakeXFacts(Arc<std::sync::Mutex<FakeXFactsState>>);

impl compositor_x11::WindowFacts for FakeXFacts {
    fn properties(
        &mut self,
        _backend: &mut dyn compositor_x11::XServerBackend,
        xid: u32,
    ) -> compositor_x11::WindowProperties {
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
        _backend: &mut dyn compositor_x11::XServerBackend,
        _xid: u32,
        declarations: bool,
    ) -> bool {
        declarations
    }

    fn focus(
        &mut self,
        _backend: &mut dyn compositor_x11::XServerBackend,
        _target: Option<(u32, u64)>,
    ) {
    }

    fn send_button_release(
        &mut self,
        backend: &mut dyn compositor_x11::XServerBackend,
        _xid: u32,
        button: u32,
        root: compositor_core::Point,
        _local: compositor_core::Point,
    ) {
        let _ = backend.inject(compositor_x11::backend::InjectInput::Button {
            x: root.x,
            y: root.y,
            button,
            pressed: false,
        });
    }

    fn send_key_release(
        &mut self,
        backend: &mut dyn compositor_x11::XServerBackend,
        _xid: u32,
        keycode: u32,
        point: compositor_core::Point,
    ) {
        let _ = backend.inject(compositor_x11::backend::InjectInput::Key {
            x: point.x,
            y: point.y,
            keycode,
            pressed: false,
        });
    }

    fn capture(
        &mut self,
        _backend: &mut dyn compositor_x11::XServerBackend,
        xid: u32,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
    ) -> Option<Vec<u8>> {
        let state = self.0.lock().unwrap();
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
        Some(block)
    }
}

fn startup_env_with_x11(
    seatloom: &Path,
    socket: &Path,
    ready: &Path,
    display: u32,
    authority: &Path,
) -> StartupEnv {
    StartupEnv::from_pairs([
        (
            ENV_SEATLOOM_ENDPOINT.to_string(),
            seatloom.to_string_lossy().into_owned(),
        ),
        (
            ENV_SOCKET.to_string(),
            socket.to_string_lossy().into_owned(),
        ),
        (
            ENV_LOGIN_GENERATION.to_string(),
            LOGIN_GENERATION.to_string(),
        ),
        (ENV_LOGIN_SESSION.to_string(), LOGIN_SESSION.to_string()),
        (
            ENV_READY_FILE.to_string(),
            ready.to_string_lossy().into_owned(),
        ),
        (
            crate::startup::ENV_X11_DISPLAY.to_string(),
            display.to_string(),
        ),
        (
            crate::startup::ENV_X11_AUTHORITY.to_string(),
            authority.to_string_lossy().into_owned(),
        ),
    ])
    .expect("startup env")
}

fn x11_surface_upsert(
    xid: u32,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
) -> compositor_x11::backend::BackendEvent {
    x11_surface_upsert_stacked(xid, x, y, width, height, 0)
}

fn x11_surface_upsert_stacked(
    xid: u32,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    stacking: u32,
) -> compositor_x11::backend::BackendEvent {
    compositor_x11::backend::BackendEvent::SurfaceUpsert {
        instance_generation: 1,
        surface: u64::from(xid),
        xid,
        window_generation: 1,
        x,
        y,
        width,
        height,
        stacking,
        flags: 0,
        transient: None,
    }
}

#[test]
fn production_domain_sources_include_x11_and_wayland_pixels() {
    let fake = FakeSeatloom::start(b"session-credential", true);
    let activation = fake.activation_seen;
    let release = fake.release_activation;
    thread::spawn(move || {
        activation.recv().expect("activation seen");
        release.send(()).expect("release activation");
    });
    let directory = tempfile::tempdir().expect("temp dir");
    let socket = directory.path().join("wayland-0");
    let ready = directory.path().join("ready.json");
    let authority = directory.path().join("Xauthority");
    let x11_sockets = directory.path().join("x11-sockets");
    fs::create_dir_all(&x11_sockets).expect("x11 dir");
    let env = startup_env_with_x11(&fake.socket, &socket, &ready, 77, &authority);
    let backend = Arc::new(std::sync::Mutex::new(FakeXBackendState::default()));
    let facts = Arc::new(std::sync::Mutex::new(FakeXFactsState::default()));
    let xid = 0x44_0000;
    facts
        .lock()
        .unwrap()
        .pixels
        .insert(xid, (4, vec![0x40; 4 * 4 * 4]));
    backend
        .lock()
        .unwrap()
        .events
        .push_back(x11_surface_upsert(xid, 10, 20, 4, 4));
    let config = AppConfig {
        env,
        credential: b"session-credential".to_vec(),
        session_uid: nix::unistd::geteuid().as_raw(),
    };
    let mut app = App::start_with_x11_components(
        config,
        PathBuf::from("/proc"),
        x11_sockets,
        Box::new(FakeXBackend(backend.clone())),
        Box::new(FakeXFacts(facts.clone())),
    )
    .expect("compositor starts");

    let wayland = mapped_window(&mut app, Point::new(0, 0), "wayland-source");
    let wayland_surface = app
        .state()
        .model()
        .surface_of_window(wayland)
        .expect("wayland surface");
    let wayland_revision = app
        .state()
        .model()
        .surface(wayland_surface)
        .expect("surface")
        .revision;
    app.state_mut().install_source(
        wayland_surface,
        compositor_core::SourceImage {
            revision: wayland_revision,
            width: 64,
            height: 48,
            stride: 256,
            format: 1,
            pixels: vec![0x30u8; 64 * 48 * 4].into(),
        },
    );

    assert!(
        wait_for(
            &mut app,
            |state| state.model().windows().iter().any(|window| window.mapped),
            Duration::from_secs(5)
        ),
        "the X11 window did not enter the model"
    );
    let x_window = app
        .state()
        .model()
        .windows()
        .into_iter()
        .find(|window| window.id != wayland)
        .expect("x11 window");
    let x_surface = x_window.surface;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        app.step(10).expect("app step");
        let revision = app
            .state()
            .model()
            .surface(x_surface)
            .map(|surface| surface.revision)
            .unwrap_or(0);
        if app
            .x11()
            .is_some_and(|x11| x11.source(x_surface, revision).is_some())
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the X11 source pixels were not captured"
        );
    }

    let x_revision = app
        .state()
        .model()
        .surface(x_surface)
        .expect("surface")
        .revision;
    let sources = super::domain_sources(app.state(), app.x11());
    assert_eq!(
        sources
            .source(wayland_surface, wayland_revision)
            .expect("wayland source")
            .bytes[0],
        0x30
    );
    assert_eq!(
        sources
            .source(x_surface, x_revision)
            .expect("x11 source")
            .bytes[0],
        0x40
    );

    backend
        .lock()
        .unwrap()
        .events
        .push_back(compositor_x11::backend::BackendEvent::SurfaceHide {
            instance_generation: 1,
            surface: u64::from(xid),
            xid,
            window_generation: 1,
        });
    assert!(wait_for(
        &mut app,
        |state| !state.model().window(x_window.id).expect("x window").mapped,
        Duration::from_secs(5)
    ));
    let sources = super::domain_sources(app.state(), app.x11());
    assert!(sources.source(x_surface, x_revision).is_none());
    assert_eq!(
        sources
            .source(wayland_surface, wayland_revision)
            .expect("wayland source stays independent")
            .bytes[0],
        0x30
    );
}

#[test]
fn seatloom_input_queue_boundary_and_source_switch_keep_transitions() {
    let fake = FakeSeatloom::start(b"session-credential", true);
    let activation = fake.activation_seen;
    let release = fake.release_activation;
    thread::spawn(move || {
        activation.recv().expect("activation seen");
        release.send(()).expect("release activation");
    });
    let directory = tempfile::tempdir().expect("temp dir");
    let socket = directory.path().join("wayland-0");
    let ready = directory.path().join("ready.json");
    let authority = directory.path().join("Xauthority");
    let x11_sockets = directory.path().join("x11-sockets");
    fs::create_dir_all(&x11_sockets).expect("x11 dir");
    let env = startup_env_with_x11(&fake.socket, &socket, &ready, 78, &authority);
    let backend = Arc::new(std::sync::Mutex::new(FakeXBackendState::default()));
    let facts = Arc::new(std::sync::Mutex::new(FakeXFactsState::default()));
    let xid = 0x54_0000;
    facts
        .lock()
        .unwrap()
        .pixels
        .insert(xid, (4, vec![0x10; 4 * 4 * 4]));
    backend
        .lock()
        .unwrap()
        .events
        .push_back(x11_surface_upsert(xid, 0, 0, 64, 48));
    let config = AppConfig {
        env,
        credential: b"session-credential".to_vec(),
        session_uid: nix::unistd::geteuid().as_raw(),
    };
    let mut app = App::start_with_x11_components(
        config,
        PathBuf::from("/proc"),
        x11_sockets,
        Box::new(FakeXBackend(backend.clone())),
        Box::new(FakeXFacts(facts.clone())),
    )
    .expect("compositor starts");
    assert!(wait_for(
        &mut app,
        |state| state.model().windows().iter().any(|window| window.mapped),
        Duration::from_secs(5)
    ));
    backend.lock().unwrap().queue.clear();
    backend.lock().unwrap().delivered.clear();
    backend.lock().unwrap().capacity = Some(2);

    let events = fake.events.clone();
    for (index, code) in [30u32, 31, 32, 33].into_iter().enumerate() {
        events
            .send(Message::InputEvent(input_event(
                index as u64 + 1,
                InputEventKind::Key,
                code,
                true,
                0,
                0,
            )))
            .expect("event");
    }
    assert!(
        wait_for(
            &mut app,
            |_| backend.lock().unwrap().delivered.len() >= 4,
            Duration::from_secs(5)
        ),
        "key transitions were dropped at the queue limit"
    );
    let delivered: Vec<(u32, bool)> = backend
        .lock()
        .unwrap()
        .delivered
        .iter()
        .filter_map(|input| match input {
            compositor_x11::backend::InjectInput::Key {
                keycode, pressed, ..
            } => Some((*keycode, *pressed)),
            _ => None,
        })
        .collect();
    assert_eq!(
        delivered,
        vec![(38, true), (39, true), (40, true), (41, true)]
    );

    let x_window = app
        .state()
        .model()
        .windows()
        .into_iter()
        .find(|window| window.mapped)
        .expect("x11 window")
        .id;
    backend.lock().unwrap().delivered.clear();
    backend.lock().unwrap().capacity = None;
    events
        .send(Message::InputEvent(input_event(
            10,
            InputEventKind::MotionAbsolute,
            0,
            false,
            13,
            24,
        )))
        .expect("event");
    events
        .send(Message::InputEvent(input_event(
            11,
            InputEventKind::Button,
            0x110,
            true,
            0,
            0,
        )))
        .expect("event");
    assert!(wait_for(
        &mut app,
        |state| {
            state.model().pointer_focus() == Some(x_window)
                && backend.lock().unwrap().delivered.iter().any(|input| {
                    matches!(
                        input,
                        compositor_x11::backend::InjectInput::Button {
                            x: 13,
                            y: 24,
                            button: 1,
                            pressed: true,
                        }
                    )
                })
        },
        Duration::from_secs(5)
    ));
    let wayland = mapped_window(&mut app, Point::new(0, 0), "wayland-cover");
    app.state_mut()
        .model_mut()
        .set_keyboard_focus(Some(wayland))
        .expect("focus");
    events
        .send(Message::InputEvent(input_event(
            12,
            InputEventKind::MotionAbsolute,
            0,
            false,
            5,
            5,
        )))
        .expect("event");
    events
        .send(Message::InputEvent(input_event(
            13,
            InputEventKind::Button,
            0x110,
            false,
            0,
            0,
        )))
        .expect("event");
    assert!(
        wait_for(
            &mut app,
            |state| {
                state.model().pointer_focus() == Some(wayland)
                    && backend.lock().unwrap().delivered.iter().any(|input| {
                        matches!(
                            input,
                            compositor_x11::backend::InjectInput::Button {
                                x: 13,
                                y: 24,
                                button: 1,
                                pressed: false,
                            }
                        )
                    })
            },
            Duration::from_secs(5)
        ),
        "button release was left in X after switching to Wayland"
    );
    let delivered = backend.lock().unwrap().delivered.clone();
    assert_eq!(
        delivered
            .iter()
            .filter(|input| matches!(
                input,
                compositor_x11::backend::InjectInput::Button { pressed: true, .. }
            ))
            .count(),
        1,
        "a new press over Wayland was injected into X"
    );
}

#[test]
fn seatloom_button_press_survives_a_full_x_seat_queue() {
    let fake = FakeSeatloom::start(b"session-credential", true);
    let activation = fake.activation_seen;
    let release = fake.release_activation;
    thread::spawn(move || {
        activation.recv().expect("activation seen");
        release.send(()).expect("release activation");
    });
    let directory = tempfile::tempdir().expect("temp dir");
    let socket = directory.path().join("wayland-0");
    let ready = directory.path().join("ready.json");
    let authority = directory.path().join("Xauthority");
    let x11_sockets = directory.path().join("x11-sockets");
    fs::create_dir_all(&x11_sockets).expect("x11 dir");
    let env = startup_env_with_x11(&fake.socket, &socket, &ready, 81, &authority);
    let backend = Arc::new(std::sync::Mutex::new(FakeXBackendState::default()));
    let facts = Arc::new(std::sync::Mutex::new(FakeXFactsState::default()));
    let xid = 0x55_0000;
    facts
        .lock()
        .unwrap()
        .pixels
        .insert(xid, (4, vec![0x60; 4 * 4 * 4]));
    backend
        .lock()
        .unwrap()
        .events
        .push_back(x11_surface_upsert(xid, 0, 0, 64, 48));
    let config = AppConfig {
        env,
        credential: b"session-credential".to_vec(),
        session_uid: nix::unistd::geteuid().as_raw(),
    };
    let mut app = App::start_with_x11_components(
        config,
        PathBuf::from("/proc"),
        x11_sockets,
        Box::new(FakeXBackend(backend.clone())),
        Box::new(FakeXFacts(facts.clone())),
    )
    .expect("compositor starts");
    assert!(wait_for(
        &mut app,
        |state| state.model().windows().iter().any(|window| window.mapped),
        Duration::from_secs(5)
    ));
    {
        let mut state = backend.lock().unwrap();
        state.queue.clear();
        state.delivered.clear();
        state.capacity = Some(1);
    }
    // One Seatloom press injects motion and button back to back; with one
    // free seat slot the button must stay pending instead of being dropped.
    fake.events
        .clone()
        .send(Message::InputEvent(input_event(
            30,
            InputEventKind::Button,
            0x110,
            true,
            0,
            0,
        )))
        .expect("button");
    assert!(
        wait_for(
            &mut app,
            |_| backend
                .lock()
                .unwrap()
                .delivered
                .iter()
                .any(|input| matches!(
                    input,
                    compositor_x11::backend::InjectInput::Button {
                        x: 0,
                        y: 0,
                        button: 1,
                        pressed: true,
                    }
                )),
            Duration::from_secs(5)
        ),
        "the button press was dropped when the motion filled the seat queue"
    );
}
