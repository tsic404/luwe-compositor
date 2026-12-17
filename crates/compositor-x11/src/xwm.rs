//! The compositor's own XWM connection to its embedded libxserver instance.
//!
//! Window policy and lifecycle arrive through the ABI v2 event stream. X11
//! properties (title, `WM_CLASS`, `WM_PROTOCOLS`) and close intentions are not
//! part of that record, so the host owns one authenticated XWM-role connection
//! and reads exactly those facts. It never uses an XID as a window identity and
//! never takes pixels from this connection's reply as a presentation receipt.

use std::io::{self, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;

use compositor_core::{Point, WmClass};
use nix::poll::{poll, PollFd, PollFlags, PollTimeout};
use thiserror::Error;

use crate::backend::{
    InjectInput, XServerBackend, CAPTURE_BUDGET, INJECT_AGAIN, INJECT_BUSY, INJECT_LIMIT,
    INJECT_OK, MAX_OUTPUT_BYTES, REPLY_HEADER_BYTES, REPLY_QUEUE_HEADROOM,
};
use crate::capabilities::WindowProperties;

const OP_CHANGE_WINDOW_ATTRIBUTES: u8 = 2;
const OP_INTERN_ATOM: u8 = 16;
const OP_GET_PROPERTY: u8 = 20;
const OP_SET_SELECTION_OWNER: u8 = 22;
const OP_SEND_EVENT: u8 = 25;
const OP_SET_INPUT_FOCUS: u8 = 42;
const OP_GET_IMAGE: u8 = 73;

const CW_EVENT_MASK: u32 = 1 << 11;
const SUBSTRUCTURE_NOTIFY: u32 = 1 << 19;
const SUBSTRUCTURE_REDIRECT: u32 = 1 << 20;

const EVENT_CLIENT_MESSAGE: u8 = 33;
const FORMAT_ZPIXMAP: u8 = 2;
const ATOM_ATOM: u32 = 4;
const MATCH_ANY: u32 = 0;

const MAX_REPLY_BYTES: usize = CAPTURE_BUDGET;
const MAX_PROPERTY_BYTES: u32 = 4096;
const REPLY_ATTEMPTS: usize = 20_000;

#[derive(Debug, Error)]
pub enum XwmError {
    #[error("XWM setup failed")]
    Setup,
    #[error("XWM connection I/O: {0}")]
    Io(#[from] io::Error),
    #[error("XWM request was rejected with X11 error {0}")]
    Server(u8),
    #[error("XWM reply exceeded the bounded size")]
    Oversized,
    #[error("XWM connection did not answer within its budget")]
    Timeout,
    #[error("XWM reply does not belong to request {expected} (got {actual})")]
    Sequence { expected: u16, actual: u16 },
}

#[derive(Clone, Copy, Debug, Default)]
struct Atoms {
    wm_s0: u32,
    wm_protocols: u32,
    wm_delete_window: u32,
    net_wm_name: u32,
    wm_name: u32,
    wm_class: u32,
}

#[derive(Clone, Debug)]
struct PropertyReply {
    format: u8,
    value: Vec<u8>,
}

/// One authenticated XWM-role X11 connection.
pub struct XwmClient {
    stream: UnixStream,
    sequence: u16,
    root: u32,
    id_base: u32,
    id_mask: u32,
    atoms: Atoms,
    last_focus: Option<(u32, u64)>,
}

impl XwmClient {
    /// Complete the empty-auth XWM setup and take the screen's WM ownership.
    pub fn connect(
        mut stream: UnixStream,
        backend: &mut dyn XServerBackend,
    ) -> Result<Self, XwmError> {
        stream.set_nonblocking(true)?;
        write_all(&mut stream, &setup_request())?;
        let reply = read_setup_message(&mut stream, backend)?;
        if reply.first().copied() != Some(1) || reply.len() < 40 {
            return Err(XwmError::Setup);
        }
        let id_mask = read_u32(&reply, 16).unwrap_or(0);
        let id_base = read_u32(&reply, 12).unwrap_or(0);
        let vendor_length = read_u16(&reply, 24).unwrap_or(0) as usize;
        let vendor_padded = (vendor_length + 3) & !3;
        let formats = reply.get(29).copied().unwrap_or(0) as usize;
        let screen_start = 40 + vendor_padded + formats * 8;
        let root = read_u32(&reply, screen_start).ok_or(XwmError::Setup)?;
        if root == 0 || id_mask == 0 || id_base == 0 {
            return Err(XwmError::Setup);
        }
        let mut client = XwmClient {
            stream,
            sequence: 1,
            root,
            id_base,
            id_mask,
            atoms: Atoms::default(),
            last_focus: None,
        };
        client.atoms = Atoms {
            wm_s0: client.intern_atom(backend, b"WM_S0")?,
            wm_protocols: client.intern_atom(backend, b"WM_PROTOCOLS")?,
            wm_delete_window: client.intern_atom(backend, b"WM_DELETE_WINDOW")?,
            net_wm_name: client.intern_atom(backend, b"_NET_WM_NAME")?,
            wm_name: client.intern_atom(backend, b"WM_NAME")?,
            wm_class: client.intern_atom(backend, b"WM_CLASS")?,
        };
        if client.atoms.wm_s0 == 0 || client.atoms.wm_protocols == 0 {
            return Err(XwmError::Setup);
        }
        client.own_root(backend)?;
        Ok(client)
    }

    pub fn root(&self) -> u32 {
        self.root
    }

    fn own_root(&mut self, backend: &mut dyn XServerBackend) -> Result<(), XwmError> {
        // Root SubstructureRedirect plus the poll-visible notify mask.
        let mask = SUBSTRUCTURE_NOTIFY | SUBSTRUCTURE_REDIRECT;
        let mut request = vec![0u8; 16];
        request[0] = OP_CHANGE_WINDOW_ATTRIBUTES;
        put_u16(&mut request, 2, 4);
        put_u32(&mut request, 4, self.root);
        put_u32(&mut request, 8, CW_EVENT_MASK);
        put_u32(&mut request, 12, mask);
        self.send(backend, &request)?;

        let owner = self.id_base | (1 & self.id_mask);
        let mut request = vec![0u8; 32];
        request[0] = 1;
        put_u16(&mut request, 2, 8);
        put_u32(&mut request, 4, owner);
        put_u32(&mut request, 8, self.root);
        put_u16(&mut request, 16, 1);
        put_u16(&mut request, 18, 1);
        put_u16(&mut request, 22, 1);
        self.send(backend, &request)?;

        let mut request = vec![0u8; 16];
        request[0] = OP_SET_SELECTION_OWNER;
        put_u16(&mut request, 2, 4);
        put_u32(&mut request, 4, owner);
        put_u32(&mut request, 8, self.atoms.wm_s0);
        put_u32(&mut request, 12, 0);
        self.send(backend, &request)?;
        // Commit ordering: the role is only usable once the server has
        // processed ownership and the redirect request.
        self.synchronize(backend);
        Ok(())
    }

    fn synchronize(&mut self, backend: &mut dyn XServerBackend) {
        let request = [43u8, 0, 1, 0];
        let _ = self.request_reply(backend, &request);
    }

    fn send(&mut self, backend: &mut dyn XServerBackend, request: &[u8]) -> Result<u16, XwmError> {
        write_all(&mut self.stream, request)?;
        let sequence = self.sequence;
        self.sequence = self.sequence.wrapping_add(1);
        let _ = backend.dispatch(64);
        Ok(sequence)
    }

    fn request_reply(
        &mut self,
        backend: &mut dyn XServerBackend,
        request: &[u8],
    ) -> Result<Vec<u8>, XwmError> {
        let sequence = self.send(backend, request)?;
        loop {
            let message = read_message(&mut self.stream, backend)?;
            let kind = message.first().copied().unwrap_or(0);
            if kind == 0 {
                // Errors for earlier replyless requests are consumed here; only
                // the current request makes the call fail.
                if read_u16(&message, 2) == Some(sequence) {
                    return Err(XwmError::Server(message.get(1).copied().unwrap_or(0)));
                }
                continue;
            }
            if kind != 1 {
                // libxserver encodes selected core events without the high bit;
                // this stage does not consume them from the wire stream.
                continue;
            }
            if read_u16(&message, 2) != Some(sequence) {
                return Err(XwmError::Sequence {
                    expected: sequence,
                    actual: read_u16(&message, 2).unwrap_or(0),
                });
            }
            return Ok(message);
        }
    }

    fn intern_atom(
        &mut self,
        backend: &mut dyn XServerBackend,
        name: &[u8],
    ) -> Result<u32, XwmError> {
        let padded = (name.len() + 3) & !3;
        let mut request = vec![0u8; 8 + padded];
        request[0] = OP_INTERN_ATOM;
        put_u16(&mut request, 2, ((8 + padded) / 4) as u16);
        put_u16(&mut request, 4, name.len() as u16);
        request[8..8 + name.len()].copy_from_slice(name);
        let reply = self.request_reply(backend, &request)?;
        Ok(read_u32(&reply, 8).unwrap_or(0))
    }

    fn get_property(
        &mut self,
        backend: &mut dyn XServerBackend,
        window: u32,
        property: u32,
        property_type: u32,
    ) -> Result<Option<PropertyReply>, XwmError> {
        if property == 0 {
            return Ok(None);
        }
        let mut request = vec![0u8; 24];
        request[0] = OP_GET_PROPERTY;
        put_u16(&mut request, 2, 6);
        put_u32(&mut request, 4, window);
        put_u32(&mut request, 8, property);
        put_u32(&mut request, 12, property_type);
        put_u32(&mut request, 16, 0);
        put_u32(&mut request, 20, MAX_PROPERTY_BYTES / 4);
        let reply = self.request_reply(backend, &request)?;
        if reply.len() < 32 {
            return Err(XwmError::Oversized);
        }
        let format = reply[1];
        let value_len = read_u32(&reply, 16).unwrap_or(0) as usize;
        let value_bytes = match format {
            8 => value_len,
            16 => value_len * 2,
            32 => value_len * 4,
            _ => 0,
        };
        let available = reply.len().saturating_sub(32);
        let take = value_bytes.min(available).min(MAX_PROPERTY_BYTES as usize);
        let value = reply[32..32 + take].to_vec();
        Ok(Some(PropertyReply { format, value }))
    }

    /// Read the ICCCM/EWMH subset this stage projects into the domain model.
    pub fn properties(&mut self, backend: &mut dyn XServerBackend, xid: u32) -> WindowProperties {
        let net_name = self
            .get_property(backend, xid, self.atoms.net_wm_name, 0)
            .ok()
            .flatten()
            .and_then(|reply| decode_text(&reply));
        let wm_name = self
            .get_property(backend, xid, self.atoms.wm_name, 0)
            .ok()
            .flatten()
            .and_then(|reply| decode_text(&reply));
        let wm_class = self
            .get_property(backend, xid, self.atoms.wm_class, 0)
            .ok()
            .flatten()
            .and_then(|reply| decode_wm_class(&reply));
        let protocols = self
            .get_property(backend, xid, self.atoms.wm_protocols, ATOM_ATOM)
            .ok()
            .flatten();
        let declares_delete_window = protocols
            .map(|reply| {
                reply.format == 32
                    && reply.value.chunks_exact(4).any(|atom| {
                        u32::from_le_bytes([atom[0], atom[1], atom[2], atom[3]])
                            == self.atoms.wm_delete_window
                    })
            })
            .unwrap_or(false);
        WindowProperties {
            title: net_name.or(wm_name),
            wm_class,
            declares_delete_window,
        }
    }

    /// Deliver a button release to the window that received the matching
    /// press. A temporary active grab routes the real seat release to that
    /// window without steering it to a later stack or a different source.
    pub fn send_button_release(
        &mut self,
        backend: &mut dyn XServerBackend,
        xid: u32,
        button: u32,
        root: Point,
        _local: Point,
    ) {
        const BUTTON_RELEASE_MASK: u32 = 1 << 3;
        self.select_window_mask(backend, xid, BUTTON_RELEASE_MASK);
        let grabbed = self.grab_for_release(backend, xid, BUTTON_RELEASE_MASK);
        let _ = self.inject_retry(
            backend,
            InjectInput::Motion {
                x: root.x,
                y: root.y,
            },
        );
        self.send_raw(backend, &[43u8, 0, 1, 0]);
        let _ = self.inject_retry(
            backend,
            InjectInput::Button {
                x: root.x,
                y: root.y,
                button,
                pressed: false,
            },
        );
        self.send_raw(backend, &[43u8, 0, 1, 0]);
        if grabbed {
            self.send_raw(backend, &[27u8, 0, 1, 0]);
        }
        self.select_window_mask(backend, xid, 0);
    }

    /// Deliver the key release to the window that had the keyboard focus when
    /// the press was delivered, without steering it to a later focus owner.
    pub fn send_key_release(
        &mut self,
        backend: &mut dyn XServerBackend,
        xid: u32,
        keycode: u32,
        point: Point,
    ) {
        self.set_input_focus(backend, Some((xid, 0)));
        let _ = self.inject_retry(
            backend,
            InjectInput::Key {
                x: point.x,
                y: point.y,
                keycode,
                pressed: false,
            },
        );
        self.send_raw(backend, &[43u8, 0, 1, 0]);
    }

    fn select_window_mask(&mut self, backend: &mut dyn XServerBackend, xid: u32, mask: u32) {
        let mut request = vec![0u8; 16];
        request[0] = OP_CHANGE_WINDOW_ATTRIBUTES;
        put_u16(&mut request, 2, 4);
        put_u32(&mut request, 4, xid);
        put_u32(&mut request, 8, CW_EVENT_MASK);
        put_u32(&mut request, 12, mask);
        self.send_raw(backend, &request);
    }

    fn grab_for_release(
        &mut self,
        backend: &mut dyn XServerBackend,
        xid: u32,
        event_mask: u32,
    ) -> bool {
        let mut request = vec![0u8; 24];
        request[0] = 26;
        put_u16(&mut request, 2, 6);
        put_u32(&mut request, 4, xid);
        put_u16(&mut request, 8, event_mask as u16);
        request[10] = 1;
        request[11] = 1;
        put_u32(&mut request, 12, 0);
        put_u32(&mut request, 16, 0);
        put_u32(&mut request, 20, 0);
        let reply = self.request_reply(backend, &request);
        reply.is_ok_and(|reply| reply.get(1).copied() == Some(0))
    }

    fn inject_retry(&mut self, backend: &mut dyn XServerBackend, input: InjectInput) -> bool {
        for _ in 0..64 {
            match backend.inject(input) {
                INJECT_OK => return true,
                INJECT_AGAIN | INJECT_LIMIT | INJECT_BUSY => {
                    let _ = backend.dispatch(256);
                }
                _ => return false,
            }
        }
        false
    }

    fn send_raw(&mut self, backend: &mut dyn XServerBackend, request: &[u8]) {
        let _ = write_all(&mut self.stream, request);
        self.sequence = self.sequence.wrapping_add(1);
        let _ = backend.dispatch(64);
    }

    /// Ask the client to close through ICCCM `WM_DELETE_WINDOW`. A client that
    /// does not declare it is left running; this never destroys the window.
    pub fn request_close(
        &mut self,
        backend: &mut dyn XServerBackend,
        xid: u32,
        declarations: bool,
    ) -> bool {
        if !declarations {
            return false;
        }
        let mut request = vec![0u8; 44];
        request[0] = OP_SEND_EVENT;
        put_u16(&mut request, 2, 11);
        put_u32(&mut request, 4, xid);
        put_u32(&mut request, 8, MATCH_ANY);
        let event = &mut request[12..44];
        event[0] = EVENT_CLIENT_MESSAGE;
        event[1] = 32;
        put_u32(event, 4, xid);
        put_u32(event, 8, self.atoms.wm_protocols);
        put_u32(event, 12, self.atoms.wm_delete_window);
        put_u32(event, 16, 0);
        self.send(backend, &request).is_ok()
    }

    /// Set or clear the X input focus for the current domain focus. The XID is
    /// paired with its window generation: reusing a XID for a new window must
    /// resend focus instead of treating the stale target as still current.
    pub fn set_input_focus(
        &mut self,
        backend: &mut dyn XServerBackend,
        target: Option<(u32, u64)>,
    ) {
        if self.last_focus == target {
            return;
        }
        let window = target.map(|(xid, _)| xid);
        let mut request = vec![0u8; 12];
        request[0] = OP_SET_INPUT_FOCUS;
        request[1] = if window.is_some() { 1 } else { 0 };
        put_u16(&mut request, 2, 3);
        put_u32(&mut request, 4, window.unwrap_or(0));
        put_u32(&mut request, 8, 0);
        if self.send(backend, &request).is_ok() {
            self.last_focus = target;
        }
    }

    /// Read one viewable window region's current pixels. `x` and `y` are
    /// window-relative; the reply is the server's 32-bit BGRX image in LSBFirst
    /// order, which is the CPU output path's XRGB8888 memory layout. The
    /// bounded reply fits the XWM output queue: a bigger region is refused
    /// instead of letting the server disconnect this connection.
    pub fn capture(
        &mut self,
        backend: &mut dyn XServerBackend,
        xid: u32,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
    ) -> Option<Vec<u8>> {
        if width == 0
            || height == 0
            || width > u16::MAX as u32
            || height > u16::MAX as u32
            || x < i16::MIN as i32
            || x > i16::MAX as i32
            || y < i16::MIN as i32
            || y > i16::MAX as i32
        {
            return None;
        }
        let length = (width as usize)
            .checked_mul(height as usize)?
            .checked_mul(4)?;
        if !capture_reply_fits(length) {
            return None;
        }
        let mut request = vec![0u8; 20];
        request[0] = OP_GET_IMAGE;
        request[1] = FORMAT_ZPIXMAP;
        put_u16(&mut request, 2, 5);
        put_u32(&mut request, 4, xid);
        put_u16(&mut request, 8, x as u16);
        put_u16(&mut request, 10, y as u16);
        put_u16(&mut request, 12, width as u16);
        put_u16(&mut request, 14, height as u16);
        put_u32(&mut request, 16, !0);
        let reply = self.request_reply(backend, &request).ok()?;
        if reply.len() < REPLY_HEADER_BYTES + length {
            return None;
        }
        Some(reply[REPLY_HEADER_BYTES..REPLY_HEADER_BYTES + length].to_vec())
    }
}

fn capture_reply_fits(length: usize) -> bool {
    // The reply header and pixels share the client's wire output budget;
    // libxserver disconnects a recipient whose queue would exceed it.
    let queue_budget = MAX_OUTPUT_BYTES as usize - REPLY_QUEUE_HEADROOM as usize;
    REPLY_HEADER_BYTES
        .checked_add(length)
        .is_some_and(|total| total <= queue_budget)
}

fn setup_request() -> Vec<u8> {
    let mut request = vec![0u8; 12];
    request[0] = b'l';
    put_u16(&mut request, 2, 11);
    put_u16(&mut request, 4, 0);
    put_u16(&mut request, 6, 0);
    put_u16(&mut request, 8, 0);
    request
}

fn write_all(stream: &mut UnixStream, mut bytes: &[u8]) -> io::Result<()> {
    while !bytes.is_empty() {
        match stream.write(bytes) {
            Ok(0) => return Err(io::Error::new(io::ErrorKind::WriteZero, "closed")),
            Ok(written) => bytes = &bytes[written..],
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                let mut poller = [PollFd::new(stream.as_fd(), PollFlags::POLLOUT)];
                let _ = poll(&mut poller, PollTimeout::from(10u16));
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn read_exact_with_pump(
    stream: &mut UnixStream,
    buffer: &mut [u8],
    backend: &mut dyn XServerBackend,
) -> Result<(), XwmError> {
    let mut filled = 0;
    let mut attempts = 0;
    while filled < buffer.len() {
        match stream.read(&mut buffer[filled..]) {
            Ok(0) => return Err(XwmError::Io(io::Error::from(io::ErrorKind::UnexpectedEof))),
            Ok(read) => {
                filled += read;
                attempts = 0;
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                attempts += 1;
                if attempts > REPLY_ATTEMPTS {
                    return Err(XwmError::Timeout);
                }
                let _ = backend.dispatch(64);
                let mut poller = [PollFd::new(stream.as_fd(), PollFlags::POLLIN)];
                let _ = poll(&mut poller, PollTimeout::from(10u16));
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(XwmError::Io(error)),
        }
    }
    Ok(())
}

fn read_message(
    stream: &mut UnixStream,
    backend: &mut dyn XServerBackend,
) -> Result<Vec<u8>, XwmError> {
    let mut header = [0u8; 32];
    read_exact_with_pump(stream, &mut header, backend)?;
    let kind = header[0];
    let extra = if kind == 1 || kind == 0x23 {
        u32::from_le_bytes([header[4], header[5], header[6], header[7]]) as usize * 4
    } else {
        0
    };
    if extra > MAX_REPLY_BYTES {
        return Err(XwmError::Oversized);
    }
    let mut message = vec![0u8; 32 + extra];
    message[..32].copy_from_slice(&header);
    read_exact_with_pump(stream, &mut message[32..], backend)?;
    Ok(message)
}

fn read_setup_message(
    stream: &mut UnixStream,
    backend: &mut dyn XServerBackend,
) -> Result<Vec<u8>, XwmError> {
    let mut header = [0u8; 8];
    read_exact_with_pump(stream, &mut header, backend)?;
    let length = usize::from(u16::from_le_bytes([header[6], header[7]])) * 4;
    let mut message = vec![0u8; 8 + length];
    message[..8].copy_from_slice(&header);
    read_exact_with_pump(stream, &mut message[8..], backend)?;
    Ok(message)
}

fn decode_text(reply: &PropertyReply) -> Option<String> {
    if reply.format != 8 || reply.value.is_empty() {
        return None;
    }
    let end = reply
        .value
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(reply.value.len());
    Some(String::from_utf8_lossy(&reply.value[..end]).into_owned())
}

fn decode_wm_class(reply: &PropertyReply) -> Option<WmClass> {
    if reply.format != 8 || reply.value.is_empty() {
        return None;
    }
    let mut fields = reply.value.split(|byte| *byte == 0);
    let instance = fields.next().filter(|field| !field.is_empty())?;
    let class = fields.next().filter(|field| !field.is_empty());
    let instance = String::from_utf8_lossy(instance).into_owned();
    let class = class
        .map(|field| String::from_utf8_lossy(field).into_owned())
        .unwrap_or_else(|| instance.clone());
    Some(WmClass { instance, class })
}

fn read_u16(bytes: &[u8], offset: usize) -> Option<u16> {
    let slice = bytes.get(offset..offset + 2)?;
    Some(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    let slice = bytes.get(offset..offset + 4)?;
    Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn put_u16(bytes: &mut [u8], offset: usize, value: u16) {
    bytes[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
}

fn put_u32(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

/// Test seam: decode a `WM_CLASS` payload without a live server.
#[doc(hidden)]
pub fn test_decode_wm_class(value: &[u8]) -> Option<WmClass> {
    decode_wm_class(&PropertyReply {
        format: 8,
        value: value.to_vec(),
    })
}

#[cfg(test)]
#[path = "xwm_tests.rs"]
mod tests;
