use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex};
use std::thread;

use super::*;
use crate::backend::{InjectInput, WindowResolution};

#[derive(Default)]
struct Log {
    selection_owner: Option<(u32, u32)>,
    sent_events: usize,
    focus: Vec<u32>,
    created: Vec<u32>,
}

struct NoopBackend;

impl XServerBackend for NoopBackend {
    fn adopt_stream(
        &mut self,
        _stream: UnixStream,
        _role: u32,
    ) -> Result<(), crate::backend::X11Error> {
        Ok(())
    }

    fn dispatch(&mut self, _budget: u32) -> u32 {
        0
    }

    fn next_event(
        &mut self,
    ) -> Result<Option<crate::backend::BackendEvent>, crate::backend::X11Error> {
        Ok(None)
    }

    fn resolve_window(&mut self, _result: &WindowResolution) -> u32 {
        0
    }

    fn inject(&mut self, _input: InjectInput) -> u32 {
        0
    }

    fn shutdown(&mut self) {}
}

fn read_exact(stream: &mut UnixStream, buffer: &mut [u8]) {
    stream.read_exact(buffer).expect("server read");
}

fn read_request(stream: &mut UnixStream) -> Option<Vec<u8>> {
    let mut header = [0u8; 4];
    match stream.read_exact(&mut header) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => return None,
        Err(error) => panic!("header: {error}"),
    }
    let length = u16::from_le_bytes([header[2], header[3]]) as usize * 4;
    let mut request = vec![0u8; length];
    request[..4].copy_from_slice(&header);
    read_exact(stream, &mut request[4..]);
    Some(request)
}

fn reply_message(sequence: u16, format: u8, body: &[u8]) -> Vec<u8> {
    let mut message = vec![0u8; 32 + body.len()];
    message[0] = 1;
    message[1] = format;
    put_u16(&mut message, 2, sequence);
    put_u32(&mut message, 4, (body.len() / 4) as u32);
    message[32..].copy_from_slice(body);
    message
}

struct FakeXServer {
    stream: UnixStream,
    atoms: HashMap<String, u32>,
    next_atom: u32,
    sequence: u16,
    log: Arc<Mutex<Log>>,
    delete_atom: Option<u32>,
}

impl FakeXServer {
    fn atom(&mut self, name: &str) -> u32 {
        if let Some(atom) = self.atoms.get(name) {
            return *atom;
        }
        let atom = self.next_atom;
        self.next_atom += 1;
        self.atoms.insert(name.to_string(), atom);
        if name == "WM_DELETE_WINDOW" {
            self.delete_atom = Some(atom);
        }
        atom
    }

    fn run(mut self) {
        let mut setup = [0u8; 12];
        read_exact(&mut self.stream, &mut setup);
        let name_len = u16::from_le_bytes([setup[6], setup[7]]) as usize;
        let data_len = u16::from_le_bytes([setup[8], setup[9]]) as usize;
        let mut auth = vec![0u8; (name_len + 3) & !3];
        read_exact(&mut self.stream, &mut auth);
        let mut data = vec![0u8; (data_len + 3) & !3];
        read_exact(&mut self.stream, &mut data);

        let mut setup_reply = vec![0u8; 44];
        setup_reply[0] = 1;
        put_u16(&mut setup_reply, 2, 11);
        put_u16(&mut setup_reply, 6, 9);
        put_u32(&mut setup_reply, 8, 1);
        put_u32(&mut setup_reply, 12, 0x0100_0000);
        put_u32(&mut setup_reply, 16, 0x0003_ffff);
        put_u32(&mut setup_reply, 40, 0x25);
        self.stream.write_all(&setup_reply).expect("setup reply");

        while let Some(request) = read_request(&mut self.stream) {
            let sequence = self.sequence;
            self.sequence = self.sequence.wrapping_add(1);
            match request[0] {
                16 => {
                    let length = u16::from_le_bytes([request[4], request[5]]) as usize;
                    let name = String::from_utf8_lossy(&request[8..8 + length]).into_owned();
                    let atom = self.atom(&name);
                    let mut message = reply_message(sequence, 0, &[]);
                    put_u32(&mut message, 8, atom);
                    self.stream.write_all(&message).expect("atom reply");
                }
                2 | 1 | 22 | 25 | 42 | 4 | 8 | 18 => match request[0] {
                    1 => self
                        .log
                        .lock()
                        .unwrap()
                        .created
                        .push(read_u32(&request, 4).unwrap_or(0)),
                    22 => {
                        self.log.lock().unwrap().selection_owner = Some((
                            read_u32(&request, 4).unwrap_or(0),
                            read_u32(&request, 8).unwrap_or(0),
                        ));
                    }
                    25 => self.log.lock().unwrap().sent_events += 1,
                    42 => self
                        .log
                        .lock()
                        .unwrap()
                        .focus
                        .push(read_u32(&request, 4).unwrap_or(0)),
                    _ => {}
                },
                20 => {
                    let property = read_u32(&request, 8).unwrap_or(0);
                    let atom_name = self
                        .atoms
                        .iter()
                        .find(|(_, atom)| **atom == property)
                        .map(|(name, _)| name.clone())
                        .unwrap_or_default();
                    let message = match atom_name.as_str() {
                        "WM_NAME" => {
                            let mut message = reply_message(sequence, 8, &[0u8; 8]);
                            put_u32(&mut message, 4, 2);
                            put_u32(&mut message, 8, 31);
                            put_u32(&mut message, 16, 6);
                            message[32..38].copy_from_slice(b"Clock\0");
                            message
                        }
                        "WM_CLASS" => {
                            let value = b"xclock\0XClock\0";
                            let mut message = reply_message(sequence, 8, &[0u8; 16]);
                            put_u32(&mut message, 4, 4);
                            put_u32(&mut message, 8, 31);
                            put_u32(&mut message, 16, value.len() as u32);
                            message[32..32 + value.len()].copy_from_slice(value);
                            message
                        }
                        "WM_PROTOCOLS" => {
                            let mut message = reply_message(sequence, 32, &[0u8; 4]);
                            put_u32(&mut message, 4, 1);
                            put_u32(&mut message, 8, 4);
                            put_u32(&mut message, 16, 1);
                            put_u32(&mut message, 32, self.delete_atom.unwrap_or(0));
                            message
                        }
                        _ => reply_message(sequence, 0, &[]),
                    };
                    self.stream.write_all(&message).expect("property reply");
                }
                43 => {
                    let message = reply_message(sequence, 0, &[]);
                    self.stream.write_all(&message).expect("focus reply");
                }
                73 => {
                    let width = u16::from_le_bytes([request[12], request[13]]) as usize;
                    let height = u16::from_le_bytes([request[14], request[15]]) as usize;
                    let pixels = vec![0x00, 0x00, 0xff, 0x00]
                        .into_iter()
                        .cycle()
                        .take(width * height * 4)
                        .collect::<Vec<_>>();
                    let mut message = vec![0u8; 32 + pixels.len()];
                    message[0] = 1;
                    message[1] = 24;
                    put_u16(&mut message, 2, sequence);
                    put_u32(&mut message, 4, (width * height) as u32);
                    message[32..].copy_from_slice(&pixels);
                    self.stream.write_all(&message).expect("image reply");
                }
                _ => {}
            }
        }
    }
}

fn spawn_server() -> (UnixStream, Arc<Mutex<Log>>, thread::JoinHandle<()>) {
    let (host, server) = UnixStream::pair().expect("pair");
    let log = Arc::new(Mutex::new(Log::default()));
    let server = FakeXServer {
        stream: server,
        atoms: HashMap::new(),
        next_atom: 0x40,
        sequence: 1,
        log: log.clone(),
        delete_atom: None,
    };
    let handle = thread::spawn(move || server.run());
    (host, log, handle)
}

#[test]
fn abi_records_match_the_public_header() {
    assert!(crate::backend::abi_layout_ok());
}

#[test]
fn wm_class_pair_is_decoded() {
    let class = test_decode_wm_class(b"xclock\0XClock\0").expect("class");
    assert_eq!(class.instance, "xclock");
    assert_eq!(class.class, "XClock");
}

#[test]
fn single_field_wm_class_uses_it_for_both() {
    let class = test_decode_wm_class(b"mousepad\0").expect("class");
    assert_eq!(class.instance, "mousepad");
    assert_eq!(class.class, "mousepad");
}

#[test]
fn empty_wm_class_is_absent() {
    assert_eq!(test_decode_wm_class(b"\0"), None);
    assert_eq!(test_decode_wm_class(b""), None);
}

#[test]
fn xwm_setup_reads_properties_closes_and_captures_through_the_wire() {
    let (host, log, handle) = spawn_server();
    let mut backend = NoopBackend;
    let mut client = XwmClient::connect(host, &mut backend).expect("connect");
    assert_eq!(client.root(), 0x25);
    {
        let log = log.lock().unwrap();
        assert_eq!(log.selection_owner, Some((0x0100_0001, 0x40)));
        assert_eq!(log.created, vec![0x0100_0001]);
    }

    let properties = client.properties(&mut backend, 0x0300_0000);
    assert_eq!(properties.title.as_deref(), Some("Clock"));
    assert_eq!(
        properties.wm_class,
        Some(WmClass {
            instance: "xclock".to_string(),
            class: "XClock".to_string()
        })
    );
    assert!(properties.declares_delete_window);

    assert!(client.request_close(&mut backend, 0x0300_0000, true));
    assert!(!client.request_close(&mut backend, 0x0300_0000, false));
    let _ = client.properties(&mut backend, 0x0300_0000);
    assert_eq!(log.lock().unwrap().sent_events, 1);

    client.set_input_focus(&mut backend, Some((0x0300_0000, 1)));
    client.set_input_focus(&mut backend, Some((0x0300_0000, 1)));
    client.set_input_focus(&mut backend, Some((0x0300_0000, 2)));
    client.set_input_focus(&mut backend, None);
    let _ = client.properties(&mut backend, 0x0300_0000);
    assert_eq!(
        log.lock().unwrap().focus,
        vec![0x0300_0000, 0x0300_0000, 0],
        "a reused XID with a new generation must resend focus"
    );

    let pixels = client
        .capture(&mut backend, 0x0300_0000, 0, 0, 2, 2)
        .expect("capture");
    assert_eq!(pixels, [0x00, 0x00, 0xff, 0x00].repeat(4));

    drop(client);
    handle.join().expect("server thread");
}

#[test]
fn capture_budget_counts_the_reply_header_and_keeps_the_connection() {
    assert!(super::capture_reply_fits(crate::backend::CAPTURE_BUDGET));
    assert!(!super::capture_reply_fits(
        crate::backend::CAPTURE_BUDGET + 1
    ));

    let (host, _log, handle) = spawn_server();
    let mut backend = NoopBackend;
    let mut client = XwmClient::connect(host, &mut backend).expect("connect");
    assert!(
        client
            .capture(&mut backend, 0x0300_0000, 0, 0, 8192, 1025)
            .is_none(),
        "an oversized image was requested"
    );
    let pixels = client
        .capture(&mut backend, 0x0300_0000, 0, 0, 2, 2)
        .expect("the XWM connection survived the refused capture");
    assert_eq!(pixels, [0x00, 0x00, 0xff, 0x00].repeat(4));
    drop(client);
    handle.join().expect("server thread");
}
