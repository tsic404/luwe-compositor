//! End-to-end Domain output checks against a fake Seatloom producer endpoint.
//!
//! The fake control plane speaks the real wire protocol, so these tests run the
//! actual `seatloom-sdk` connection: output discovery, buffer registration,
//! frame submission, buffer release and the ordered receipt path. Receipts are
//! only transport facts; none of them is read as a physical commit.

use std::io::{IoSlice, IoSliceMut};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use compositor_core::{BufferInfo, Point, SourceImage};
use nix::sys::socket::{
    accept, bind, listen, recvmsg, sendmsg, socket, AddressFamily, Backlog, ControlMessageOwned,
    MsgFlags, SockFlag, SockType, UnixAddr,
};
use seatloom_protocol::{
    encode_record, parse_record, ActivateProducer, BufferDestroyed, BufferRegistered,
    BufferRetired, Capabilities, CapabilitiesChanged, EffectRef, Format, Message, OutputView,
    Outputs, ProducerActive, ProtocolError, Reason, Rect, ReleaseBuffer, Revoked, SubmitBuffer,
    Welcome, HEADER_LEN, MAX_PAYLOAD,
};

use crate::app::{App, AppConfig, AppError};
use crate::startup::{
    StartupEnv, ENV_LOGIN_GENERATION, ENV_LOGIN_SESSION, ENV_READY_FILE, ENV_SEATLOOM_ENDPOINT,
    ENV_SOCKET,
};

const LOGIN_GENERATION: u64 = 5;
const LOGIN_SESSION: &str = "session-9.scope";
const OUTPUT_ID: u64 = 2;
const OUTPUT_GENERATION: u32 = 1;
const WIDTH: u32 = 64;
const HEIGHT: u32 = 48;
const FOURCC_XRGB8888: u32 = 0x3432_5258;
const BUFFER: BufferInfo = BufferInfo {
    width: 32,
    height: 24,
    stride: 128,
    format: 1,
};

struct SubmitRecord {
    connection: u32,
    request: u64,
    submission: SubmitBuffer,
}

struct Peer {
    _dir: tempfile::TempDir,
    socket: PathBuf,
    ready: Receiver<(u32, Arc<OwnedFd>)>,
    registrations: Receiver<(u32, u64)>,
    submissions: Receiver<SubmitRecord>,
    /// Capability generation the peer reports to `GET_CAPABILITIES` and in the
    /// notification, together with the current connection's negotiated set.
    capability_generation: Arc<AtomicU32>,
    negotiated: Arc<Mutex<Vec<String>>>,
    capability_queries: Arc<AtomicUsize>,
}

impl Peer {
    /// Model a real withdrawal: later `GET_CAPABILITIES` replies must carry the
    /// same generation and set as the notification.
    fn withdraw(&self, generation: u32, names: &[&str]) {
        self.capability_generation
            .store(generation, Ordering::SeqCst);
        *self.negotiated.lock().expect("negotiated") =
            names.iter().map(|name| name.to_string()).collect();
    }

    fn get_capability_calls(&self) -> usize {
        self.capability_queries.load(Ordering::SeqCst)
    }

    fn start(connections: u32) -> Peer {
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

        let (ready_tx, ready_rx) = mpsc::channel();
        let (registration_tx, registration_rx) = mpsc::channel();
        let (submission_tx, submission_rx) = mpsc::channel();
        let capability_generation = Arc::new(AtomicU32::new(1));
        let shared_generation = capability_generation.clone();
        let negotiated = Arc::new(Mutex::new(vec![
            "buffer.v1".to_string(),
            "input.v1".to_string(),
        ]));
        let shared_negotiated = negotiated.clone();
        let get_capability_calls = Arc::new(AtomicUsize::new(0));
        let shared_calls = get_capability_calls.clone();
        thread::spawn(move || {
            for index in 0..connections {
                let client = unsafe {
                    OwnedFd::from_raw_fd(accept(listener.as_raw_fd()).expect("producer accepts"))
                };
                let client = Arc::new(client);
                let ready = ready_tx.clone();
                let registrations = registration_tx.clone();
                let submissions = submission_tx.clone();
                let connection = PeerConnection {
                    capability_generation: shared_generation.clone(),
                    negotiated: shared_negotiated.clone(),
                    queries: shared_calls.clone(),
                };
                thread::spawn(move || {
                    serve(index, client, connection, ready, registrations, submissions);
                });
            }
            // Keep the listener alive for the whole test run.
            thread::sleep(Duration::from_secs(30));
        });

        Peer {
            _dir: dir,
            socket: socket_path,
            ready: ready_rx,
            registrations: registration_rx,
            submissions: submission_rx,
            capability_generation,
            negotiated,
            capability_queries: get_capability_calls,
        }
    }
}

/// The connection state shared with a serving thread, so `GET_CAPABILITIES`
/// answers with the generation and set a real Seatloom serves.
struct PeerConnection {
    capability_generation: Arc<AtomicU32>,
    negotiated: Arc<Mutex<Vec<String>>>,
    queries: Arc<AtomicUsize>,
}

fn serve(
    index: u32,
    client: Arc<OwnedFd>,
    connection: PeerConnection,
    ready: Sender<(u32, Arc<OwnedFd>)>,
    registrations: Sender<(u32, u64)>,
    submissions: Sender<SubmitRecord>,
) {
    let Some((hello_header, hello)) = recv_record(&client) else {
        return;
    };
    assert!(matches!(hello, Message::Hello(_)), "expected HELLO");
    send_message(
        &client,
        Message::Welcome(Welcome {
            version_major: 1,
            version_minor: 2,
            capabilities: connection.negotiated.lock().expect("negotiated").clone(),
            capability_generation: 1,
        }),
        hello_header.request_id,
        0,
    );
    let Some((activate_header, activate)) = recv_record(&client) else {
        return;
    };
    assert!(
        matches!(activate, Message::ActivateProducer(ActivateProducer { .. })),
        "expected ACTIVATE_PRODUCER"
    );
    send_message(
        &client,
        Message::ProducerActive(ProducerActive {
            producer_id: 10 + u64::from(index),
            domain_id: 3 + u64::from(index),
            seat_id: 1,
            connection_generation: index + 1,
            authorization_generation: 1,
        }),
        activate_header.request_id,
        0,
    );
    ready.send((index, client.clone())).ok();

    let mut next_buffer = 1;
    let mut next_event_id = 1;
    // The dimensions of each registered buffer, so submissions are checked the
    // same way the fixed server checks them.
    let mut descriptors: std::collections::BTreeMap<u64, (u32, u32)> =
        std::collections::BTreeMap::new();
    while let Some((header, message)) = recv_record(&client) {
        match message {
            Message::GetOutputs => send_message(
                &client,
                Message::Outputs(Outputs {
                    output_revision: 1,
                    outputs: vec![output_view()],
                }),
                header.request_id,
                1,
            ),
            Message::GetCapabilities(_) => {
                connection.queries.fetch_add(1, Ordering::SeqCst);
                let generation = connection.capability_generation.load(Ordering::SeqCst);
                let current = connection.negotiated.lock().expect("negotiated").clone();
                send_message(
                    &client,
                    Message::Capabilities(capabilities(generation, &current)),
                    header.request_id,
                    1,
                )
            }
            Message::RegisterBuffer(descriptor) => {
                let buffer_id = next_buffer;
                next_buffer += 1;
                descriptors.insert(buffer_id, (descriptor.width, descriptor.height));
                registrations.send((index, buffer_id)).ok();
                send_message(
                    &client,
                    Message::BufferRegistered(BufferRegistered {
                        buffer_id,
                        buffer_generation: 1,
                    }),
                    header.request_id,
                    1,
                );
            }
            Message::SubmitBuffer(submission) => {
                let (width, height) = descriptors
                    .get(&submission.buffer_id)
                    .copied()
                    .unwrap_or((0, 0));
                if !validate_damage(&submission.damage, width, height) {
                    // Mirror the fixed server: anything but a non-overlapping,
                    // full-buffer rectangle set is a resync requirement.
                    send_message(
                        &client,
                        Message::Error(ProtocolError {
                            reason: Reason::ResyncRequired,
                            detail: None,
                            request_complete: true,
                        }),
                        header.request_id,
                        1,
                    );
                    continue;
                }
                submissions
                    .send(SubmitRecord {
                        connection: index,
                        request: header.request_id,
                        submission,
                    })
                    .ok();
            }
            Message::ReleaseBuffer(ReleaseBuffer {
                buffer_id,
                buffer_generation,
            }) => {
                let retired_id = next_event_id;
                next_event_id += 1;
                send_message(
                    &client,
                    Message::BufferRetired(BufferRetired {
                        event_id: retired_id,
                        buffer_id,
                        buffer_generation,
                        request_complete: false,
                    }),
                    header.request_id,
                    1,
                );
                let destroyed_id = next_event_id;
                next_event_id += 1;
                send_message(
                    &client,
                    Message::BufferDestroyed(BufferDestroyed {
                        event_id: destroyed_id,
                        buffer_id,
                        buffer_generation,
                        request_complete: true,
                    }),
                    header.request_id,
                    1,
                );
            }
            Message::Close => {
                send_message(&client, Message::CloseAck, header.request_id, 1);
                break;
            }
            _ => {}
        }
    }
}

fn output_view() -> OutputView {
    OutputView {
        alias: "primary".to_string(),
        output_id: OUTPUT_ID,
        output_generation: OUTPUT_GENERATION,
        width: WIDTH,
        height: HEIGHT,
        logical: Rect {
            x: 0,
            y: 0,
            width: WIDTH as i32,
            height: HEIGHT as i32,
        },
        scale_num: 1,
        scale_den: 1,
        transform: 0,
        color_formats: vec!["rgb".to_string()],
        color_spaces: vec!["srgb".to_string()],
        transfer_functions: vec!["srgb".to_string()],
        refresh_min_mhz: 0,
        refresh_max_mhz: 0,
        layout_generation: 1,
        effects: Vec::<EffectRef>::new(),
    }
}

/// The damage rule the fixed server enforces: non-empty, in bounds, pairwise
/// non-overlapping rectangles whose area sums to the whole buffer.
fn validate_damage(damage: &[Rect], width: u32, height: u32) -> bool {
    if damage.is_empty() {
        return false;
    }
    let mut total: u64 = 0;
    for rect in damage {
        if rect.x < 0 || rect.y < 0 || rect.width <= 0 || rect.height <= 0 {
            return false;
        }
        if rect.x as u64 + rect.width as u64 > u64::from(width)
            || rect.y as u64 + rect.height as u64 > u64::from(height)
        {
            return false;
        }
        total += rect.width as u64 * rect.height as u64;
    }
    for (index, a) in damage.iter().enumerate() {
        for b in damage.iter().skip(index + 1) {
            let overlap_x = a.x.max(b.x) < a.x + a.width && b.x.max(a.x) < b.x + b.width;
            let overlap_y = a.y.max(b.y) < a.y + a.height && b.y.max(a.y) < b.y + b.height;
            if overlap_x && overlap_y {
                return false;
            }
        }
    }
    total == u64::from(width) * u64::from(height)
}

fn capabilities(capability_generation: u32, negotiated: &[String]) -> Capabilities {
    Capabilities {
        output_id: OUTPUT_ID,
        output_generation: OUTPUT_GENERATION,
        capability_generation,
        formats: vec![Format {
            fourcc: FOURCC_XRGB8888,
            modifier: 0,
        }],
        sync_types: vec![1],
        modes: vec!["buffer".to_string()],
        budget: 0,
        effects: Vec::new(),
        capabilities: negotiated.to_vec(),
        negotiated_generation: capability_generation,
    }
}

fn recv_record(fd: &OwnedFd) -> Option<(seatloom_protocol::Header, Message)> {
    let mut buffer = vec![0u8; HEADER_LEN + MAX_PAYLOAD];
    let mut cmsg = vec![0u8; 256];
    let (bytes, fds) = {
        let mut iov = [IoSliceMut::new(&mut buffer)];
        let message = recvmsg::<()>(fd.as_raw_fd(), &mut iov, Some(&mut cmsg), MsgFlags::empty())
            .expect("recv record");
        let mut fds: Vec<RawFd> = Vec::new();
        if let Ok(cmsgs) = message.cmsgs() {
            for cmsg in cmsgs {
                if let ControlMessageOwned::ScmRights(raw) = cmsg {
                    fds.extend(raw);
                }
            }
        }
        (message.bytes, fds)
    };
    if bytes == 0 {
        return None;
    }
    let (header, payload) = parse_record(&buffer[..bytes], fds.len()).expect("parse");
    for raw in fds {
        // The fake peer never reads the acquire fence.
        drop(unsafe { OwnedFd::from_raw_fd(raw) });
    }
    let decoded = Message::decode_payload(header.kind, payload).expect("decode");
    Some((header, decoded))
}

fn send_message(fd: &OwnedFd, message: Message, request_id: u64, generation: u32) {
    let bytes = encode_record(&message, request_id, generation, 0).expect("encode");
    let iov = [IoSlice::new(&bytes)];
    sendmsg::<()>(fd.as_raw_fd(), &iov, &[], MsgFlags::MSG_NOSIGNAL, None).expect("send");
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

struct RunningApp {
    _dir: tempfile::TempDir,
    app: App,
    socket: PathBuf,
    ready: PathBuf,
}

fn start_app(peer: &Peer, label: &str) -> RunningApp {
    let dir = tempfile::tempdir().expect("temp dir");
    let socket = dir.path().join(format!("wayland-{label}"));
    let ready = dir.path().join(format!("ready-{label}.json"));
    let env = startup_env(&peer.socket, &socket, &ready);
    let app = App::start(AppConfig {
        env,
        credential: b"session-credential".to_vec(),
        session_uid: nix::unistd::geteuid().as_raw(),
    })
    .expect("compositor starts");
    RunningApp {
        _dir: dir,
        app,
        socket,
        ready,
    }
}

fn map_window(app: &mut App) {
    let client = app
        .state_mut()
        .model_mut()
        .begin_client(LOGIN_GENERATION, nix::unistd::geteuid().as_raw());
    let model = app.state_mut().model_mut();
    let surface = model.create_surface(client).expect("surface");
    let window = model
        .create_window(surface, None, Some("test-app".to_string()))
        .expect("window");
    model.ack_window_configure(window).expect("configure");
    model.attach_buffer(surface, Some(BUFFER)).expect("buffer");
    model.commit_surface(surface).expect("commit");
    model.place_window(window, Point::new(4, 4)).expect("place");
    let revision = model.surface(surface).expect("surface snapshot").revision;
    let stride = BUFFER.width * 4;
    let mut pixels = vec![0u8; (stride * BUFFER.height) as usize];
    for y in 0..BUFFER.height {
        for x in 0..BUFFER.width {
            let offset = (y * stride + x * 4) as usize;
            let colour = 0xff00_0000u32 | (y << 8) | x;
            pixels[offset..offset + 4].copy_from_slice(&colour.to_le_bytes());
        }
    }
    app.state_mut().install_source(
        surface,
        SourceImage {
            revision,
            width: BUFFER.width,
            height: BUFFER.height,
            stride,
            format: BUFFER.format,
            pixels: pixels.into(),
        },
    );
}

fn wait_for(predicate: &mut dyn FnMut(&App) -> bool, app: &mut App, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        app.step(10).expect("app step");
        if predicate(app) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
    }
}

/// A small local update of the already mapped window. It must still satisfy the
/// server's full-buffer damage rule.
fn damage_window(app: &mut App) {
    let model = app.state_mut().model_mut();
    let surface = model.surfaces()[0].id;
    model
        .damage(
            surface,
            compositor_core::Rect {
                x: 0,
                y: 0,
                width: 8,
                height: 8,
            },
        )
        .expect("damage");
    model.commit_surface(surface).expect("commit");
    let revision = model.surface(surface).expect("surface snapshot").revision;
    let stride = BUFFER.width * 4;
    let mut pixels = vec![0u8; (stride * BUFFER.height) as usize];
    for y in 0..BUFFER.height {
        for x in 0..BUFFER.width {
            let offset = (y * stride + x * 4) as usize;
            let colour = 0xff00_0000u32 | (y << 8) | x;
            pixels[offset..offset + 4].copy_from_slice(&colour.to_le_bytes());
        }
    }
    app.state_mut().install_source(
        surface,
        SourceImage {
            revision,
            width: BUFFER.width,
            height: BUFFER.height,
            stride,
            format: BUFFER.format,
            pixels: pixels.into(),
        },
    );
}

fn accept_event(frame_id: u64, snapshot_id: u64, event_id: u64) -> Message {
    Message::Accepted(seatloom_protocol::Accepted {
        event_id,
        frame_id,
        snapshot_id,
        request_complete: false,
    })
}

fn presented_event(frame_id: u64, snapshot_id: u64, event_id: u64, complete: bool) -> Message {
    Message::Presented(seatloom_protocol::Presented {
        event_id,
        frame_id,
        snapshot_id,
        output_id: OUTPUT_ID,
        output_generation: OUTPUT_GENERATION,
        output_frame_id: 11,
        monotonic_time_ns: 1,
        request_complete: complete,
    })
}

fn reusable_event(
    frame_id: u64,
    snapshot_id: u64,
    buffer_id: u64,
    ticket_id: u64,
    event_id: u64,
    complete: bool,
) -> Message {
    Message::BufferReusable(seatloom_protocol::BufferReusable {
        event_id,
        frame_id,
        snapshot_id,
        buffer_id,
        buffer_generation: 1,
        ticket_id,
        reason: seatloom_protocol::ReuseReason::AllReadersReleased,
        request_complete: complete,
    })
}

fn settle_frame(
    app: &mut App,
    fd: &OwnedFd,
    request: u64,
    frame_id: u64,
    snapshot_id: u64,
    buffer_id: u64,
    event_base: u64,
) {
    send_message(
        fd,
        accept_event(frame_id, snapshot_id, event_base),
        request,
        1,
    );
    assert!(wait_for(
        &mut |app| app.outputs().states()[0]
            .settlement(request)
            .is_some_and(|settlement| settlement.accepted),
        app,
        Duration::from_secs(5)
    ));
    send_message(
        fd,
        presented_event(frame_id, snapshot_id, event_base + 1, false),
        request,
        1,
    );
    assert!(wait_for(
        &mut |app| app.outputs().states()[0]
            .settlement(request)
            .is_some_and(|settlement| settlement.terminal_reached()),
        app,
        Duration::from_secs(5)
    ));
    send_message(
        fd,
        reusable_event(frame_id, snapshot_id, buffer_id, 1, event_base + 2, true),
        request,
        1,
    );
    assert!(wait_for(
        &mut |app| app.outputs().states()[0].is_reusable(buffer_id),
        app,
        Duration::from_secs(5)
    ));
}

#[test]
fn a_domain_frame_settles_in_protocol_order_and_is_not_reused_early() {
    let peer = Peer::start(1);
    let mut running = start_app(&peer, "order");
    let (_, fd) = peer
        .ready
        .recv_timeout(Duration::from_secs(5))
        .expect("peer ready");
    map_window(&mut running.app);
    running.app.submit_domain_frame().expect("submit");

    let (connection, buffer_id) = peer
        .registrations
        .recv_timeout(Duration::from_secs(5))
        .expect("registration");
    assert_eq!(connection, 0);
    let record = peer
        .submissions
        .recv_timeout(Duration::from_secs(5))
        .expect("submission");
    assert_eq!(record.connection, 0);
    assert_eq!(record.submission.buffer_id, buffer_id);
    assert_eq!(record.submission.capability_generation, 1);
    assert_eq!(
        record.submission.damage,
        vec![Rect {
            x: 0,
            y: 0,
            width: WIDTH as i32,
            height: HEIGHT as i32
        }]
    );
    let request = record.request;
    let frame_id = record.submission.frame_id;
    let buffer = record.submission.buffer_id;
    assert!(!running.app.outputs().states()[0].is_reusable(buffer));

    send_message(&fd, accept_event(frame_id, 7, 1), request, 1);
    assert!(wait_for(
        &mut |app| app.outputs().states()[0]
            .settlement(request)
            .is_some_and(|settlement| settlement.accepted),
        &mut running.app,
        Duration::from_secs(5)
    ));
    assert!(
        !running.app.outputs().states()[0].is_reusable(buffer),
        "ACCEPTED is not a settlement"
    );

    send_message(&fd, presented_event(frame_id, 7, 2, false), request, 1);
    assert!(wait_for(
        &mut |app| app.outputs().states()[0]
            .settlement(request)
            .is_some_and(|settlement| settlement.terminal_reached()),
        &mut running.app,
        Duration::from_secs(5)
    ));
    assert!(!running.app.outputs().states()[0].is_reusable(buffer));

    send_message(
        &fd,
        reusable_event(frame_id, 7, buffer, 1, 3, false),
        request,
        1,
    );
    assert!(
        wait_for(
            &mut |app| app.outputs().states()[0]
                .settlement(request)
                .is_some_and(|settlement| settlement.tickets.contains(&1)),
            &mut running.app,
            Duration::from_secs(5)
        ),
        "the first reader ticket is applied before completion"
    );
    assert!(
        !running.app.outputs().states()[0].is_reusable(buffer),
        "a completing reusable receipt is still not the last reader"
    );

    send_message(
        &fd,
        reusable_event(frame_id, 7, buffer, 2, 4, true),
        request,
        1,
    );
    assert!(wait_for(
        &mut |app| app.outputs().states()[0].is_reusable(buffer),
        &mut running.app,
        Duration::from_secs(5)
    ));
    assert_eq!(
        running.app.outputs().states()[0].tracked_requests(),
        0,
        "a finished request is forgotten"
    );

    // A small local update is still a complete frame: the fixed server accepts
    // it only when the damage covers the whole buffer.
    damage_window(&mut running.app);
    running.app.submit_domain_frame().expect("second submit");
    let second = peer
        .submissions
        .recv_timeout(Duration::from_secs(5))
        .expect("a local update is accepted by the damage validator");
    assert_eq!(
        second.submission.damage,
        vec![Rect {
            x: 0,
            y: 0,
            width: WIDTH as i32,
            height: HEIGHT as i32
        }]
    );
    let second_request = second.request;
    let second_frame = second.submission.frame_id;
    let second_buffer = second.submission.buffer_id;
    send_message(&fd, accept_event(second_frame, 8, 10), second_request, 1);
    send_message(
        &fd,
        presented_event(second_frame, 8, 11, false),
        second_request,
        1,
    );
    send_message(
        &fd,
        reusable_event(second_frame, 8, second_buffer, 1, 12, true),
        second_request,
        1,
    );
    assert!(wait_for(
        &mut |app| app.outputs().states()[0].is_reusable(second_buffer),
        &mut running.app,
        Duration::from_secs(5)
    ));
    assert_eq!(running.app.outputs().states()[0].tracked_requests(), 0);

    running.app.shutdown_flag().store(true, Ordering::SeqCst);
    running.app.run().expect("run exits");
    drop(running.app);
    assert!(!running.ready.exists());
    assert!(!running.socket.exists());
}

#[test]
fn revocation_refuses_the_next_frame_and_keeps_the_ticket_unsettled() {
    let peer = Peer::start(1);
    let mut running = start_app(&peer, "revoke");
    let (_, fd) = peer
        .ready
        .recv_timeout(Duration::from_secs(5))
        .expect("peer ready");
    map_window(&mut running.app);
    running.app.submit_domain_frame().expect("submit");
    let record = peer
        .submissions
        .recv_timeout(Duration::from_secs(5))
        .expect("submission");
    let buffer = record.submission.buffer_id;

    send_message(
        &fd,
        Message::Revoked(Revoked {
            event_id: 1,
            domain_id: 3,
            authorization_generation: 2,
            barrier_id: 1,
            reason: Reason::Unavailable,
        }),
        0,
        1,
    );
    let shutdown = running.app.shutdown_flag();
    assert!(wait_for(
        &mut |_| shutdown.load(Ordering::SeqCst),
        &mut running.app,
        Duration::from_secs(5)
    ));
    assert!(running.app.outputs().states()[0].revoked());
    assert!(
        !running.app.outputs().states()[0].is_reusable(buffer),
        "an unsettled ticket stays on the revoked generation"
    );

    // The refusal is exercised through the production entry, not only by the
    // process being stopped.
    assert!(matches!(
        running.app.submit_domain_frame(),
        Err(AppError::OutputRevoked)
    ));
    assert!(!running.ready.exists());
    assert!(!running.socket.exists());
    assert!(
        peer.submissions
            .recv_timeout(Duration::from_millis(200))
            .is_err(),
        "a revoked output must not submit another frame"
    );
    running.app.run().expect("run exits");
}

#[test]
fn the_neighbour_domain_keeps_submitting_after_one_is_terminated() {
    let peer = Peer::start(2);

    // Both domains run at the same time; the first one is terminated while the
    // second keeps submitting.
    let mut first = start_app(&peer, "first");
    let (first_connection, first_fd) = peer
        .ready
        .recv_timeout(Duration::from_secs(5))
        .expect("first peer ready");
    assert_eq!(first_connection, 0);

    let mut second = start_app(&peer, "second");
    let (second_connection, second_fd) = peer
        .ready
        .recv_timeout(Duration::from_secs(5))
        .expect("second peer ready");
    assert_eq!(second_connection, 1);

    map_window(&mut first.app);
    first.app.submit_domain_frame().expect("first submit");
    let first_record = peer
        .submissions
        .recv_timeout(Duration::from_secs(5))
        .expect("first submission");
    assert_eq!(first_record.connection, 0);
    let first_buffer = first_record.submission.buffer_id;
    assert!(!first.app.outputs().states()[0].is_reusable(first_buffer));

    map_window(&mut second.app);
    second.app.submit_domain_frame().expect("second submit");
    let second_record = peer
        .submissions
        .recv_timeout(Duration::from_secs(5))
        .expect("second submission");
    assert_eq!(second_record.connection, 1);
    settle_frame(
        &mut second.app,
        &second_fd,
        second_record.request,
        second_record.submission.frame_id,
        7,
        second_record.submission.buffer_id,
        1,
    );

    // Terminate the first domain and confirm the second is unaffected.
    first.app.shutdown_flag().store(true, Ordering::SeqCst);
    first.app.run().expect("run exits");
    let first_socket = first.socket.clone();
    let first_ready = first.ready.clone();
    drop(first);
    drop(first_fd);
    assert!(!first_ready.exists());
    assert!(!first_socket.exists());

    map_window(&mut second.app);
    second
        .app
        .submit_domain_frame()
        .expect("second domain keeps submitting");
    let later = peer
        .submissions
        .recv_timeout(Duration::from_secs(5))
        .expect("later submission");
    assert_eq!(later.connection, 1, "the other domain is unaffected");
    settle_frame(
        &mut second.app,
        &second_fd,
        later.request,
        later.submission.frame_id,
        8,
        later.submission.buffer_id,
        10,
    );
    second.app.shutdown_flag().store(true, Ordering::SeqCst);
    second.app.run().expect("run exits");
}

#[test]
fn the_ready_file_reports_the_activated_producer() {
    let peer = Peer::start(1);
    let running = start_app(&peer, "generation");
    peer.ready
        .recv_timeout(Duration::from_secs(5))
        .expect("peer ready");
    let report: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&running.ready).expect("ready file"))
            .expect("ready json");
    assert_eq!(report["producer_id"], 10);
    assert_eq!(report["domain_id"], 3);
    assert_eq!(report["seat_id"], 1);
    assert_eq!(report["connection_generation"], 1);
}

#[test]
fn a_capability_withdrawal_after_a_valid_handshake_refuses_new_frames() {
    let peer = Peer::start(1);
    let mut running = start_app(&peer, "withdraw");
    let (_, fd) = peer
        .ready
        .recv_timeout(Duration::from_secs(5))
        .expect("peer ready");
    map_window(&mut running.app);
    running.app.submit_domain_frame().expect("submit");
    let record = peer
        .submissions
        .recv_timeout(Duration::from_secs(5))
        .expect("submission");
    settle_frame(
        &mut running.app,
        &fd,
        record.request,
        record.submission.frame_id,
        7,
        record.submission.buffer_id,
        1,
    );
    let submissions_before = peer.submissions.try_iter().count() + 1;
    // Consume the first frame's registration; nothing may be registered after
    // the capability is withdrawn.
    assert_eq!(peer.registrations.try_iter().count(), 1);
    let queries_before = peer.get_capability_calls();

    // A valid connection withdraws `buffer.v1`; the output still lists the
    // `buffer` mode, so only the negotiated set can refuse it. Later queries
    // must return this generation and set, as a real Seatloom does.
    peer.withdraw(2, &["input.v1"]);
    send_message(
        &fd,
        Message::CapabilitiesChanged(CapabilitiesChanged {
            event_id: 10,
            output_id: OUTPUT_ID,
            output_generation: OUTPUT_GENERATION,
            capability_generation: 2,
            capabilities: vec!["input.v1".to_string()],
            negotiated_generation: 2,
        }),
        0,
        1,
    );
    assert!(wait_for(
        &mut |app| app
            .output_diagnostics()
            .iter()
            .any(|diagnostic| diagnostic.render() == "output_refused: primary: not_announced"),
        &mut running.app,
        Duration::from_secs(5)
    ));

    map_window(&mut running.app);
    running
        .app
        .submit_domain_frame()
        .expect("service without the tier");
    assert!(
        peer.submissions
            .recv_timeout(Duration::from_millis(300))
            .is_err(),
        "a withdrawn capability must refuse registration and submission"
    );
    assert!(
        peer.get_capability_calls() > queries_before,
        "the refusal comes from a query of the current generation, not only from the cached notification"
    );
    assert_eq!(
        peer.registrations.try_iter().count(),
        0,
        "a refused output registers nothing"
    );
    assert_eq!(peer.submissions.try_iter().count(), 0);
    assert_eq!(submissions_before, 1);
}
