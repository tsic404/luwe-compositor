//! Receipt settlement for one producer connection generation.
//!
//! Seatloom settles a frame as `ACCEPTED`, then exactly one of
//! `PRESENTED`/`DISCARDED`, then one `BUFFER_REUSABLE` per reader ticket. Only
//! the receipt whose `request_complete` is set finishes a request, and storage
//! is never reusable on `ACCEPTED` or `PRESENTED` alone.
//!
//! Receipts are kept per connection generation. A late receipt from an earlier
//! generation can only settle that generation's own tickets: it can never
//! finish a newer ticket or make a newer buffer reusable, even when the
//! numeric request or buffer id happens to repeat.
//!
//! State is bounded: a finished request is removed by its owner, duplicate
//! detection keeps only the last delivered event id, and the reusable marker is
//! cleared when the storage is submitted again.

use std::collections::{BTreeMap, BTreeSet};

use seatloom_protocol::{DiscardReason, Reason, ReuseReason};
use seatloom_sdk::{Event, EventKind};
use thiserror::Error;

/// Identifiers a submit request was issued with. Every event for the request
/// must repeat them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SubmitIds {
    pub frame_id: u64,
    pub output_id: u64,
    pub output_generation: u32,
    pub buffer_id: u64,
    pub buffer_generation: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Terminal {
    Presented {
        output_frame_id: u64,
    },
    Discarded {
        reason: DiscardReason,
    },
    /// The request failed before any frame terminal.
    Rejected {
        reason: Reason,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settlement {
    pub request: u64,
    pub ids: SubmitIds,
    pub accepted: bool,
    pub snapshot_id: Option<u64>,
    pub terminal: Option<Terminal>,
    pub tickets: BTreeSet<u64>,
    pub quarantined: bool,
    pub completed: bool,
}

impl Settlement {
    pub fn terminal_reached(&self) -> bool {
        self.terminal.is_some()
    }

    /// Storage is reusable only after the completing receipt and with every
    /// reader ticket settled. Quarantined storage is never reusable.
    pub fn reusable(&self) -> bool {
        self.completed
            && !self.quarantined
            && !self.tickets.is_empty()
            && matches!(
                self.terminal,
                Some(Terminal::Presented { .. }) | Some(Terminal::Discarded { .. })
            )
    }

    /// A rejection before acceptance with no reader ticket is proof that the
    /// frame never read the storage, so its slot can be returned.
    pub fn rejected_without_read(&self) -> bool {
        !self.accepted
            && self.tickets.is_empty()
            && matches!(self.terminal, Some(Terminal::Rejected { .. }))
            && self.completed
    }
}

/// A buffer retirement request. `BUFFER_RETIRED` announces the retirement and
/// `BUFFER_DESTROYED` completes it; an error completes it without proof of
/// destruction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    pub request: u64,
    pub buffer_id: u64,
    pub buffer_generation: u32,
    pub retired: bool,
    pub destroyed: bool,
    pub completed: bool,
    /// An error completed this release without proof of destruction; only a
    /// request-level backpressure answer is worth retrying for the same handle.
    pub retryable: bool,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ReceiptError {
    #[error("receipt belongs to connection generation {0}, which this ledger does not hold")]
    UnknownGeneration(u64),
    #[error("received an event for untracked request {0}")]
    UnknownRequest(u64),
    #[error("ACCEPTED cannot complete request {request}")]
    AcceptedCompleted { request: u64 },
    #[error("request {request} was accepted twice")]
    AcceptedRepeated { request: u64 },
    #[error("terminal receipt for request {request} arrived before ACCEPTED")]
    TerminalBeforeAccepted { request: u64 },
    #[error("request {request} already reached a terminal receipt")]
    TerminalRepeated { request: u64 },
    #[error("request {request} carried a mismatched {field}")]
    IdentifierMismatch { request: u64, field: &'static str },
    #[error("reader ticket {ticket_id} for request {request} arrived before the frame terminal")]
    TicketBeforeTerminal { request: u64, ticket_id: u64 },
    #[error("reader ticket {ticket_id} for request {request} settled twice")]
    TicketRepeated { request: u64, ticket_id: u64 },
    #[error("request {request} received an event after it completed")]
    EventAfterCompletion { request: u64 },
    #[error("release request {request} received a submit receipt")]
    ReleaseGotSubmitReceipt { request: u64 },
}

/// What observing one event did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Observed {
    Applied,
    /// A connection-level notice with no request.
    Connection,
    /// A repeated or already-seen event id; applied once.
    Duplicate,
    /// The request is not tracked by this generation.
    Untracked,
}

#[derive(Default)]
struct Generation {
    last_event_id: u64,
    duplicates: u64,
    submits: BTreeMap<u64, Settlement>,
    releases: BTreeMap<u64, Release>,
    reusable: BTreeSet<u64>,
    untracked: u64,
}

/// Receipt state for one producer connection and every earlier generation it
/// keeps for late settlement.
pub struct ReceiptLedger {
    current: u64,
    generations: BTreeMap<u64, Generation>,
}

impl ReceiptLedger {
    pub fn new(generation: u64) -> Self {
        let mut generations = BTreeMap::new();
        generations.insert(generation, Generation::default());
        ReceiptLedger {
            current: generation,
            generations,
        }
    }

    pub fn generation(&self) -> u64 {
        self.current
    }

    /// Start a new connection generation. Earlier generations stay available
    /// so their own late receipts settle their own tickets, but they can never
    /// reach the new generation's state.
    pub fn advance(&mut self, generation: u64) {
        self.generations.entry(generation).or_default();
        self.current = generation;
    }

    pub fn track(&mut self, request: u64, ids: SubmitIds) {
        if let Some(generation) = self.generations.get_mut(&self.current) {
            // A new submission reads the storage again; reuse is not inherited
            // from an earlier frame that happened to use the same buffer.
            generation.reusable.remove(&ids.buffer_id);
            generation.submits.insert(
                request,
                Settlement {
                    request,
                    ids,
                    accepted: false,
                    snapshot_id: None,
                    terminal: None,
                    tickets: BTreeSet::new(),
                    quarantined: false,
                    completed: false,
                },
            );
        }
    }

    pub fn track_release(&mut self, request: u64, buffer_id: u64, buffer_generation: u32) {
        if let Some(generation) = self.generations.get_mut(&self.current) {
            generation.releases.insert(
                request,
                Release {
                    request,
                    buffer_id,
                    buffer_generation,
                    retired: false,
                    destroyed: false,
                    completed: false,
                    retryable: false,
                },
            );
        }
    }

    /// Remove a finished request. The owning state calls this once it applied
    /// the outcome, which keeps the request tables proportional to in-flight
    /// work instead of to the number of frames ever submitted.
    pub fn forget(&mut self, request: u64) {
        if let Some(generation) = self.generations.get_mut(&self.current) {
            generation.submits.remove(&request);
            generation.releases.remove(&request);
        }
    }

    pub fn forget_reusable(&mut self, buffer_id: u64) {
        if let Some(generation) = self.generations.get_mut(&self.current) {
            generation.reusable.remove(&buffer_id);
        }
    }

    pub fn settlement(&self, generation: u64, request: u64) -> Option<&Settlement> {
        self.generations
            .get(&generation)
            .and_then(|generation| generation.submits.get(&request))
    }

    pub fn release(&self, generation: u64, request: u64) -> Option<&Release> {
        self.generations
            .get(&generation)
            .and_then(|generation| generation.releases.get(&request))
    }

    pub fn take_release(&mut self, request: u64) -> Option<Release> {
        self.generations
            .get_mut(&self.current)
            .and_then(|generation| generation.releases.remove(&request))
    }

    /// Whether the buffer may be rewritten. A buffer of another generation is
    /// never reported by this query, even if the numeric id repeats.
    pub fn is_reusable(&self, generation: u64, buffer_id: u64) -> bool {
        self.generations
            .get(&generation)
            .is_some_and(|generation| generation.reusable.contains(&buffer_id))
    }

    pub fn unsettled(&self, generation: u64) -> Vec<u64> {
        self.generations
            .get(&generation)
            .map(|generation| {
                generation
                    .submits
                    .values()
                    .filter(|settlement| !settlement.completed)
                    .map(|settlement| settlement.request)
                    .chain(
                        generation
                            .releases
                            .values()
                            .filter(|release| !release.completed)
                            .map(|release| release.request),
                    )
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Number of requests still kept. Used to verify the bounded state.
    pub fn tracked(&self) -> usize {
        self.generations
            .get(&self.current)
            .map(|generation| generation.submits.len() + generation.releases.len())
            .unwrap_or(0)
    }

    pub fn untracked(&self, generation: u64) -> u64 {
        self.generations
            .get(&generation)
            .map(|generation| generation.untracked)
            .unwrap_or(0)
    }

    pub fn duplicates(&self, generation: u64) -> u64 {
        self.generations
            .get(&generation)
            .map(|generation| generation.duplicates)
            .unwrap_or(0)
    }

    /// Apply one delivered event from the named connection generation.
    pub fn observe(&mut self, generation_id: u64, event: &Event) -> Result<Observed, ReceiptError> {
        let generation = self
            .generations
            .get_mut(&generation_id)
            .ok_or(ReceiptError::UnknownGeneration(generation_id))?;

        if event.event_id != 0 {
            // Event ids strictly increase per connection. Anything at or below
            // the last delivered id is a repeat, not a new transition; keeping
            // only the high-water mark makes duplicate detection bounded.
            if event.event_id <= generation.last_event_id {
                generation.duplicates += 1;
                return Ok(Observed::Duplicate);
            }
            generation.last_event_id = event.event_id;
        }
        if event.request_id == 0 {
            return Ok(Observed::Connection);
        }
        if generation.submits.contains_key(&event.request_id) {
            let settlement = generation
                .submits
                .get_mut(&event.request_id)
                .expect("checked above");
            let observed = observe_submit(settlement, &event.kind)?;
            let settlement = generation
                .submits
                .get(&event.request_id)
                .expect("checked above")
                .clone();
            if settlement.quarantined {
                generation.reusable.remove(&settlement.ids.buffer_id);
            } else if settlement.reusable() {
                generation.reusable.insert(settlement.ids.buffer_id);
            }
            return Ok(observed);
        }
        if generation.releases.contains_key(&event.request_id) {
            let release = generation
                .releases
                .get_mut(&event.request_id)
                .expect("checked above");
            return observe_release(release, &event.kind);
        }
        generation.untracked += 1;
        Ok(Observed::Untracked)
    }
}

fn observe_submit(settlement: &mut Settlement, kind: &EventKind) -> Result<Observed, ReceiptError> {
    let request = settlement.request;
    if settlement.completed {
        return Err(ReceiptError::EventAfterCompletion { request });
    }
    match kind {
        EventKind::Accepted {
            frame_id,
            snapshot_id,
            request_complete,
        } => {
            if *request_complete {
                return Err(ReceiptError::AcceptedCompleted { request });
            }
            if settlement.accepted || settlement.terminal.is_some() {
                return Err(ReceiptError::AcceptedRepeated { request });
            }
            if *frame_id != settlement.ids.frame_id {
                return Err(ReceiptError::IdentifierMismatch {
                    request,
                    field: "frame_id",
                });
            }
            settlement.accepted = true;
            settlement.snapshot_id = Some(*snapshot_id);
            Ok(Observed::Applied)
        }
        EventKind::Presented {
            frame_id,
            snapshot_id,
            output_id,
            output_generation,
            output_frame_id,
            request_complete,
            ..
        } => {
            let snapshot = require_accepted(settlement, request)?;
            if (*frame_id, *snapshot_id) != (settlement.ids.frame_id, snapshot)
                || (*output_id, *output_generation)
                    != (settlement.ids.output_id, settlement.ids.output_generation)
            {
                return Err(ReceiptError::IdentifierMismatch {
                    request,
                    field: "identifier",
                });
            }
            set_terminal(
                settlement,
                request,
                Terminal::Presented {
                    output_frame_id: *output_frame_id,
                },
                *request_complete,
            )
        }
        EventKind::Discarded {
            frame_id,
            snapshot_id,
            reason,
            request_complete,
        } => {
            let snapshot = require_accepted(settlement, request)?;
            if (*frame_id, *snapshot_id) != (settlement.ids.frame_id, snapshot) {
                return Err(ReceiptError::IdentifierMismatch {
                    request,
                    field: "identifier",
                });
            }
            set_terminal(
                settlement,
                request,
                Terminal::Discarded { reason: *reason },
                *request_complete,
            )
        }
        EventKind::BufferReusable {
            frame_id,
            snapshot_id,
            buffer_id,
            buffer_generation,
            ticket_id,
            reason,
            request_complete,
        } => {
            if !settlement.terminal_reached() {
                return Err(ReceiptError::TicketBeforeTerminal {
                    request,
                    ticket_id: *ticket_id,
                });
            }
            if (*frame_id, *snapshot_id, *buffer_id, *buffer_generation)
                != (
                    settlement.ids.frame_id,
                    settlement.snapshot_id.unwrap_or(u64::MAX),
                    settlement.ids.buffer_id,
                    settlement.ids.buffer_generation,
                )
            {
                return Err(ReceiptError::IdentifierMismatch {
                    request,
                    field: "identifier",
                });
            }
            if !settlement.tickets.insert(*ticket_id) {
                return Err(ReceiptError::TicketRepeated {
                    request,
                    ticket_id: *ticket_id,
                });
            }
            if *reason == ReuseReason::Quarantined {
                settlement.quarantined = true;
            }
            if *request_complete {
                settlement.completed = true;
            }
            Ok(Observed::Applied)
        }
        EventKind::Error {
            reason,
            request_complete,
            ..
        } => {
            if settlement.terminal.is_some() {
                return Err(ReceiptError::TerminalRepeated { request });
            }
            settlement.terminal = Some(Terminal::Rejected { reason: *reason });
            if *request_complete {
                settlement.completed = true;
            }
            Ok(Observed::Applied)
        }
        _ => Ok(Observed::Untracked),
    }
}

fn observe_release(release: &mut Release, kind: &EventKind) -> Result<Observed, ReceiptError> {
    let request = release.request;
    if release.completed {
        return Err(ReceiptError::EventAfterCompletion { request });
    }
    match kind {
        EventKind::BufferRetired {
            buffer_id,
            buffer_generation,
            request_complete,
        }
        | EventKind::BufferDestroyed {
            buffer_id,
            buffer_generation,
            request_complete,
        } => {
            if (*buffer_id, *buffer_generation) != (release.buffer_id, release.buffer_generation) {
                return Err(ReceiptError::IdentifierMismatch {
                    request,
                    field: "buffer_id",
                });
            }
            if matches!(kind, EventKind::BufferDestroyed { .. }) {
                release.destroyed = true;
            } else {
                release.retired = true;
            }
            if *request_complete {
                release.completed = true;
            }
            Ok(Observed::Applied)
        }
        EventKind::Error {
            reason,
            request_complete,
            ..
        } => {
            release.retryable = matches!(reason, seatloom_protocol::Reason::Backpressure);
            if *request_complete {
                release.completed = true;
            }
            Ok(Observed::Applied)
        }
        _ => Err(ReceiptError::ReleaseGotSubmitReceipt { request }),
    }
}

fn require_accepted(settlement: &Settlement, request: u64) -> Result<u64, ReceiptError> {
    if !settlement.accepted {
        return Err(ReceiptError::TerminalBeforeAccepted { request });
    }
    settlement
        .snapshot_id
        .ok_or(ReceiptError::TerminalBeforeAccepted { request })
}

fn set_terminal(
    settlement: &mut Settlement,
    request: u64,
    terminal: Terminal,
    request_complete: bool,
) -> Result<Observed, ReceiptError> {
    if settlement.terminal.is_some() {
        return Err(ReceiptError::TerminalRepeated { request });
    }
    settlement.terminal = Some(terminal);
    if request_complete {
        settlement.completed = true;
    }
    Ok(Observed::Applied)
}

#[cfg(test)]
#[path = "ledger_tests.rs"]
mod tests;
