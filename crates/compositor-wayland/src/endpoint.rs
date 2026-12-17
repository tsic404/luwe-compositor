//! The per-login native Wayland listening endpoint.
//!
//! Admission is checked before a client enters the protocol state: the peer
//! must run as this session's uid, the socket path must still resolve to the
//! inode this process bound, and the peer process environment must carry both
//! this login's generation and this endpoint generation. The endpoint
//! generation is fixed for the process lifetime, so a restarted compositor
//! never maps a stale peer onto the new generation.

use std::fs;
use std::io::{self, Read};
use std::os::fd::AsFd;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use wayland_backend::server::{ClientId as BackendClientId, DisconnectReason};
use wayland_protocols::xdg::shell::server::xdg_wm_base;
use wayland_server::backend::ClientData;
use wayland_server::protocol::{wl_compositor, wl_seat, wl_shm};
use wayland_server::{Display, ListeningSocket};

use crate::protocols::EndpointState;
use compositor_core::peer::verify_peer;

const COMPOSITOR_VERSION: u32 = 4;
const SHM_VERSION: u32 = 1;
const SEAT_VERSION: u32 = 4;
const XDG_WM_BASE_VERSION: u32 = 2;

/// Immutable facts that identify this endpoint instance.
#[derive(Debug)]
pub struct EndpointIdentity {
    pub socket_path: PathBuf,
    pub login_generation: u64,
    pub login_session: String,
    pub endpoint_generation: u64,
    pub session_uid: u32,
    pub device: u64,
    pub inode: u64,
}

/// Startup parameters of the endpoint. Only the session-provided socket path
/// and login generation are inputs; neither is guessed or defaulted.
#[derive(Debug, Clone)]
pub struct EndpointConfig {
    pub socket_path: PathBuf,
    pub login_generation: u64,
    pub login_session: String,
    pub session_uid: u32,
}

#[derive(Debug, thiserror::Error)]
pub enum EndpointError {
    #[error("cannot bind Wayland socket: {0}")]
    Bind(String),
    #[error("cannot inspect Wayland socket: {0}")]
    Inspect(#[from] io::Error),
    #[error("cannot initialise Wayland display: {0}")]
    Init(String),
    #[error("cannot obtain an endpoint generation: {0}")]
    Generation(String),
    #[error("invalid login session name: {0}")]
    InvalidSession(String),
}

struct Admission {
    disconnects: Arc<Mutex<Vec<BackendClientId>>>,
}

impl ClientData for Admission {
    fn disconnected(&self, client_id: BackendClientId, _reason: DisconnectReason) {
        if let Ok(mut queue) = self.disconnects.lock() {
            queue.push(client_id);
        }
    }
}

/// A bound Wayland endpoint and its protocol dispatcher.
pub struct Endpoint {
    listener: ListeningSocket,
    display: Display<EndpointState>,
    identity: Arc<EndpointIdentity>,
    disconnects: Arc<Mutex<Vec<BackendClientId>>>,
    proc_root: PathBuf,
    closed: bool,
}

impl Endpoint {
    /// Bind the given socket path and register the domain's globals.
    pub fn bind(config: EndpointConfig) -> Result<(Endpoint, EndpointState), EndpointError> {
        Self::bind_with_proc_root(config, PathBuf::from("/proc"))
    }

    /// Test seam: production uses `bind` with `/proc`; tests point the peer
    /// lookup at a fixture tree.
    #[doc(hidden)]
    pub fn bind_with_proc_root(
        config: EndpointConfig,
        proc_root: PathBuf,
    ) -> Result<(Endpoint, EndpointState), EndpointError> {
        if config.login_session.is_empty()
            || config.login_session.len() > 128
            || config
                .login_session
                .chars()
                .any(|ch| ch == '/' || ch == '\0')
        {
            return Err(EndpointError::InvalidSession(config.login_session));
        }
        let listener = ListeningSocket::bind_absolute(config.socket_path.clone())
            .map_err(|error| EndpointError::Bind(error.to_string()))?;
        let metadata = fs::metadata(&config.socket_path)?;
        let identity = Arc::new(EndpointIdentity {
            socket_path: config.socket_path,
            login_generation: config.login_generation,
            login_session: config.login_session,
            endpoint_generation: fresh_generation()?,
            session_uid: config.session_uid,
            device: metadata.dev(),
            inode: metadata.ino(),
        });

        let display = Display::<EndpointState>::new()
            .map_err(|error| EndpointError::Init(error.to_string()))?;
        let handle = display.handle();
        let _ = handle.create_global::<EndpointState, wl_compositor::WlCompositor, ()>(
            COMPOSITOR_VERSION,
            (),
        );
        let _ = handle.create_global::<EndpointState, wl_shm::WlShm, ()>(SHM_VERSION, ());
        let _ = handle.create_global::<EndpointState, wl_seat::WlSeat, ()>(SEAT_VERSION, ());
        let _ = handle
            .create_global::<EndpointState, xdg_wm_base::XdgWmBase, ()>(XDG_WM_BASE_VERSION, ());

        let state = EndpointState::new(identity.clone(), config.login_generation);
        let endpoint = Endpoint {
            listener,
            display,
            identity,
            disconnects: Arc::new(Mutex::new(Vec::new())),
            proc_root,
            closed: false,
        };
        Ok((endpoint, state))
    }

    pub fn identity(&self) -> &EndpointIdentity {
        &self.identity
    }

    pub fn socket_path(&self) -> &Path {
        &self.identity.socket_path
    }

    pub fn listener_fd(&self) -> std::os::fd::BorrowedFd<'_> {
        self.listener.as_fd()
    }

    pub fn display_fd(&self) -> std::os::fd::BorrowedFd<'_> {
        self.display.as_fd()
    }

    /// Admit every pending connection whose peer and endpoint identity are
    /// current. Rejected peers never reach the protocol state.
    pub fn accept_pending(&mut self, state: &mut EndpointState) -> io::Result<usize> {
        if self.closed {
            while self.listener.accept()?.is_some() {}
            return Ok(0);
        }
        let mut admitted = 0;
        while let Some(stream) = self.listener.accept()? {
            if !self.admit(&stream, state) {
                drop(stream);
                continue;
            }
            admitted += 1;
        }
        Ok(admitted)
    }

    fn admit(&self, stream: &UnixStream, state: &mut EndpointState) -> bool {
        let Ok(credentials) =
            nix::sys::socket::getsockopt(stream, nix::sys::socket::sockopt::PeerCredentials)
        else {
            return false;
        };
        if credentials.uid() != state.session_uid() || !self.identity_is_current() {
            return false;
        }
        let verified = verify_peer(
            credentials.pid(),
            credentials.uid(),
            self.identity.login_generation,
            self.identity.endpoint_generation,
            &self.identity.login_session,
            &self.proc_root,
        );
        if verified.is_err() {
            return false;
        }
        let data = Arc::new(Admission {
            disconnects: self.disconnects.clone(),
        });
        let Ok(stream) = stream.try_clone() else {
            return false;
        };
        let Ok(client) = self.display.handle().insert_client(stream, data) else {
            return false;
        };
        state.admit(client.id(), credentials.uid());
        true
    }

    fn identity_is_current(&self) -> bool {
        fs::metadata(&self.identity.socket_path)
            .map(|metadata| {
                metadata.dev() == self.identity.device && metadata.ino() == self.identity.inode
            })
            .unwrap_or(false)
    }

    /// Dispatch pending protocol requests and clean up disconnected clients.
    pub fn dispatch(&mut self, state: &mut EndpointState) -> io::Result<usize> {
        let dispatched = self.display.dispatch_clients(state)?;
        self.display.flush_clients()?;

        let disconnected: Vec<BackendClientId> = {
            let mut queue = self.disconnects.lock().expect("disconnect queue");
            std::mem::take(&mut *queue)
        };
        for client in disconnected {
            state.remove_client(client);
        }
        self.display.flush_clients()?;
        Ok(dispatched)
    }

    pub fn flush(&mut self) -> io::Result<()> {
        self.display.flush_clients()
    }

    /// Invalidate this endpoint generation after the producer authorization
    /// ends: no new admission, no live application connection, no readiness.
    pub fn shutdown(&mut self, state: &mut EndpointState) {
        if self.closed {
            return;
        }
        self.closed = true;
        let _ = fs::remove_file(&self.identity.socket_path);
        let clients = state.client_ids();
        for client in &clients {
            self.display
                .handle()
                .backend_handle()
                .kill_client(client.clone(), DisconnectReason::ConnectionClosed);
        }
        for client in clients {
            state.remove_client(client);
        }
        state.clear();
        let _ = self.display.flush_clients();
    }
}

/// A per-process generation derived from the OS entropy source. A compositor
/// restart always gets a different value, so old window identities cannot be
/// reused by the new instance.
fn fresh_generation() -> Result<u64, EndpointError> {
    let mut bytes = [0u8; 8];
    let mut file = fs::File::open("/dev/urandom")
        .map_err(|error| EndpointError::Generation(error.to_string()))?;
    file.read_exact(&mut bytes)
        .map_err(|error| EndpointError::Generation(error.to_string()))?;
    let value = u64::from_le_bytes(bytes);
    if value == 0 {
        return Err(EndpointError::Generation(
            "entropy source returned zero generation".to_string(),
        ));
    }
    Ok(value)
}
