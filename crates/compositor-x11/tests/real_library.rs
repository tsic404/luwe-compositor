//! End-to-end check against a real `libxserver.so`.
//!
//! CI has no shared object installed, so the test skips unless
//! `LUWE_LIBXSERVER_PATH` names a built library. Locally it drives a real X11
//! setup, window map, property and GetImage path through the adapter and the
//! actual C ABI.

use std::fs;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use compositor_core::SessionModel;
use compositor_x11::xauthority::AuthorityEntry;
use compositor_x11::{X11Adapter, X11Config};

fn library_path() -> Option<PathBuf> {
    let path = std::env::var_os("LUWE_LIBXSERVER_PATH").map(PathBuf::from);
    if let Some(path) = &path {
        eprintln!("real libxserver: {}", path.display());
    }
    path
}

fn config(directory: &Path) -> X11Config {
    X11Config {
        display: 42,
        socket_dir: directory.to_path_buf(),
        authority_path: directory.join("Xauthority"),
        login_generation: 3,
        endpoint_generation: 99,
        login_session: "session-7.scope".to_string(),
        session_uid: nix::unistd::geteuid().as_raw(),
        proc_root: directory.join("proc"),
        root_width: 640,
        root_height: 480,
        max_queued_input: 64,
    }
}

fn write_process_fixture(config: &X11Config) {
    let process = config.proc_root.join(std::process::id().to_string());
    fs::create_dir_all(&process).expect("proc dir");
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
            "LUWE_LOGIN_GENERATION={}\0LUWE_COMPOSITOR_ENDPOINT_GENERATION={}\0",
            config.login_generation, config.endpoint_generation
        ),
    )
    .expect("environ");
}

fn read_cookie(path: &Path) -> Vec<u8> {
    let bytes = fs::read(path).expect("authority");
    AuthorityEntry::parse_first(&bytes).expect("entry").data
}

struct Client {
    stream: UnixStream,
    root: u32,
    id_base: u32,
}

impl Client {
    fn connect(path: &Path, cookie: &[u8]) -> Self {
        let mut stream = UnixStream::connect(path).expect("connect");
        stream.set_nonblocking(true).expect("nonblocking");
        let mut request = vec![0u8; 12];
        request[0] = b'l';
        put16(&mut request, 2, 11);
        let name = b"MIT-MAGIC-COOKIE-1";
        let name_padded = (name.len() + 3) & !3;
        let cookie_padded = (cookie.len() + 3) & !3;
        put16(&mut request, 6, name.len() as u16);
        put16(&mut request, 8, cookie.len() as u16);
        request.extend_from_slice(name);
        request.resize(request.len() + (name_padded - name.len()), 0);
        request.extend_from_slice(cookie);
        request.resize(request.len() + (cookie_padded - cookie.len()), 0);
        write_all(&mut stream, &request);
        let reply = read_setup(&mut stream);
        assert_eq!(reply[0], 1, "setup success");
        let id_base = read32(&reply, 12);
        let vendor_length = read16(&reply, 24) as usize;
        let vendor_padded = (vendor_length + 3) & !3;
        let formats = reply[29] as usize;
        let screen_start = 40 + vendor_padded + formats * 8;
        let root = read32(&reply, screen_start);
        Client {
            stream,
            root,
            id_base,
        }
    }

    fn next_id(&self, index: u32) -> u32 {
        self.id_base | index
    }

    fn send(&mut self, request: &[u8]) {
        write_all(&mut self.stream, request);
    }

    fn reply(&mut self) -> Vec<u8> {
        read_message(&mut self.stream)
    }

    fn intern(&mut self, name: &[u8]) -> u32 {
        let padded = (name.len() + 3) & !3;
        let mut request = vec![0u8; 8 + padded];
        request[0] = 16;
        put16(&mut request, 2, ((8 + padded) / 4) as u16);
        put16(&mut request, 4, name.len() as u16);
        request[8..8 + name.len()].copy_from_slice(name);
        self.send(&request);
        let reply = self.reply();
        read32(&reply, 8)
    }

    fn create_window(
        &mut self,
        window: u32,
        x: i16,
        y: i16,
        width: u16,
        height: u16,
        background: u32,
    ) {
        let mut request = vec![0u8; 32];
        request[0] = 1;
        put16(&mut request, 2, 8);
        put32(&mut request, 4, window);
        put32(&mut request, 8, self.root);
        put16(&mut request, 12, x as u16);
        put16(&mut request, 14, y as u16);
        put16(&mut request, 16, width);
        put16(&mut request, 18, height);
        put16(&mut request, 22, 1); // InputOutput
        put32(&mut request, 28, 1 << 1); // CWBackPixel
        request.extend_from_slice(&background.to_le_bytes());
        put16(&mut request, 2, 9);
        self.send(&request);
    }

    /// CirculateWindow(RaiseLowest) on the root: raise the bottom mapped
    /// child to the top, which makes the server resync surface stacking.
    fn raise_lowest(&mut self) {
        let mut request = vec![0u8; 8];
        request[0] = 13;
        request[1] = 0;
        put16(&mut request, 2, 2);
        put32(&mut request, 4, self.root);
        self.send(&request);
    }

    fn select_button_press(&mut self, window: u32) {
        let mut request = vec![0u8; 16];
        request[0] = 2; // ChangeWindowAttributes
        put16(&mut request, 2, 4);
        put32(&mut request, 4, window);
        put32(&mut request, 8, 1 << 11); // CWEventMask
        put32(&mut request, 12, (1 << 0) | (1 << 1) | (1 << 2) | (1 << 3));
        self.send(&request);
    }

    fn sync(&mut self) {
        let mut request = [0u8; 4];
        request[0] = 43;
        put16(&mut request, 2, 1);
        self.send(&request);
        let _ = self.reply();
    }

    fn grab_pointer(&mut self, window: u32) {
        let mut request = vec![0u8; 24];
        request[0] = 26;
        request[1] = 1;
        put16(&mut request, 2, 6);
        put32(&mut request, 4, window);
        put16(&mut request, 8, 0);
        request[10] = 1;
        request[11] = 1;
        self.send(&request);
        let reply = self.reply();
        assert_eq!(reply[1], 0, "client pointer grab failed");
    }

    fn change_property(&mut self, window: u32, property: u32, kind: u32, value: &[u8]) {
        let padded = (value.len() + 3) & !3;
        let mut request = vec![0u8; 24 + padded];
        request[0] = 18;
        put16(&mut request, 2, (6 + padded / 4) as u16);
        put32(&mut request, 4, window);
        put32(&mut request, 8, property);
        put32(&mut request, 12, kind);
        put32(&mut request, 16, 8);
        put32(&mut request, 20, value.len() as u32);
        request[24..24 + value.len()].copy_from_slice(value);
        self.send(&request);
    }

    fn map_window(&mut self, window: u32) {
        let mut request = vec![0u8; 8];
        request[0] = 8;
        put16(&mut request, 2, 2);
        put32(&mut request, 4, window);
        self.send(&request);
    }
}

fn write_all(stream: &mut UnixStream, mut bytes: &[u8]) {
    while !bytes.is_empty() {
        match stream.write(bytes) {
            Ok(0) => panic!("closed"),
            Ok(written) => bytes = &bytes[written..],
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(error) => panic!("write: {error}"),
        }
    }
}

fn read_setup(stream: &mut UnixStream) -> Vec<u8> {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut header = [0u8; 8];
    read_exact(stream, &mut header, deadline);
    let length = read16(&header, 6) as usize * 4;
    let mut message = vec![0u8; 8 + length];
    message[..8].copy_from_slice(&header);
    read_exact(stream, &mut message[8..], deadline);
    message
}

fn read_message(stream: &mut UnixStream) -> Vec<u8> {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut header = [0u8; 32];
    read_exact(stream, &mut header, deadline);
    let length = read32(&header, 4) as usize * 4;
    let mut message = vec![0u8; 32 + length];
    message[..32].copy_from_slice(&header);
    read_exact(stream, &mut message[32..], deadline);
    message
}

fn read_exact(stream: &mut UnixStream, buffer: &mut [u8], deadline: Instant) {
    let mut filled = 0;
    while filled < buffer.len() {
        match stream.read(&mut buffer[filled..]) {
            Ok(0) => panic!("eof"),
            Ok(read) => filled += read,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(Instant::now() < deadline, "client read timeout");
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(error) => panic!("read: {error}"),
        }
    }
}

fn read16(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([bytes[offset], bytes[offset + 1]])
}

fn read32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

fn put16(bytes: &mut [u8], offset: usize, value: u16) {
    bytes[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
}

fn put32(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

fn wait_for(
    adapter: &mut X11Adapter,
    model: &mut SessionModel,
    what: &str,
    mut predicate: impl FnMut(&SessionModel) -> bool,
) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !predicate(model) {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        adapter.poll(model).expect("poll");
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn real_library_maps_x11_window_facts_and_pixels() {
    let Some(library) = library_path() else {
        eprintln!("skipping: LUWE_LIBXSERVER_PATH is not set");
        return;
    };
    if !library.exists() {
        eprintln!("skipping: {} does not exist", library.display());
        return;
    }
    let directory = tempfile::tempdir().expect("temp dir");
    let config = config(directory.path());
    write_process_fixture(&config);
    let mut model = SessionModel::new(1);
    let mut adapter =
        X11Adapter::start_with_library_path(config.clone(), &mut model, &library).expect("start");
    let cookie = read_cookie(&config.authority_path);
    let stop = Arc::new(AtomicBool::new(false));
    let (started_tx, started_rx) = mpsc::channel();
    let socket = config.socket_path();
    let client_stop = stop.clone();
    let client = std::thread::spawn(move || {
        let mut client = Client::connect(&socket, &cookie);
        let window = client.next_id(2);
        client.create_window(window, 0, 0, 64, 48, 0x00ff0000);
        let wm_class = client.intern(b"WM_CLASS");
        client.change_property(window, wm_class, 31, b"xclock\0XClock\0");
        let wm_name = client.intern(b"WM_NAME");
        client.change_property(window, wm_name, 31, b"Clock\0");
        client.map_window(window);
        let _ = started_tx.send(());
        while !client_stop.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(2));
        }
        drop(client);
    });

    wait_for(&mut adapter, &mut model, "mapped window", |model| {
        model.windows().iter().any(|window| window.mapped)
    });
    assert_eq!(model.windows().len(), 1);
    let snapshot = model
        .windows()
        .into_iter()
        .find(|window| window.mapped)
        .expect("window");
    assert_eq!(snapshot.geometry.width, 64);
    assert_eq!(snapshot.geometry.height, 48);
    assert_eq!(snapshot.title.as_deref(), Some("Clock"));
    let class = snapshot.wm_class.expect("wm_class");
    assert_eq!(class.instance, "xclock");
    assert_eq!(class.class, "XClock");

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut captured = false;
    while !captured {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for source pixels"
        );
        adapter.poll(&mut model).expect("poll");
        if let Some(window) = model.windows().into_iter().find(|window| window.mapped) {
            if let Some(surface) = model.surface(window.surface) {
                captured = adapter.source(window.surface, surface.revision).is_some();
            }
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    let surface = model.surface(snapshot.surface).expect("surface");
    assert!(surface.revision >= 1);
    let pixels = adapter
        .source(snapshot.surface, surface.revision)
        .expect("source pixels");
    assert_eq!(pixels.width, 64);
    assert_eq!(pixels.height, 48);
    assert_eq!(&pixels.bytes[..4], &[0x00, 0x00, 0xff, 0x00]);

    let _ = started_rx.recv_timeout(Duration::from_secs(1));
    stop.store(true, Ordering::SeqCst);
    client.join().expect("client thread");
    wait_for(&mut adapter, &mut model, "window cleanup", |model| {
        model.windows().is_empty()
    });
    adapter.shutdown(&mut model);
    assert!(!config.socket_path().exists());
    assert!(!config.authority_path.exists());
}

/// Poll until a mapped window has captured source pixels; the returned tuple
/// is the source geometry, stride and pixel bytes.
fn wait_for_source(
    adapter: &mut X11Adapter,
    model: &mut SessionModel,
    window_hint: impl Fn(&SessionModel) -> Option<compositor_core::WindowId>,
) -> (u32, u32, u32, Vec<u8>) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        adapter.poll(model).expect("poll");
        if let Some(window) = window_hint(model) {
            if let Some(snapshot) = model.window(window) {
                if let Some(surface) = model.surface(snapshot.surface) {
                    if let Some(source) = adapter.source(snapshot.surface, surface.revision) {
                        return (
                            source.width,
                            source.height,
                            source.stride,
                            source.bytes.to_vec(),
                        );
                    }
                }
            }
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    panic!("timed out waiting for captured source");
}

#[test]
fn real_library_captures_a_640x480_window_without_dropping_the_xwm() {
    let Some(library) = library_path() else {
        eprintln!("skipping: LUWE_LIBXSERVER_PATH is not set");
        return;
    };
    let directory = tempfile::tempdir().expect("temp dir");
    let config = config(directory.path());
    write_process_fixture(&config);
    let mut model = SessionModel::new(1);
    let mut adapter =
        X11Adapter::start_with_library_path(config.clone(), &mut model, &library).expect("start");
    let cookie = read_cookie(&config.authority_path);
    let stop = Arc::new(AtomicBool::new(false));
    let socket = config.socket_path();
    let client_stop = stop.clone();
    let client = std::thread::spawn(move || {
        let mut client = Client::connect(&socket, &cookie);
        let window = client.next_id(2);
        client.create_window(window, 0, 0, 640, 480, 0x00ff0000);
        client.map_window(window);
        while !client_stop.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(2));
        }
    });
    let window = {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            adapter.poll(&mut model).expect("poll");
            if let Some(window) = model.windows().into_iter().find(|window| window.mapped) {
                break window;
            }
            assert!(Instant::now() < deadline, "window did not map");
            std::thread::sleep(Duration::from_millis(2));
        }
    };
    assert_eq!((window.geometry.width, window.geometry.height), (640, 480));
    let (source_width, source_height, source_stride, source_bytes) =
        wait_for_source(&mut adapter, &mut model, |model| {
            model
                .windows()
                .into_iter()
                .find(|window| window.mapped)
                .map(|window| window.id)
        });
    assert_eq!(
        (source_width, source_height, source_stride),
        (640, 480, 2560)
    );
    assert_eq!(source_bytes.len(), 640 * 480 * 4);
    let surface = model.surface(window.surface).expect("surface");
    for _ in 0..3 {
        adapter.poll(&mut model).expect("poll");
        assert!(
            adapter.source(window.surface, surface.revision).is_some(),
            "the XWM connection was lost after a normal capture"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    stop.store(true, Ordering::SeqCst);
    client.join().expect("client thread");
}

#[test]
fn real_library_captures_an_edge_window_and_keeps_the_xwm() {
    let Some(library) = library_path() else {
        eprintln!("skipping: LUWE_LIBXSERVER_PATH is not set");
        return;
    };
    let directory = tempfile::tempdir().expect("temp dir");
    let config = config(directory.path());
    write_process_fixture(&config);
    let mut model = SessionModel::new(1);
    let mut adapter =
        X11Adapter::start_with_library_path(config.clone(), &mut model, &library).expect("start");
    let cookie = read_cookie(&config.authority_path);
    let stop = Arc::new(AtomicBool::new(false));
    let socket = config.socket_path();
    let client_stop = stop.clone();
    let client = std::thread::spawn(move || {
        let mut client = Client::connect(&socket, &cookie);
        let window = client.next_id(2);
        client.create_window(window, 600, 440, 100, 80, 0x00ff0000);
        client.map_window(window);
        while !client_stop.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(2));
        }
    });
    let window = {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            adapter.poll(&mut model).expect("poll");
            if let Some(window) = model.windows().into_iter().find(|window| window.mapped) {
                break window;
            }
            assert!(Instant::now() < deadline, "window did not map");
            std::thread::sleep(Duration::from_millis(2));
        }
    };
    assert_eq!(
        (
            window.geometry.x,
            window.geometry.y,
            window.geometry.width,
            window.geometry.height
        ),
        (600, 440, 100, 80)
    );
    let (source_width, source_height, _stride, _bytes) =
        wait_for_source(&mut adapter, &mut model, |model| {
            model
                .windows()
                .into_iter()
                .find(|window| window.mapped)
                .map(|window| window.id)
        });
    assert_eq!((source_width, source_height), (100, 80));
    let surface = model.surface(window.surface).expect("surface");
    for _ in 0..3 {
        adapter.poll(&mut model).expect("poll");
        assert!(
            adapter.source(window.surface, surface.revision).is_some(),
            "the XWM connection was lost after an edge capture"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    stop.store(true, Ordering::SeqCst);
    client.join().expect("client thread");
}

#[test]
fn real_library_delivers_domain_button_input_to_the_x_window() {
    let Some(library) = library_path() else {
        eprintln!("skipping: LUWE_LIBXSERVER_PATH is not set");
        return;
    };
    let directory = tempfile::tempdir().expect("temp dir");
    let config = config(directory.path());
    write_process_fixture(&config);
    let mut model = SessionModel::new(1);
    let mut adapter =
        X11Adapter::start_with_library_path(config.clone(), &mut model, &library).expect("start");
    let cookie = read_cookie(&config.authority_path);
    let stop = Arc::new(AtomicBool::new(false));
    let events = Arc::new(std::sync::Mutex::new(Vec::<(u8, u8, u32, i16, i16)>::new()));
    let (xid_tx, xid_rx) = mpsc::channel();
    let socket = config.socket_path();
    let client_stop = stop.clone();
    let client_events = events.clone();
    let client = std::thread::spawn(move || {
        let mut client = Client::connect(&socket, &cookie);
        let window = client.next_id(2);
        xid_tx.send(window).expect("xid");
        client.create_window(window, 0, 0, 64, 48, 0x00ff0000);
        client.select_button_press(window);
        client.map_window(window);
        client.stream.set_nonblocking(true).expect("nonblocking");
        let mut pending: Vec<u8> = Vec::new();
        while !client_stop.load(Ordering::SeqCst) {
            let mut chunk = [0u8; 128];
            match client.stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(read) => pending.extend_from_slice(&chunk[..read]),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(1));
                    continue;
                }
                Err(error) => panic!("client read: {error}"),
            }
            while pending.len() >= 32 {
                let frame: Vec<u8> = pending.drain(..32).collect();

                if matches!(frame[0], 2..=5) {
                    client_events.lock().unwrap().push((
                        frame[0],
                        frame[1],
                        read32(&frame, 12),
                        read16(&frame, 24) as i16,
                        read16(&frame, 26) as i16,
                    ));
                }
            }
        }
    });
    let window = {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            adapter.poll(&mut model).expect("poll");
            if let Some(window) = model.windows().into_iter().find(|window| window.mapped) {
                break window;
            }
            assert!(Instant::now() < deadline, "window did not map");
            std::thread::sleep(Duration::from_millis(2));
        }
    };
    let client_window = xid_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("client xid");
    let _ = wait_for_source(&mut adapter, &mut model, |model| {
        model
            .windows()
            .into_iter()
            .find(|window| window.mapped)
            .map(|window| window.id)
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    // A button pair and a key pair arriving in one SDK drain must still
    // reach the client in order, not cancel each other as an undelivered pair.
    model
        .set_keyboard_focus(Some(window.id))
        .expect("focus x window");
    adapter.pointer_motion(&model, Some(window.id), compositor_core::Point::new(10, 20));
    adapter.pointer_button(&model, Some(window.id), Some(1), true);
    adapter.pointer_button(&model, Some(window.id), Some(1), false);
    adapter.key(&model, 38, true);
    adapter.key(&model, 38, false);
    loop {
        adapter.poll(&mut model).expect("poll");
        let seen = events.lock().unwrap().clone();
        if seen.len() >= 4 {
            assert_eq!(seen[0], (4, 1, client_window, 10, 20));
            assert_eq!(seen[1], (5, 1, client_window, 10, 20));
            assert_eq!(seen[2], (2, 38, client_window, 10, 20));
            assert_eq!(seen[3], (3, 38, client_window, 10, 20));
            break;
        }
        assert!(
            Instant::now() < deadline,
            "same-drain press/release pair was lost"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    events.lock().unwrap().clear();
    adapter.pointer_motion(&model, Some(window.id), compositor_core::Point::new(10, 20));
    adapter.pointer_button(&model, Some(window.id), Some(1), true);
    loop {
        adapter.poll(&mut model).expect("poll");
        if !events.lock().unwrap().is_empty() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "no button press reached the X client"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    adapter.key(&model, 38, true);
    loop {
        adapter.poll(&mut model).expect("poll");
        if events.lock().unwrap().len() >= 2 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "no key press reached the X client"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    let wayland_client = model.begin_client(9, config.session_uid);
    let wayland_surface = model
        .create_surface(wayland_client)
        .expect("wayland surface");
    let wayland = model
        .create_window(wayland_surface, None, None)
        .expect("wayland window");
    model
        .map_window(wayland, compositor_core::Rect::new(0, 0, 10, 10))
        .expect("wayland map");
    model
        .set_keyboard_focus(Some(wayland))
        .expect("wayland focus");

    adapter.pointer_motion(&model, Some(wayland), compositor_core::Point::new(5, 5));
    adapter.pointer_button(&model, Some(wayland), Some(1), false);
    adapter.key(&model, 38, false);
    loop {
        adapter.poll(&mut model).expect("poll");
        let seen = events.lock().unwrap().clone();
        if seen.len() >= 4 {
            assert_eq!(seen[0], (4, 1, client_window, 10, 20));
            assert_eq!(seen[1], (2, 38, client_window, 10, 20));
            assert_eq!(
                seen[2],
                (5, 1, client_window, 10, 20),
                "the original X window did not receive the button release"
            );
            assert_eq!(
                seen[3],
                (3, 38, client_window, 10, 20),
                "the original X window did not receive the key release"
            );
            break;
        }
        assert!(
            Instant::now() < deadline,
            "releases did not reach the X client after the switch"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    let before = events.lock().unwrap().len();
    adapter.pointer_button(&model, Some(wayland), Some(1), true);
    adapter.key(&model, 39, true);
    for _ in 0..5 {
        adapter.poll(&mut model).expect("poll");
    }
    assert_eq!(
        events.lock().unwrap().len(),
        before,
        "new Wayland input was injected into X"
    );
    stop.store(true, Ordering::SeqCst);
    client.join().expect("client thread");
}

#[test]
fn restack_and_input_in_one_round_keep_model_pixels_and_receiver_aligned() {
    let Some(library) = library_path() else {
        eprintln!("skipping: LUWE_LIBXSERVER_PATH is not set");
        return;
    };
    let directory = tempfile::tempdir().expect("temp dir");
    let mut config = config(directory.path());
    config.max_queued_input = 1;
    write_process_fixture(&config);
    let mut model = SessionModel::new(1);
    let mut adapter =
        X11Adapter::start_with_library_path(config.clone(), &mut model, &library).expect("start");
    let cookie = read_cookie(&config.authority_path);
    let stop = Arc::new(AtomicBool::new(false));
    let socket = config.socket_path();
    let client_stop = stop.clone();
    let (started_tx, started_rx) = mpsc::channel::<(u32, u32)>();
    let (restack_tx, restack_rx) = mpsc::channel::<()>();
    let (event_tx, event_rx) = mpsc::channel::<(u8, u32, i16, i16)>();
    let client = std::thread::spawn(move || {
        let mut client = Client::connect(&socket, &cookie);
        let first = client.next_id(2);
        let second = client.next_id(3);
        client.create_window(first, 0, 0, 64, 48, 0x00ff0000);
        client.select_button_press(first);
        client.create_window(second, 0, 0, 64, 48, 0x0000ff00);
        client.select_button_press(second);
        client.map_window(first);
        client.map_window(second);
        started_tx.send((first, second)).expect("started");
        restack_rx.recv().expect("restack command");
        client.raise_lowest();
        client.stream.set_nonblocking(true).expect("nonblocking");
        let mut pending: Vec<u8> = Vec::new();
        while !client_stop.load(Ordering::SeqCst) {
            let mut chunk = [0u8; 128];
            match client.stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(read) => pending.extend_from_slice(&chunk[..read]),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(1));
                    continue;
                }
                Err(error) => panic!("client read: {error}"),
            }
            while pending.len() >= 32 {
                let frame: Vec<u8> = pending.drain(..32).collect();
                if frame[0] == 4 || frame[0] == 5 {
                    let _ = event_tx.send((
                        frame[0],
                        read32(&frame, 12),
                        read16(&frame, 24) as i16,
                        read16(&frame, 26) as i16,
                    ));
                }
            }
        }
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    let (first_xid, _second_xid) = loop {
        adapter.poll(&mut model).expect("poll");
        if let Ok(ids) = started_rx.try_recv() {
            break ids;
        }
        assert!(Instant::now() < deadline, "client did not start");
        std::thread::sleep(Duration::from_millis(2));
    };
    while model
        .windows()
        .iter()
        .filter(|window| window.mapped)
        .count()
        < 2
    {
        adapter.poll(&mut model).expect("poll");
        assert!(Instant::now() < deadline, "windows did not map");
        std::thread::sleep(Duration::from_millis(2));
    }
    let initial = model.stacking_order().to_vec();
    let first_window = initial[0];
    let old_top = initial[1];
    restack_tx.send(()).expect("restack");

    // The SDK decides on the old stack before the adapter consumes the
    // restack, so the press is still pending when the new tree arrives.
    let _ = model.pointer_motion(compositor_core::Point::new(10, 20));
    adapter.pointer_motion(&model, Some(old_top), compositor_core::Point::new(10, 20));
    adapter.pointer_button(&model, Some(old_top), Some(1), true);
    let _ = model.pointer_button(true);
    let _ = adapter.flush_input_for_test(&mut model);
    assert!(
        !adapter.flush_input_for_test(&mut model),
        "the real seat queue did not reach INJECT_LIMIT"
    );
    adapter.poll(&mut model).expect("poll");
    assert_eq!(
        model.hit_test(compositor_core::Point::new(10, 20)),
        Some(first_window),
        "the restack did not become the current domain target"
    );
    assert_eq!(model.pointer_focus(), Some(first_window));
    assert_eq!(model.keyboard_focus(), Some(first_window));
    assert!(
        event_rx.try_recv().is_err(),
        "the pending press was replayed against the new top"
    );

    adapter.pointer_motion(
        &model,
        Some(first_window),
        compositor_core::Point::new(10, 20),
    );
    adapter.pointer_button(&model, Some(first_window), Some(1), true);
    let event = loop {
        adapter.poll(&mut model).expect("poll");
        if let Ok(event) = event_rx.recv_timeout(Duration::from_millis(10)) {
            break event;
        }
        assert!(
            Instant::now() < deadline,
            "no button event reached the X client"
        );
        std::thread::sleep(Duration::from_millis(2));
    };
    assert_eq!(event.0, 4);
    assert_eq!(event.1, first_xid, "the wrong X window received the button");
    assert_eq!((event.2, event.3), (10, 20));
    assert_eq!(
        model.hit_test(compositor_core::Point::new(10, 20)),
        Some(first_window)
    );

    let mut pixels = vec![0u8; 640 * 480 * 4];
    compositor_output::raster::compose(&mut pixels, 640, 480, 640 * 4, &model, &adapter)
        .expect("compose");
    let offset = (20 * 640 + 10) as usize * 4;
    let top_pixel = u32::from_le_bytes(pixels[offset..offset + 4].try_into().expect("pixel"));
    assert_eq!(
        top_pixel, 0xffff0000,
        "composed pixels disagreed with the receiving window"
    );

    stop.store(true, Ordering::SeqCst);
    client.join().expect("client thread");
}

#[test]
fn real_library_releases_to_the_original_window_under_an_existing_grab() {
    let Some(library) = library_path() else {
        eprintln!("skipping: LUWE_LIBXSERVER_PATH is not set");
        return;
    };
    let directory = tempfile::tempdir().expect("temp dir");
    let config = config(directory.path());
    write_process_fixture(&config);
    let mut model = SessionModel::new(1);
    let mut adapter =
        X11Adapter::start_with_library_path(config.clone(), &mut model, &library).expect("start");
    let cookie = read_cookie(&config.authority_path);
    let stop = Arc::new(AtomicBool::new(false));
    let events = Arc::new(std::sync::Mutex::new(Vec::<(u8, u8, u32, i16, i16)>::new()));
    let (client_window_tx, client_window_rx) = mpsc::channel();
    let (grabbed_tx, grabbed_rx) = mpsc::channel();
    let socket = config.socket_path();
    let client_stop = stop.clone();
    let client_events = events.clone();
    let client = std::thread::spawn(move || {
        let mut client = Client::connect(&socket, &cookie);
        let window = client.next_id(2);
        client.create_window(window, 0, 0, 64, 48, 0x00ff0000);
        client.select_button_press(window);
        client.map_window(window);
        client_window_tx.send(window).expect("window id");
        client.sync();
        client.grab_pointer(window);
        grabbed_tx.send(()).expect("grabbed");
        client.stream.set_nonblocking(true).expect("nonblocking");
        let mut pending: Vec<u8> = Vec::new();
        while !client_stop.load(Ordering::SeqCst) {
            let mut chunk = [0u8; 128];
            match client.stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(read) => pending.extend_from_slice(&chunk[..read]),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(1));
                    continue;
                }
                Err(error) => panic!("client read: {error}"),
            }
            while pending.len() >= 32 {
                let frame: Vec<u8> = pending.drain(..32).collect();
                if frame[0] == 4 || frame[0] == 5 {
                    client_events.lock().unwrap().push((
                        frame[0],
                        frame[1],
                        read32(&frame, 12),
                        read16(&frame, 24) as i16,
                        read16(&frame, 26) as i16,
                    ));
                }
            }
        }
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut client_window = None;
    let mut grabbed = false;
    let window = loop {
        adapter.poll(&mut model).expect("poll");
        if client_window.is_none() {
            client_window = client_window_rx.try_recv().ok();
        }
        if !grabbed && grabbed_rx.try_recv().is_ok() {
            grabbed = true;
        }
        if grabbed && client_window.is_some() {
            if let Some(window) = model.windows().into_iter().find(|window| window.mapped) {
                break window;
            }
        }
        assert!(
            Instant::now() < deadline,
            "window did not map or grab was not established"
        );
        std::thread::sleep(Duration::from_millis(2));
    };
    let client_window = client_window.expect("client window");
    let _ = wait_for_source(&mut adapter, &mut model, |model| {
        model
            .windows()
            .into_iter()
            .find(|window| window.mapped)
            .map(|window| window.id)
    });
    adapter.pointer_motion(&model, Some(window.id), compositor_core::Point::new(10, 20));
    adapter.pointer_button(&model, Some(window.id), Some(1), true);
    loop {
        adapter.poll(&mut model).expect("poll");
        if !events.lock().unwrap().is_empty() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "no button press reached the grabbing client"
        );
        std::thread::sleep(Duration::from_millis(2));
    }

    let wayland_client = model.begin_client(9, config.session_uid);
    let wayland_surface = model
        .create_surface(wayland_client)
        .expect("wayland surface");
    let wayland = model
        .create_window(wayland_surface, None, None)
        .expect("wayland window");
    model
        .map_window(wayland, compositor_core::Rect::new(0, 0, 10, 10))
        .expect("wayland map");
    model
        .set_keyboard_focus(Some(wayland))
        .expect("wayland focus");
    adapter.pointer_motion(&model, Some(wayland), compositor_core::Point::new(5, 5));
    adapter.pointer_button(&model, Some(wayland), Some(1), false);
    loop {
        adapter.poll(&mut model).expect("poll");
        let seen = events.lock().unwrap().clone();
        if seen.len() >= 2 {
            assert_eq!(seen[0], (4, 1, client_window, 10, 20));
            assert_eq!(
                seen[1],
                (5, 1, client_window, 10, 20),
                "the grabbing client did not receive the paired release"
            );
            break;
        }
        assert!(
            Instant::now() < deadline,
            "no button release reached the grabbing client"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    let before = events.lock().unwrap().len();
    adapter.pointer_button(&model, Some(wayland), Some(1), true);
    for _ in 0..5 {
        adapter.poll(&mut model).expect("poll");
    }
    assert_eq!(
        events.lock().unwrap().len(),
        before,
        "new Wayland input was injected into the grabbed X client"
    );

    stop.store(true, Ordering::SeqCst);
    client.join().expect("client thread");
}
