//! Process wiring: bounded startup, Seatloom producer connection, Wayland
//! endpoint and readiness publication.
//!
//! Readiness is published only after the Wayland socket is listening and the
//! Seatloom producer handshake has completed. A failure anywhere in startup
//! fails only this process: the session supervisor and `seatloomd` are never
//! signalled, and dropping the endpoint removes this login's socket.

use std::fs::File;
use std::io::{self, Read};
use std::os::fd::AsFd;
use std::path::PathBuf;
use std::process;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::thread;

use compositor_core::Point;
use compositor_output::{Diagnostic, OutputSet};
use compositor_wayland::endpoint::{Endpoint, EndpointConfig, EndpointError};
use compositor_wayland::protocols::EndpointState;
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
}

impl App {
    pub fn start(config: AppConfig) -> Result<App, AppError> {
        Self::start_with_proc_root(config, PathBuf::from("/proc"))
    }

    pub(crate) fn start_with_proc_root(
        config: AppConfig,
        proc_root: PathBuf,
    ) -> Result<App, AppError> {
        let AppConfig {
            env,
            credential,
            session_uid,
        } = config;

        // Listen first so the readiness report can only describe a bound socket.
        let (endpoint, state) = Endpoint::bind_with_proc_root(
            EndpointConfig {
                socket_path: env.socket_path.clone(),
                login_generation: env.login_generation,
                login_session: env.login_session.clone(),
                session_uid,
            },
            proc_root,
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
                    let point = Point::new(*x, *y);
                    match kind {
                        InputEventKind::Motion
                        | InputEventKind::MotionAbsolute
                        | InputEventKind::Touch => {
                            self.state.pointer_motion(point);
                        }
                        InputEventKind::Button => {
                            self.state.pointer_motion(point);
                            self.state.pointer_button(*code, *pressed);
                        }
                        InputEventKind::Key => {}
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
            self.outputs
                .service(client, self.state.model(), &self.state, commits);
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
        self.outputs
            .service(client, self.state.model(), &self.state, commits);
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

#[cfg(test)]
#[path = "app_tests.rs"]
mod tests;
