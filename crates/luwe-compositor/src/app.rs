//! Process wiring: bounded startup, Seatloom producer connection, Wayland and
//! optional X11 endpoints, and readiness publication.
//!
//! Readiness is published only after the Wayland socket is listening, the
//! Seatloom producer handshake has completed, and the configured X11 endpoint
//! has started. A failure anywhere in startup fails only this process: the
//! session supervisor and `seatloomd` are never signalled, and dropping the
//! endpoints removes this login's sockets and authority file.

use std::fs::File;
use std::io::{self, Read};
use std::os::fd::AsFd;
use std::path::PathBuf;
use std::process;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::thread;

use compositor_core::{FrameSources, Point, SourcePixels, SurfaceId};
use compositor_output::{Diagnostic, OutputSet};
use compositor_wayland::endpoint::{Endpoint, EndpointConfig, EndpointError};
use compositor_wayland::protocols::EndpointState;
use compositor_x11::{WindowFacts, X11Adapter, X11Config, XServerBackend};
use nix::poll::{poll, PollFd, PollFlags, PollTimeout};
use seatloom_protocol::InputEventKind;
use seatloom_sdk::{Client, ConnectOptions, Event, EventKind, EventMode, SdkError};
use signal_hook::consts::{SIGINT, SIGTERM};
use signal_hook::iterator::Signals;

use crate::startup::{write_ready, ReadyReport, StartupEnv};

#[derive(Debug, Clone)]
pub struct AppConfig {
    pub env: StartupEnv,
    pub credential: Vec<u8>,
    pub session_uid: u32,
}

/// One domain's source pixels: native Wayland first, then the X11 adapter.
struct DomainSources<'a> {
    wayland: &'a dyn FrameSources,
    x11: Option<&'a dyn FrameSources>,
}

impl FrameSources for DomainSources<'_> {
    fn source(&self, surface: SurfaceId, revision: u64) -> Option<SourcePixels<'_>> {
        self.wayland
            .source(surface, revision)
            .or_else(|| self.x11.and_then(|x11| x11.source(surface, revision)))
    }
}

#[derive(Debug, thiserror::Error)]
pub enum AppError {
    #[error("Wayland endpoint: {0}")]
    Endpoint(#[from] EndpointError),
    #[error("Seatloom producer connection: {0}")]
    Seatloom(#[from] SdkError),
    #[error("startup pipe: {0}")]
    Pipe(nix::errno::Errno),
    #[error("startup I/O: {0}")]
    Io(#[from] io::Error),
    #[error("signal registration: {0}")]
    Signals(io::Error),
    #[error("readiness file: {0}")]
    Ready(io::Error),
    #[error("the producer connection is gone")]
    ProducerGone,
    #[error("the domain output path is revoked")]
    OutputRevoked,
    #[error("X11 source: {0}")]
    X11(#[from] compositor_x11::AdapterError),
}

/// A started compositor instance. The endpoint is listening and the Seatloom
/// producer connection is active before this value exists.
pub struct App {
    endpoint: Endpoint,
    state: EndpointState,
    seatloom: Option<Client>,
    ready_file: PathBuf,
    wake_rx: File,
    sdk_events: Receiver<Event>,
    shutdown: Arc<AtomicBool>,
    outputs: OutputSet,
    refresh_outputs: bool,
    output_diagnostics: Vec<Diagnostic>,
    x11: Option<X11Adapter>,
    pointer: Point,
}

/// Test seam: components that replace the dynamically loaded libxserver.
struct X11Override {
    socket_dir: PathBuf,
    components: Option<(Box<dyn XServerBackend>, Box<dyn WindowFacts>)>,
}

impl App {
    pub fn start(config: AppConfig) -> Result<App, AppError> {
        Self::start_with_proc_root(config, PathBuf::from("/proc"))
    }

    pub(crate) fn start_with_proc_root(
        config: AppConfig,
        proc_root: PathBuf,
    ) -> Result<App, AppError> {
        Self::start_inner(config, proc_root, None)
    }

    #[cfg(test)]
    pub(crate) fn start_with_x11_components(
        config: AppConfig,
        proc_root: PathBuf,
        socket_dir: PathBuf,
        backend: Box<dyn XServerBackend>,
        facts: Box<dyn WindowFacts>,
    ) -> Result<App, AppError> {
        Self::start_inner(
            config,
            proc_root,
            Some(X11Override {
                socket_dir,
                components: Some((backend, facts)),
            }),
        )
    }

    fn start_inner(
        config: AppConfig,
        proc_root: PathBuf,
        x11_override: Option<X11Override>,
    ) -> Result<App, AppError> {
        let AppConfig {
            env,
            credential,
            session_uid,
        } = config;

        // Listen first so the readiness report can only describe a bound socket.
        let (endpoint, mut state) = Endpoint::bind_with_proc_root(
            EndpointConfig {
                socket_path: env.socket_path.clone(),
                login_generation: env.login_generation,
                login_session: env.login_session.clone(),
                session_uid,
            },
            proc_root.clone(),
        )?;

        let (wake_rx_fd, wake_tx_fd) = nix::unistd::pipe().map_err(AppError::Pipe)?;
        let wake_rx = File::from(wake_rx_fd);
        let wake_tx = File::from(wake_tx_fd);

        let (event_tx, sdk_events) = mpsc::channel();
        let sdk_wake = wake_tx.try_clone()?;
        let callback = Arc::new(move |event: Event| {
            // Every protocol event is routed on the main loop; output receipts
            // must be applied in the order the connection delivered them.
            if event_tx.send(event).is_ok() {
                let _ = nix::unistd::write(&sdk_wake, &[1u8]);
            }
        });
        let mut options = ConnectOptions::new(env.seatloom_endpoint, credential);
        options.event_mode = EventMode::Callback(callback);
        let client = Client::connect(options)?;

        let shutdown = Arc::new(AtomicBool::new(false));
        let mut signals = Signals::new([SIGTERM, SIGINT]).map_err(AppError::Signals)?;
        let signal_wake = wake_tx.try_clone()?;
        let signal_shutdown = shutdown.clone();
        thread::Builder::new()
            .name("luwe-compositor-signals".to_string())
            .spawn(move || {
                if signals.forever().next().is_some() {
                    signal_shutdown.store(true, Ordering::SeqCst);
                    let _ = nix::unistd::write(&signal_wake, &[1u8]);
                }
            })?;

        let (socket_dir, components) = match x11_override {
            Some(override_) => (override_.socket_dir, override_.components),
            None => (PathBuf::from("/tmp/.X11-unix"), None),
        };
        let x11 = match env.x11.as_ref() {
            Some(startup) => {
                let config = X11Config {
                    display: startup.display,
                    socket_dir,
                    authority_path: startup.authority_path.clone(),
                    login_generation: env.login_generation,
                    endpoint_generation: endpoint.identity().endpoint_generation,
                    login_session: env.login_session.clone(),
                    session_uid,
                    proc_root: proc_root.clone(),
                    root_width: compositor_x11::DEFAULT_ROOT_WIDTH,
                    root_height: compositor_x11::DEFAULT_ROOT_HEIGHT,
                    max_queued_input: 64,
                };
                Some(match components {
                    Some((backend, facts)) => X11Adapter::start_with_components(
                        config,
                        state.model_mut(),
                        backend,
                        facts,
                    )?,
                    None => X11Adapter::start(config, state.model_mut())?,
                })
            }
            None => None,
        };

        let active = client.producer();
        let (version_major, version_minor) = client.version();
        let report = ReadyReport {
            pid: process::id(),
            socket: env.socket_path.to_string_lossy().into_owned(),
            login_generation: env.login_generation,
            endpoint_generation: endpoint.identity().endpoint_generation,
            seatloom_version_major: version_major,
            seatloom_version_minor: version_minor,
            producer_id: active.producer_id,
            domain_id: active.domain_id,
            seat_id: active.seat_id,
            connection_generation: active.connection_generation,
            x11: x11.as_ref().map(X11Adapter::ready),
        };
        write_ready(&env.ready_file, &report).map_err(AppError::Ready)?;
        if let Ok(line) = serde_json::to_string(&report) {
            eprintln!("luwe-compositor: ready {line}");
        }

        let generation = u64::from(client.producer().connection_generation);
        let mut outputs = OutputSet::new(generation);
        outputs.set_negotiated(client.negotiated_capabilities());
        Ok(App {
            endpoint,
            state,
            seatloom: Some(client),
            ready_file: env.ready_file,
            wake_rx,
            sdk_events,
            shutdown,
            outputs,
            refresh_outputs: false,
            output_diagnostics: Vec::new(),
            x11,
            pointer: Point::new(0, 0),
        })
    }

    pub fn state(&self) -> &EndpointState {
        &self.state
    }

    pub fn state_mut(&mut self) -> &mut EndpointState {
        &mut self.state
    }

    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    pub fn x11(&self) -> Option<&X11Adapter> {
        self.x11.as_ref()
    }

    pub fn shutdown_flag(&self) -> Arc<AtomicBool> {
        self.shutdown.clone()
    }

    /// Serve one bounded slice of event-loop work.
    pub fn step(&mut self, timeout_ms: u16) -> io::Result<()> {
        let mut fds = [
            PollFd::new(self.endpoint.listener_fd(), PollFlags::POLLIN),
            PollFd::new(self.endpoint.display_fd(), PollFlags::POLLIN),
            PollFd::new(self.wake_rx.as_fd(), PollFlags::POLLIN),
        ];
        let _ = poll(&mut fds, PollTimeout::from(timeout_ms));
        let ready = |index: usize| {
            fds[index]
                .revents()
                .map(|events| events.intersects(PollFlags::POLLIN | PollFlags::POLLHUP))
                .unwrap_or(false)
        };
        let listener_ready = ready(0);
        let display_ready = ready(1);
        let wake_ready = ready(2);

        if listener_ready {
            self.endpoint.accept_pending(&mut self.state)?;
        }
        if display_ready {
            self.endpoint.dispatch(&mut self.state)?;
        }
        // Settle X11 before routing Seatloom input: input injection is
        // hit-tested against libxserver's live X tree, while the domain hit
        // comes from the model. Draining the adapter first keeps both on the
        // same tree, including a restack that arrived in this round.
        if let Some(x11) = self.x11.as_mut() {
            x11.poll(self.state.model_mut())
                .map_err(|error| io::Error::other(error.to_string()))?;
        }
        if wake_ready {
            let mut buffer = [0u8; 64];
            let _ = self.wake_rx.read(&mut buffer);
            self.route_sdk_events();
            if !self.shutdown.load(Ordering::SeqCst) {
                self.endpoint.flush()?;
            }
        }
        self.service_outputs();
        Ok(())
    }

    fn revoke_producer(&mut self) {
        if let Some(x11) = self.x11.as_mut() {
            x11.shutdown(self.state.model_mut());
        }
        self.endpoint.shutdown(&mut self.state);
        let _ = std::fs::remove_file(&self.ready_file);
        self.shutdown.store(true, Ordering::SeqCst);
    }

    fn route_sdk_events(&mut self) {
        while let Ok(event) = self.sdk_events.try_recv() {
            match &event.kind {
                EventKind::Input {
                    kind,
                    code,
                    pressed,
                    x,
                    y,
                    ..
                } => {
                    match kind {
                        InputEventKind::Motion => {
                            self.pointer = seat_motion_relative(self.pointer, *x, *y);
                            self.route_pointer_motion();
                        }
                        InputEventKind::MotionAbsolute | InputEventKind::Touch => {
                            self.pointer = Point::new(*x, *y);
                            self.route_pointer_motion();
                        }
                        InputEventKind::Button => {
                            // Seatloom sends only the Linux button code for a
                            // button event; the position is the pointer carried
                            // from the preceding motion events.
                            let point = self.pointer;
                            let _ = self.state.pointer_motion(point);
                            let hit = self.state.pointer_button(*code, *pressed);
                            if let Some(x11) = self.x11.as_mut() {
                                x11.pointer_button(
                                    self.state.model(),
                                    hit,
                                    x_button(*code),
                                    *pressed,
                                );
                                x11.sync_x_stacking(self.state.model_mut());
                            }
                        }
                        InputEventKind::Key => {
                            if let Some(keycode) = x_keycode(*code) {
                                if let Some(x11) = self.x11.as_mut() {
                                    x11.key(self.state.model(), keycode, *pressed);
                                }
                            }
                        }
                    }
                }
                EventKind::Revoked { .. } => {
                    self.outputs.revoke();
                    self.revoke_producer();
                }
                EventKind::CapabilitiesChanged { .. } => {
                    // Admission follows the effective set of the current
                    // generation, never the one from the initial handshake.
                    if let Some(client) = self.seatloom.as_ref() {
                        self.outputs
                            .set_negotiated(client.negotiated_capabilities());
                    }
                    self.refresh_outputs = true;
                    self.outputs.invalidate();
                }
                EventKind::OutputsChanged { .. } => {
                    self.refresh_outputs = true;
                    self.outputs.invalidate();
                }
                _ => {
                    if let Some(client) = self.seatloom.as_ref() {
                        self.outputs.observe(client, &event);
                    }
                }
            }
        }
    }

    fn route_pointer_motion(&mut self) {
        let point = self.pointer;
        let hit = self.state.pointer_motion(point);
        if let Some(x11) = self.x11.as_mut() {
            x11.pointer_motion(self.state.model(), hit, point);
        }
    }

    /// Apply pending output or capability changes and submit a frame when the
    /// window tree has changed since the last serviced commit.
    fn service_outputs(&mut self) {
        if self.seatloom.is_none() || self.shutdown.load(Ordering::SeqCst) {
            self.report_output_diagnostics();
            return;
        }
        if self.refresh_outputs {
            self.refresh_outputs = false;
            self.outputs.invalidate();
        }
        if let Some(client) = self.seatloom.as_ref() {
            let commits = self.state.model().commit_count();
            let sources = domain_sources(&self.state, self.x11.as_ref());
            self.outputs
                .service(client, self.state.model(), &sources, commits);
        }
        self.report_output_diagnostics();
    }

    /// Submit the newest committed frame once, if an authorized output exists.
    /// A revoked output is refused through this entry too, not only because the
    /// process is closing.
    pub fn submit_domain_frame(&mut self) -> Result<(), AppError> {
        let Some(client) = self.seatloom.as_ref() else {
            return Err(AppError::ProducerGone);
        };
        if self.outputs.any_revoked() {
            return Err(AppError::OutputRevoked);
        }
        let commits = self.state.model().commit_count();
        let sources = domain_sources(&self.state, self.x11.as_ref());
        self.outputs
            .service(client, self.state.model(), &sources, commits);
        self.report_output_diagnostics();
        Ok(())
    }

    pub fn outputs(&self) -> &OutputSet {
        &self.outputs
    }

    /// Diagnostics observed through the production entry. They are also written
    /// to stderr so a supervisor or operator sees the stable refusal code.
    pub fn output_diagnostics(&self) -> &[Diagnostic] {
        &self.output_diagnostics
    }

    fn report_output_diagnostics(&mut self) {
        for diagnostic in self.outputs.drain_diagnostics() {
            eprintln!("luwe-compositor: output: {}", diagnostic.render());
            if self.output_diagnostics.len() == 16 {
                self.output_diagnostics.remove(0);
            }
            self.output_diagnostics.push(diagnostic);
        }
    }

    /// Run until SIGTERM/SIGINT. Exiting terminates only this compositor.
    pub fn run(&mut self) -> io::Result<()> {
        while !self.shutdown.load(Ordering::SeqCst) {
            self.step(100)?;
        }
        Ok(())
    }
}

impl Drop for App {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.ready_file);
        if let Some(client) = self.seatloom.take() {
            let _ = client.disconnect();
        }
    }
}

/// The domain's source pixels, assembled exactly as the output entry uses
/// them. Tests call this same function to catch a dropped X11 source.
fn domain_sources<'a>(state: &'a EndpointState, x11: Option<&'a X11Adapter>) -> DomainSources<'a> {
    DomainSources {
        wayland: state,
        x11: x11.map(|x11| x11 as &dyn FrameSources),
    }
}
#[cfg(test)]
#[path = "app_tests.rs"]
mod tests;

fn seat_motion_relative(current: Point, x: i32, y: i32) -> Point {
    Point::new(current.x.saturating_add(x), current.y.saturating_add(y))
}

/// Map a Linux input button code to an X11 button number. Buttons outside the
/// wired set have no X11 equivalent and are not injected.
fn x_button(code: u32) -> Option<u32> {
    match code {
        0x110 => Some(1),
        0x111 => Some(3),
        0x112 => Some(2),
        0x113 => Some(8),
        0x114 => Some(9),
        _ => None,
    }
}

/// Linux key codes start at 8 less than the corresponding X11 keycode.
fn x_keycode(code: u32) -> Option<u32> {
    if code == 0 {
        return None;
    }
    let keycode = code.checked_add(8)?;
    (keycode <= 255).then_some(keycode)
}
