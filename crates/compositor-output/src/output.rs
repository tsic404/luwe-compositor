//! Per-output Domain submission state.
//!
//! One `OutputState` owns everything one authorized output needs: the frame
//! target bound to its capability snapshot, the two-frame candidate queue, the
//! registered source buffers and their reuse state, and the receipt ledger for
//! the current connection generation. It submits only complete frames, never
//! reuses a source before its settlement, and keeps late receipts of an
//! earlier generation on that generation's own tickets.
//!
//! Bounds: at most two registered source buffers and two candidate frames per
//! output, one in-flight request, a finished request is forgotten as soon as it
//! is applied, and a retired snapshot only settles and releases its buffers
//! before it is dropped.

use std::cell::Cell;
use std::collections::{BTreeMap, VecDeque};
use std::fs::File;
use std::io::{self, Seek, SeekFrom, Write};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

use compositor_core::{FrameSources, SessionModel};
use seatloom_protocol::{BufferDescriptor, Capabilities, Outputs, SubmitBuffer};
use seatloom_sdk::{BufferHandle, SdkError};
use tempfile::tempfile;
use thiserror::Error;

use crate::frame::{plan_frame, DomainFrame, FrameError, OutputTarget};
use crate::ledger::{Observed, ReceiptError, ReceiptLedger, SubmitIds, Terminal};
use crate::queue::{InFlight, Offer, OutputQueue, Queued};
use crate::raster::{compose, RasterError};

/// One output keeps at most two source buffers: the executing frame's and the
/// pending frame's. A third request for storage is backpressure, not growth.
const MAX_SOURCE_BUFFERS: usize = 2;
const MAX_DIAGNOSTICS: usize = 32;

/// Stable diagnostic codes this crate emits. Operators and tests match on
/// these words; none of them claims a device operation or a physical commit.
pub const DIAGNOSTIC_CODES: [&str; 8] = [
    "buffer_backpressure",
    "buffer_registration_rejected",
    "buffer_release_rejected",
    "frame_compose_rejected",
    "frame_plan_rejected",
    "frame_submit_rejected",
    "output_refused",
    "receipt_rejected",
];

/// The producer operations this state needs from a live Seatloom connection.
pub trait Producer {
    fn outputs(&self) -> Result<Outputs, SdkError>;
    fn capabilities(
        &self,
        output_id: u64,
        output_generation: u32,
    ) -> Result<Capabilities, SdkError>;
    fn register(
        &self,
        descriptor: &BufferDescriptor,
        fds: &[BorrowedFd<'_>],
    ) -> Result<BufferHandle, SdkError>;
    fn submit(
        &self,
        submission: SubmitBuffer,
        acquire_fence: BorrowedFd<'_>,
    ) -> Result<u64, SdkError>;
    fn release(&self, buffer: &BufferHandle) -> Result<u64, SdkError>;
}

impl Producer for seatloom_sdk::Client {
    fn outputs(&self) -> Result<Outputs, SdkError> {
        seatloom_sdk::Client::outputs(self)
    }

    fn capabilities(
        &self,
        output_id: u64,
        output_generation: u32,
    ) -> Result<Capabilities, SdkError> {
        seatloom_sdk::Client::capabilities(self, output_id, output_generation)
    }

    fn register(
        &self,
        descriptor: &BufferDescriptor,
        fds: &[BorrowedFd<'_>],
    ) -> Result<BufferHandle, SdkError> {
        self.register_buffer(descriptor, fds)
    }

    fn submit(
        &self,
        submission: SubmitBuffer,
        acquire_fence: BorrowedFd<'_>,
    ) -> Result<u64, SdkError> {
        seatloom_sdk::Client::submit(self, submission, acquire_fence)
    }

    fn release(&self, buffer: &BufferHandle) -> Result<u64, SdkError> {
        self.release_buffer(buffer)
    }
}

/// Frame numbers belong to the producer connection and strictly increase across
/// every output and every snapshot of that connection.
#[derive(Debug, Default)]
pub struct FrameIds {
    next: Cell<u64>,
}

impl FrameIds {
    pub fn new() -> Self {
        FrameIds { next: Cell::new(1) }
    }

    fn take(&self) -> u64 {
        let id = self.next.get();
        self.next.set(id + 1);
        id
    }

    pub fn peek(&self) -> u64 {
        self.next.get()
    }
}

#[derive(Debug, Error)]
pub enum OutputError {
    #[error("domain output path is revoked")]
    Revoked,
    #[error("no authorized output is available")]
    NoOutputs,
    #[error("unknown source buffer {0}")]
    UnknownBuffer(u64),
    #[error("frame: {0}")]
    Frame(#[from] FrameError),
    #[error("raster: {0}")]
    Raster(#[from] RasterError),
    #[error("producer: {0}")]
    Producer(#[from] SdkError),
    #[error("receipt: {0}")]
    Receipt(#[from] ReceiptError),
    #[error("storage: {0}")]
    Storage(#[from] io::Error),
}

/// A bounded, stable diagnostic. Codes are the vocabulary operators and tests
/// match on; they never claim a physical commit or a device operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    pub code: &'static str,
    pub detail: Option<String>,
}

impl Diagnostic {
    pub fn render(&self) -> String {
        match &self.detail {
            Some(detail) => format!("{}: {detail}", self.code),
            None => self.code.to_string(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BufferState {
    Registered,
    Pending,
    InFrame,
    Reusable,
    Retiring,
    /// The server rejected the release without proving destruction. The
    /// registration stays, and the same handle is not retried.
    ReleaseFailed,
    Quarantined,
}

impl BufferState {
    fn available(self) -> bool {
        matches!(self, BufferState::Registered | BufferState::Reusable)
    }

    fn releasable(self) -> bool {
        matches!(
            self,
            BufferState::Registered | BufferState::Pending | BufferState::Reusable
        )
    }
}

struct SourceBuffer {
    file: File,
    handle: BufferHandle,
    state: BufferState,
    /// Request id of an in-flight `RELEASE_BUFFER`; `None` on a retryable
    /// release attempt whose outcome is not yet known.
    release_request: Option<u64>,
}

/// Outstanding source registrations one connection may hold across all live
/// and retired snapshots. Per-output slots alone let every capability change
/// retain another unproven release, so the connection gets one explicit cap.
pub const MAX_CONNECTION_REGISTRATIONS: usize = 6;

/// Submission state for one authorized output and one connection generation.
pub struct OutputState {
    epoch: u64,
    target: OutputTarget,
    queue: OutputQueue,
    ledger: ReceiptLedger,
    buffers: BTreeMap<u64, SourceBuffer>,
    next_content_revision: u64,
    serviced_commits: u64,
    revoked: bool,
    retired: bool,
    diagnostics: VecDeque<Diagnostic>,
    scratch: Vec<u8>,
    last_terminal: Option<Terminal>,
    completed_frames: u64,
}

impl OutputState {
    pub fn new(epoch: u64, target: OutputTarget) -> Self {
        OutputState {
            epoch,
            target,
            queue: OutputQueue::new(),
            ledger: ReceiptLedger::new(epoch),
            buffers: BTreeMap::new(),
            next_content_revision: 0,
            serviced_commits: u64::MAX,
            revoked: false,
            retired: false,
            diagnostics: VecDeque::new(),
            scratch: Vec::new(),
            last_terminal: None,
            completed_frames: 0,
        }
    }

    pub fn target(&self) -> &OutputTarget {
        &self.target
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    pub fn revoked(&self) -> bool {
        self.revoked
    }

    pub fn retired(&self) -> bool {
        self.retired
    }

    pub fn queue(&self) -> &OutputQueue {
        &self.queue
    }

    pub fn diagnostics(&self) -> impl Iterator<Item = &Diagnostic> {
        self.diagnostics.iter()
    }

    pub fn drain_diagnostics(&mut self) -> Vec<Diagnostic> {
        self.diagnostics.drain(..).collect()
    }

    pub fn settlement(&self, request: u64) -> Option<&crate::ledger::Settlement> {
        self.ledger.settlement(self.epoch, request)
    }

    pub fn buffer_available(&self, buffer_id: u64) -> bool {
        self.buffers
            .get(&buffer_id)
            .is_some_and(|buffer| buffer.state.available())
    }

    pub fn buffer_count(&self) -> usize {
        self.buffers.len()
    }

    /// Whether this output holds settled storage that can be released.
    pub fn has_settled_buffer(&self) -> bool {
        self.buffers
            .values()
            .any(|buffer| buffer.state == BufferState::Reusable)
    }

    /// Release one settled registration so the connection can give its slot to
    /// a starved output. The storage is released through the real
    /// `RELEASE_BUFFER`, never by assuming destruction.
    pub fn yield_settled(&mut self, producer: &dyn Producer) -> bool {
        let Some(buffer_id) = self
            .buffers
            .iter()
            .find(|(_, buffer)| buffer.state == BufferState::Reusable)
            .map(|(id, _)| *id)
        else {
            return false;
        };
        self.release_buffer(producer, buffer_id);
        true
    }

    pub fn quarantined_buffers(&self) -> usize {
        self.buffers
            .values()
            .filter(|buffer| buffer.state == BufferState::Quarantined)
            .count()
    }

    pub fn tracked_requests(&self) -> usize {
        self.ledger.tracked()
    }

    pub fn is_reusable(&self, buffer_id: u64) -> bool {
        self.ledger.is_reusable(self.epoch, buffer_id)
    }

    pub fn last_terminal(&self) -> Option<Terminal> {
        self.last_terminal
    }

    pub fn completed_frames(&self) -> u64 {
        self.completed_frames
    }

    /// Read back the pixels of a registered source buffer, for diagnostics and
    /// verification that the submitted storage matches the composition.
    pub fn read_buffer(&self, buffer_id: u64, len: usize) -> io::Result<Option<Vec<u8>>> {
        let Some(buffer) = self.buffers.get(&buffer_id) else {
            return Ok(None);
        };
        let mut file = buffer.file.try_clone()?;
        file.seek(SeekFrom::Start(0))?;
        let mut bytes = vec![0u8; len];
        std::io::Read::read_exact(&mut file, &mut bytes)?;
        Ok(Some(bytes))
    }

    /// Compose, queue and submit the newest committed frame. A frame that does
    /// not fit the two candidate slots replaces the pending candidate, whose
    /// storage is still unconsumed and returns to the pool immediately.
    pub fn service(
        &mut self,
        producer: &dyn Producer,
        model: &SessionModel,
        sources: &dyn FrameSources,
        commits: u64,
        ids: &FrameIds,
        allow_registration: bool,
    ) -> Result<(), OutputError> {
        if self.revoked {
            return Err(OutputError::Revoked);
        }
        if self.retired {
            return Ok(());
        }
        if commits == self.serviced_commits {
            return Ok(());
        }
        self.serviced_commits = commits;

        let frame = plan_frame(&self.target, self.next_content_revision);
        if let Err(error) = self.compose_frame(model, sources, &frame) {
            self.note("frame_compose_rejected", Some(error.to_string()));
            return Err(error);
        }
        self.next_content_revision += 1;

        // A pending candidate is not submitted yet, so a newer frame can take
        // its storage before the new candidate is built.
        let displaced = self.queue.take_pending_for_replace();
        if let Some(displaced) = &displaced {
            self.restore_or_release(producer, displaced.buffer_id);
        }

        let Some(buffer_id) = self.acquire_buffer(producer, &frame, allow_registration)? else {
            if let Some(displaced) = displaced {
                self.restore_or_release(producer, displaced.buffer_id);
            }
            return Ok(());
        };
        self.write_buffer(buffer_id, &frame)?;
        let buffer_generation = self
            .buffers
            .get(&buffer_id)
            .map(|buffer| buffer.handle.generation)
            .unwrap_or_default();
        let queued = Queued {
            frame,
            buffer_id,
            buffer_generation,
        };
        match self.queue.offer(queued) {
            Offer::Submit(queued) => self.submit(producer, queued, ids),
            Offer::Hold => {
                self.set_buffer(buffer_id, BufferState::Pending);
                Ok(())
            }
        }
    }

    /// Apply one receipt delivered on this output's connection generation.
    /// A terminal receipt frees the executing slot and starts the pending
    /// frame; a completing reusable receipt is what makes storage reusable.
    pub fn observe(
        &mut self,
        producer: &dyn Producer,
        event: &seatloom_sdk::Event,
        ids: &FrameIds,
    ) -> Result<bool, OutputError> {
        let observed = self.ledger.observe(self.epoch, event)?;
        let request = event.request_id;
        if request != 0 {
            if let Some(settlement) = self.ledger.settlement(self.epoch, request).cloned() {
                if self.queue.tracks(request) && settlement.terminal_reached() {
                    self.last_terminal = settlement.terminal;
                    self.completed_frames += 1;
                    // A terminal receipt alone does not free the submission
                    // slot: the request can still hold unread tickets, and a
                    // new frame must not be sent until it completes. The
                    // pending candidate may still be replaced.
                }
                if settlement.completed {
                    // The slot is free only now; the old request's storage is
                    // returned before any attempt to start the next candidate,
                    // so a failed promotion never leaves the old ticket
                    // unfinished.
                    self.queue.on_terminal(request);
                    let buffer_id = settlement.ids.buffer_id;
                    if settlement.reusable() {
                        self.storage_settled(producer, buffer_id);
                    } else if settlement.rejected_without_read() {
                        // A completed rejection before acceptance created no
                        // read ticket: the slot is provably unconsumed.
                        self.restore_or_release(producer, buffer_id);
                    }
                    self.ledger.forget(request);
                    if !self.retired && !self.revoked {
                        if let Some(queued) = self.queue.take_pending() {
                            if let Err(error) = self.submit(producer, queued, ids) {
                                self.note("frame_submit_rejected", Some(error.to_string()));
                            }
                        }
                    }
                }
            }
            let completed_release = self
                .ledger
                .release(self.epoch, request)
                .is_some_and(|release| release.completed);
            if completed_release {
                if let Some(release) = self.ledger.take_release(request) {
                    if release.destroyed {
                        self.buffers.remove(&release.buffer_id);
                        self.ledger.forget_reusable(release.buffer_id);
                    } else if let Some(buffer) = self.buffers.get_mut(&release.buffer_id) {
                        // Proof of destruction is missing either way. A
                        // request-level backpressure answer can be retried; any
                        // other rejection is permanent for this handle, so the
                        // registration stays but is never resent.
                        buffer.state = if release.retryable {
                            BufferState::Retiring
                        } else {
                            BufferState::ReleaseFailed
                        };
                        buffer.release_request = None;
                        self.note(
                            "buffer_release_rejected",
                            Some(if release.retryable {
                                "release completed without destruction".to_string()
                            } else {
                                "release rejected permanently".to_string()
                            }),
                        );
                    }
                }
            }
        }
        Ok(matches!(observed, Observed::Applied))
    }

    /// Stop serving this snapshot. The in-flight frame still settles and only
    /// releases its storage; a pending candidate is disposed instead of being
    /// submitted with a stale generation.
    pub fn retire(&mut self) {
        self.retired = true;
        if let Some(pending) = self.queue.take_pending_for_replace() {
            // Its storage was never submitted. It is released lazily by
            // `release_retired`, which has the producer handle.
            self.set_buffer(pending.buffer_id, BufferState::Registered);
        }
    }

    /// Release every buffer that is not still being read. Called for retired
    /// states until `drained` reports that nothing is left to settle.
    pub fn release_retired(&mut self, producer: &dyn Producer) {
        let releasable: Vec<u64> = self
            .buffers
            .iter()
            .filter(|(_, buffer)| {
                buffer.state.releasable()
                    || (buffer.state == BufferState::Retiring && buffer.release_request.is_none())
            })
            .map(|(id, _)| *id)
            .collect();
        for buffer_id in releasable {
            self.release_buffer(producer, buffer_id);
        }
    }

    /// Whether a retired state has nothing left to settle or release.
    pub fn drained(&self) -> bool {
        self.retired
            && self.buffers.is_empty()
            && self.queue.in_flight().is_none()
            && self.ledger.unsettled(self.epoch).is_empty()
    }

    /// Stop accepting new frames. Unsettled tickets stay on their own
    /// generation and are never reported as reusable.
    pub fn revoke(&mut self) {
        self.revoked = true;
        if let Some(pending) = self.queue.take_pending_for_replace() {
            self.set_buffer(pending.buffer_id, BufferState::Registered);
        }
    }

    fn submit(
        &mut self,
        producer: &dyn Producer,
        queued: Queued,
        ids: &FrameIds,
    ) -> Result<(), OutputError> {
        let frame_id = ids.take();
        let submission = SubmitBuffer {
            frame_id,
            output_id: queued.frame.output_id,
            output_generation: queued.frame.output_generation,
            capability_generation: queued.frame.capability_generation,
            buffer_id: queued.buffer_id,
            buffer_generation: queued.buffer_generation,
            content_revision: queued.frame.content_revision,
            damage: vec![self.target.output_rect()],
            desired_present_time_ns: None,
            acquire_fence_slot: 0,
            color_space: Some(queued.frame.color_space.clone()),
            transfer_function: Some(queued.frame.transfer_function.clone()),
            transform: Some(queued.frame.transform),
        };
        let fence = ready_fence()?;
        match producer.submit(submission, fence.as_fd()) {
            Ok(request) => {
                self.ledger.track(
                    request,
                    SubmitIds {
                        frame_id,
                        output_id: queued.frame.output_id,
                        output_generation: queued.frame.output_generation,
                        buffer_id: queued.buffer_id,
                        buffer_generation: queued.buffer_generation,
                    },
                );
                self.set_buffer(queued.buffer_id, BufferState::InFrame);
                self.queue.on_submitted(InFlight {
                    request,
                    frame_id,
                    buffer_id: queued.buffer_id,
                    buffer_generation: queued.buffer_generation,
                });
                Ok(())
            }
            Err(error) => {
                self.note("frame_submit_rejected", Some(error.to_string()));
                self.after_submit_failure(producer, queued.buffer_id, &error);
                Err(OutputError::Producer(error))
            }
        }
    }

    fn compose_frame(
        &mut self,
        model: &SessionModel,
        sources: &dyn FrameSources,
        frame: &DomainFrame,
    ) -> Result<(), OutputError> {
        let len = frame.storage_len() as usize;
        self.scratch.resize(len, 0);
        compose(
            &mut self.scratch[..len],
            frame.width,
            frame.height,
            frame.stride,
            model,
            sources,
        )?;
        Ok(())
    }

    fn acquire_buffer(
        &mut self,
        producer: &dyn Producer,
        frame: &DomainFrame,
        allow_registration: bool,
    ) -> Result<Option<u64>, OutputError> {
        if let Some(id) = self
            .buffers
            .iter()
            .find(|(id, buffer)| buffer.state.available() && !self.queue.uses_buffer(**id))
            .map(|(id, _)| *id)
        {
            return Ok(Some(id));
        }
        if self.buffers.len() >= MAX_SOURCE_BUFFERS || !allow_registration {
            self.note("buffer_backpressure", None);
            return Ok(None);
        }
        let file = tempfile()?;
        file.set_len(frame.storage_len())?;
        let descriptor = frame.descriptor(self.target.sync_type);
        let handle = match producer.register(&descriptor, &[file.as_fd()]) {
            Ok(handle) => handle,
            Err(error) => {
                self.note("buffer_registration_rejected", Some(error.to_string()));
                return Err(OutputError::Producer(error));
            }
        };
        let id = handle.id;
        self.buffers.insert(
            id,
            SourceBuffer {
                file,
                handle,
                state: BufferState::Registered,
                release_request: None,
            },
        );
        Ok(Some(id))
    }

    fn write_buffer(&mut self, buffer_id: u64, frame: &DomainFrame) -> Result<(), OutputError> {
        let len = frame.storage_len() as usize;
        let Some(buffer) = self.buffers.get_mut(&buffer_id) else {
            return Err(OutputError::UnknownBuffer(buffer_id));
        };
        buffer.file.seek(SeekFrom::Start(0))?;
        buffer.file.write_all(&self.scratch[..len])?;
        Ok(())
    }

    fn set_buffer(&mut self, buffer_id: u64, state: BufferState) {
        if let Some(buffer) = self.buffers.get_mut(&buffer_id) {
            buffer.state = state;
        }
    }

    /// Storage finished reading. A live snapshot keeps it for the next frame; a
    /// retired one releases the registration.
    fn storage_settled(&mut self, producer: &dyn Producer, buffer_id: u64) {
        if self.retired {
            self.release_buffer(producer, buffer_id);
        } else {
            self.set_buffer(buffer_id, BufferState::Reusable);
        }
    }

    fn restore_or_release(&mut self, producer: &dyn Producer, buffer_id: u64) {
        if self.retired {
            self.release_buffer(producer, buffer_id);
        } else {
            self.restore_buffer(buffer_id);
        }
    }

    fn restore_buffer(&mut self, buffer_id: u64) {
        if self.is_reusable(buffer_id) {
            self.set_buffer(buffer_id, BufferState::Reusable);
        } else {
            self.set_buffer(buffer_id, BufferState::Registered);
        }
    }

    fn release_buffer(&mut self, producer: &dyn Producer, buffer_id: u64) {
        let Some(buffer) = self.buffers.get(&buffer_id) else {
            return;
        };
        // A release whose request is already in flight must not be sent twice;
        // an earlier failure without proof is retried on the next pass.
        if buffer.state == BufferState::Retiring && buffer.release_request.is_some() {
            return;
        }
        let handle = buffer.handle;
        match producer.release(&handle) {
            Ok(request) => {
                self.ledger
                    .track_release(request, handle.id, handle.generation);
                if let Some(buffer) = self.buffers.get_mut(&buffer_id) {
                    buffer.state = BufferState::Retiring;
                    buffer.release_request = Some(request);
                }
            }
            // Never reached the server: the reservation is still ours, so the
            // storage returns to the pool and the release is retried by the
            // next retirement pass.
            Err(SdkError::Backpressure) => {
                self.note(
                    "buffer_release_rejected",
                    Some("release backpressure".to_string()),
                );
                self.set_buffer(buffer_id, BufferState::Reusable);
            }
            // Connection is gone: the server cannot hold the import anymore,
            // so this is a proven connection-level retirement.
            Err(SdkError::Disconnected) => {
                self.note(
                    "buffer_release_rejected",
                    Some("release while disconnected".to_string()),
                );
                self.buffers.remove(&buffer_id);
                self.ledger.forget_reusable(buffer_id);
            }
            Err(error) => {
                self.note("buffer_release_rejected", Some(error.to_string()));
                if let Some(buffer) = self.buffers.get_mut(&buffer_id) {
                    buffer.state = BufferState::Retiring;
                    buffer.release_request = None;
                }
            }
        }
    }

    /// A submit that never reached the server leaves the storage unconsumed;
    /// one whose outcome is unknown stays quarantined and is never reused.
    fn after_submit_failure(&mut self, producer: &dyn Producer, buffer_id: u64, error: &SdkError) {
        if matches!(error, SdkError::Backpressure | SdkError::Disconnected) {
            self.restore_or_release(producer, buffer_id);
        } else {
            self.set_buffer(buffer_id, BufferState::Quarantined);
        }
    }

    fn note(&mut self, code: &'static str, detail: Option<String>) {
        if self.diagnostics.len() == MAX_DIAGNOSTICS {
            self.diagnostics.pop_front();
        }
        self.diagnostics.push_back(Diagnostic { code, detail });
    }
}

/// Every authorized output of one connection generation, plus the retired
/// snapshots kept only until their receipts settle and their buffers release.
pub struct OutputSet {
    epoch: u64,
    negotiated: Vec<String>,
    ids: FrameIds,
    live: Vec<OutputState>,
    retired: Vec<OutputState>,
    discovered: bool,
    revoked: bool,
    /// Starting index for the registration admission order, so a single free
    /// slot is not always taken by the first live output in the list.
    admission_cursor: usize,
    blocker: Option<OutputBlocker>,
    diagnostics: VecDeque<Diagnostic>,
}

/// Why no output can carry a frame right now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutputBlocker {
    NoOutputs,
    Discovery(String),
}

impl OutputSet {
    pub fn new(epoch: u64) -> Self {
        OutputSet {
            epoch,
            negotiated: Vec::new(),
            ids: FrameIds::new(),
            live: Vec::new(),
            retired: Vec::new(),
            discovered: false,
            revoked: false,
            admission_cursor: 0,
            blocker: None,
            diagnostics: VecDeque::new(),
        }
    }

    /// The effective capability set of the current connection. Admission uses
    /// exactly this set; it is never assumed from the initial handshake.
    pub fn set_negotiated(&mut self, capabilities: Vec<String>) {
        self.negotiated = capabilities;
    }

    pub fn negotiated(&self) -> &[String] {
        &self.negotiated
    }

    pub fn blocker(&self) -> Option<&OutputBlocker> {
        self.blocker.as_ref()
    }

    pub fn states(&self) -> &[OutputState] {
        &self.live
    }

    pub fn retired(&self) -> &[OutputState] {
        &self.retired
    }

    /// Outstanding registrations this connection holds, live and retired.
    pub fn registration_total(&self) -> usize {
        self.live
            .iter()
            .chain(self.retired.iter())
            .map(OutputState::buffer_count)
            .sum()
    }

    pub fn any_revoked(&self) -> bool {
        self.revoked
            || self.live.iter().any(|state| state.revoked())
            || self.retired.iter().any(|state| state.revoked())
    }

    pub fn diagnostics(&self) -> impl Iterator<Item = &Diagnostic> {
        self.diagnostics.iter()
    }

    pub fn drain_diagnostics(&mut self) -> Vec<Diagnostic> {
        let mut drained: Vec<Diagnostic> = self.diagnostics.drain(..).collect();
        for state in self.live.iter_mut().chain(self.retired.iter_mut()) {
            drained.extend(state.drain_diagnostics());
        }
        drained
    }

    /// Query the authorized outputs and bind each to its capability snapshot.
    /// A snapshot that lacks a required field, does not announce the Buffer
    /// tier in the current effective set, or does not offer a storage format
    /// this path implements is refused with a stable reason.
    pub fn discover(&mut self, producer: &dyn Producer) -> Result<(), OutputError> {
        if self.revoked {
            return Err(OutputError::Revoked);
        }
        if self.discovered {
            return Ok(());
        }
        self.discovered = true;
        let outputs = match producer.outputs() {
            Ok(outputs) => outputs,
            Err(error) => {
                self.blocker = Some(OutputBlocker::Discovery(error.to_string()));
                return Err(OutputError::Producer(error));
            }
        };
        let mut states = Vec::new();
        for view in outputs.outputs {
            let capabilities = match producer.capabilities(view.output_id, view.output_generation) {
                Ok(capabilities) => capabilities,
                Err(error) => {
                    return Err(OutputError::Producer(error));
                }
            };
            // Admission needs both the effective set from the current
            // notification and the set the queried snapshot carries; a
            // disagreement is refused instead of admitting an unproven tier.
            let effective: Vec<String> = capabilities
                .capabilities
                .iter()
                .filter(|name| self.negotiated.contains(name))
                .cloned()
                .collect();
            match OutputTarget::select(&view, &capabilities, &effective) {
                Ok(target) => states.push(OutputState::new(self.epoch, target)),
                Err(refusal) => {
                    self.diagnostics.push_back(Diagnostic {
                        code: "output_refused",
                        detail: Some(format!("{}: {}", view.alias, refusal.code())),
                    });
                }
            }
        }
        if states.is_empty() {
            self.blocker = Some(OutputBlocker::NoOutputs);
            return Err(OutputError::NoOutputs);
        }
        self.retire_live();
        self.live = states;
        Ok(())
    }

    /// Output or capability generations changed: stop submitting with these
    /// snapshots, keep them only for settlement and buffer release, and
    /// re-query on the next service pass.
    pub fn invalidate(&mut self) {
        if self.discovered {
            self.retire_live();
            self.discovered = false;
            self.blocker = None;
        }
    }

    fn retire_live(&mut self) {
        for mut state in self.live.drain(..) {
            state.retire();
            self.retired.push(state);
        }
    }

    /// When the connection is full and a live output has no registration, an
    /// output holding settled storage releases one registration so the freed
    /// slot can move instead of staying with the first output in the list.
    fn yield_for_starved(&mut self, producer: &dyn Producer) {
        if self.registration_total() < MAX_CONNECTION_REGISTRATIONS {
            return;
        }
        if !self.live.iter().any(|state| state.buffer_count() == 0) {
            return;
        }
        let live = self.live.len();
        for offset in 0..live {
            let index = (self.admission_cursor + offset) % live;
            if self.live[index].has_settled_buffer() {
                self.admission_cursor = (index + 1) % live;
                self.live[index].yield_settled(producer);
                return;
            }
        }
    }

    pub fn service(
        &mut self,
        producer: &dyn Producer,
        model: &SessionModel,
        sources: &dyn FrameSources,
        commits: u64,
    ) {
        if self.revoked || !self.discovered && self.discover(producer).is_err() {
            return;
        }
        self.yield_for_starved(producer);
        let ids = &self.ids;
        let mut used = self.registration_total();
        let mut blocked_index: Option<usize> = None;
        for offset in 0..self.live.len() {
            let index = (self.admission_cursor + offset) % self.live.len();
            let before = self.live[index].buffer_count();
            let allow_registration = used < MAX_CONNECTION_REGISTRATIONS;
            let _ = self.live[index].service(
                producer,
                model,
                sources,
                commits,
                ids,
                allow_registration,
            );
            used = used - before + self.live[index].buffer_count();
            if !allow_registration && before == 0 && blocked_index.is_none() {
                blocked_index = Some(index);
            }
        }
        if let Some(index) = blocked_index {
            self.admission_cursor = index;
        }
        self.service_retired(producer);
    }

    /// Deliver an event to every live and retired output. Each ledger keeps its
    /// own generation's tickets; a receipt for another output's request is
    /// counted as untracked and changes nothing.
    pub fn observe(&mut self, producer: &dyn Producer, event: &seatloom_sdk::Event) -> bool {
        let ids = &self.ids;
        let mut tracked = false;
        for state in self.live.iter_mut().chain(self.retired.iter_mut()) {
            match state.observe(producer, event, ids) {
                Ok(applied) => tracked |= applied,
                Err(error) => {
                    state.note("receipt_rejected", Some(error.to_string()));
                }
            }
        }
        self.service_retired(producer);
        tracked
    }

    fn service_retired(&mut self, producer: &dyn Producer) {
        for state in &mut self.retired {
            state.release_retired(producer);
        }
        // A snapshot that has nothing left to settle or release is dropped; the
        // already-released registrations do not accumulate per change.
        self.retired.retain(|state| !state.drained());
    }

    pub fn revoke(&mut self) {
        self.revoked = true;
        for state in self.live.iter_mut().chain(self.retired.iter_mut()) {
            state.revoke();
        }
    }
}

fn ready_fence() -> io::Result<OwnedFd> {
    let (read_end, write_end) = nix::unistd::pipe().map_err(errno_to_io)?;
    nix::unistd::write(&write_end, b"ready").map_err(errno_to_io)?;
    drop(write_end);
    Ok(read_end)
}

fn errno_to_io(errno: nix::errno::Errno) -> io::Error {
    io::Error::from_raw_os_error(errno as i32)
}

#[cfg(test)]
#[path = "output_tests.rs"]
mod tests;
