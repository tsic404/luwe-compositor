//! Per-output frame candidates.
//!
//! An output carries at most one executing frame and one latest pending frame.
//! A third frame arriving while both slots are taken replaces the pending one,
//! whose storage is still unconsumed and returns to the caller; the executing
//! frame is never displaced. The pending frame is not submitted until the
//! executing slot is free, so the protocol sees at most one in-flight request
//! per output at a time.

use crate::frame::DomainFrame;

/// A frame waiting for the executing slot. It holds its storage but has not
/// been submitted, so replacing it consumes nothing from the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Queued {
    pub frame: DomainFrame,
    pub buffer_id: u64,
    pub buffer_generation: u32,
}

/// A frame that was submitted and is awaiting its terminal receipt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InFlight {
    pub request: u64,
    pub frame_id: u64,
    pub buffer_id: u64,
    pub buffer_generation: u32,
}

/// What the queue decided about an offered frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Offer {
    /// Submit it now: the executing slot is free.
    Submit(Queued),
    /// Keep it as the single pending frame.
    Hold,
}

#[derive(Debug, Default)]
pub struct OutputQueue {
    in_flight: Option<InFlight>,
    pending: Option<Queued>,
}

impl OutputQueue {
    pub fn new() -> Self {
        OutputQueue::default()
    }

    pub fn in_flight(&self) -> Option<&InFlight> {
        self.in_flight.as_ref()
    }

    pub fn pending(&self) -> Option<&Queued> {
        self.pending.as_ref()
    }

    pub fn uses_buffer(&self, buffer_id: u64) -> bool {
        self.in_flight
            .as_ref()
            .is_some_and(|frame| frame.buffer_id == buffer_id)
            || self
                .pending
                .as_ref()
                .is_some_and(|frame| frame.buffer_id == buffer_id)
    }

    /// Offer the newest frame. The caller submits when `Submit` is returned and
    /// records the frame with [`OutputQueue::on_submitted`].
    pub fn offer(&mut self, frame: Queued) -> Offer {
        if self.in_flight.is_none() {
            return Offer::Submit(frame);
        }
        self.pending = Some(frame);
        Offer::Hold
    }

    pub fn on_submitted(&mut self, frame: InFlight) {
        self.in_flight = Some(frame);
    }

    /// Free the executing slot if the terminal receipt belongs to it.
    pub fn on_terminal(&mut self, request: u64) -> bool {
        if self
            .in_flight
            .as_ref()
            .is_some_and(|frame| frame.request == request)
        {
            self.in_flight = None;
            true
        } else {
            false
        }
    }

    /// Take the pending frame once the executing slot is free.
    pub fn take_pending(&mut self) -> Option<Queued> {
        if self.in_flight.is_some() {
            return None;
        }
        self.pending.take()
    }

    /// Take the pending frame unconditionally, so a newer frame can replace it
    /// and reuse its still-unconsumed storage.
    pub fn take_pending_for_replace(&mut self) -> Option<Queued> {
        self.pending.take()
    }

    /// Whether this output is tracking the named request at all.
    pub fn tracks(&self, request: u64) -> bool {
        self.in_flight
            .as_ref()
            .is_some_and(|frame| frame.request == request)
    }
}

#[cfg(test)]
#[path = "queue_tests.rs"]
mod tests;
