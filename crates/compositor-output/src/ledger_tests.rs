use super::*;
use seatloom_sdk::EventKind;

const GENERATION: u64 = 5;

fn ids() -> SubmitIds {
    SubmitIds {
        frame_id: 1,
        output_id: 2,
        output_generation: 3,
        buffer_id: 11,
        buffer_generation: 4,
    }
}

fn new_ledger() -> ReceiptLedger {
    let mut ledger = ReceiptLedger::new(GENERATION);
    ledger.track(7, ids());
    ledger
}

fn event(event_id: u64, request_id: u64, kind: EventKind) -> Event {
    Event {
        event_id,
        request_id,
        kind,
    }
}

fn accepted(frame_id: u64, snapshot_id: u64, complete: bool) -> EventKind {
    EventKind::Accepted {
        frame_id,
        snapshot_id,
        request_complete: complete,
    }
}

fn presented(frame_id: u64, snapshot_id: u64, complete: bool) -> EventKind {
    EventKind::Presented {
        frame_id,
        snapshot_id,
        output_id: 2,
        output_generation: 3,
        output_frame_id: 9,
        monotonic_time_ns: 1,
        request_complete: complete,
    }
}

fn reusable(ticket_id: u64, buffer_id: u64, reason: ReuseReason, complete: bool) -> EventKind {
    EventKind::BufferReusable {
        frame_id: 1,
        snapshot_id: 100,
        buffer_id,
        buffer_generation: 4,
        ticket_id,
        reason,
        request_complete: complete,
    }
}

#[test]
fn a_frame_settles_only_after_its_last_reader_ticket() {
    let mut ledger = new_ledger();
    ledger
        .observe(GENERATION, &event(1, 7, accepted(1, 100, false)))
        .expect("accepted");
    assert!(!ledger.settlement(GENERATION, 7).expect("tracked").completed);
    ledger
        .observe(GENERATION, &event(2, 7, presented(1, 100, false)))
        .expect("presented");
    assert!(!ledger.is_reusable(GENERATION, 11));
    ledger
        .observe(
            GENERATION,
            &event(
                3,
                7,
                reusable(1, 11, ReuseReason::AllReadersReleased, false),
            ),
        )
        .expect("first ticket");
    assert!(!ledger.settlement(GENERATION, 7).expect("tracked").completed);
    assert!(!ledger.is_reusable(GENERATION, 11));
    ledger
        .observe(
            GENERATION,
            &event(4, 7, reusable(2, 11, ReuseReason::AllReadersReleased, true)),
        )
        .expect("last ticket");
    assert!(ledger.settlement(GENERATION, 7).expect("tracked").completed);
    assert!(ledger
        .settlement(GENERATION, 7)
        .expect("tracked")
        .reusable());
    assert!(ledger.is_reusable(GENERATION, 11));
    assert!(ledger.unsettled(GENERATION).is_empty());
}

#[test]
fn a_new_submission_clears_the_previous_reuse_result() {
    let mut ledger = new_ledger();
    ledger
        .observe(GENERATION, &event(1, 7, accepted(1, 100, false)))
        .expect("accepted");
    ledger
        .observe(GENERATION, &event(2, 7, presented(1, 100, false)))
        .expect("presented");
    ledger
        .observe(
            GENERATION,
            &event(3, 7, reusable(1, 11, ReuseReason::AllReadersReleased, true)),
        )
        .expect("ticket");
    assert!(ledger.is_reusable(GENERATION, 11));
    ledger.forget(7);

    // The same buffer is submitted again in a fresh request.
    ledger.track(8, ids());
    assert!(
        !ledger.is_reusable(GENERATION, 11),
        "reuse belongs to one submission, not to the buffer id"
    );
    ledger
        .observe(GENERATION, &event(4, 8, accepted(1, 100, false)))
        .expect("accepted");
    assert!(!ledger.is_reusable(GENERATION, 11));
    ledger
        .observe(GENERATION, &event(5, 8, presented(1, 100, false)))
        .expect("presented");
    assert!(!ledger.is_reusable(GENERATION, 11));
    ledger
        .observe(
            GENERATION,
            &event(6, 8, reusable(1, 11, ReuseReason::AllReadersReleased, true)),
        )
        .expect("ticket");
    assert!(ledger.is_reusable(GENERATION, 11));
}

#[test]
fn accepted_alone_never_completes_or_releases_a_request() {
    let mut ledger = new_ledger();
    ledger
        .observe(GENERATION, &event(1, 7, accepted(1, 100, false)))
        .expect("accepted");
    assert!(!ledger.settlement(GENERATION, 7).expect("tracked").completed);
    assert!(!ledger.is_reusable(GENERATION, 11));
    assert_eq!(ledger.unsettled(GENERATION), vec![7]);
}

#[test]
fn accepted_with_request_complete_is_a_protocol_violation() {
    let mut ledger = new_ledger();
    assert_eq!(
        ledger.observe(GENERATION, &event(1, 7, accepted(1, 100, true))),
        Err(ReceiptError::AcceptedCompleted { request: 7 })
    );
}

#[test]
fn a_ticket_before_the_frame_terminal_is_rejected() {
    let mut ledger = new_ledger();
    ledger
        .observe(GENERATION, &event(1, 7, accepted(1, 100, false)))
        .expect("accepted");
    assert_eq!(
        ledger.observe(
            GENERATION,
            &event(2, 7, reusable(1, 11, ReuseReason::AllReadersReleased, true))
        ),
        Err(ReceiptError::TicketBeforeTerminal {
            request: 7,
            ticket_id: 1
        })
    );
    assert!(!ledger.is_reusable(GENERATION, 11));
}

#[test]
fn a_terminal_receipt_without_accepted_is_rejected() {
    let mut ledger = new_ledger();
    assert_eq!(
        ledger.observe(GENERATION, &event(1, 7, presented(1, 100, true))),
        Err(ReceiptError::TerminalBeforeAccepted { request: 7 })
    );
}

#[test]
fn repeated_receipts_or_mismatched_identifiers_are_rejected() {
    let mut ledger = new_ledger();
    ledger
        .observe(GENERATION, &event(1, 7, accepted(1, 100, false)))
        .expect("accepted");
    assert_eq!(
        ledger.observe(GENERATION, &event(2, 7, accepted(1, 100, false))),
        Err(ReceiptError::AcceptedRepeated { request: 7 })
    );
    ledger
        .observe(GENERATION, &event(3, 7, presented(1, 100, false)))
        .expect("presented");
    assert_eq!(
        ledger.observe(GENERATION, &event(4, 7, presented(1, 100, true))),
        Err(ReceiptError::TerminalRepeated { request: 7 })
    );
    ledger
        .observe(
            GENERATION,
            &event(
                5,
                7,
                reusable(1, 11, ReuseReason::AllReadersReleased, false),
            ),
        )
        .expect("ticket");
    assert_eq!(
        ledger.observe(
            GENERATION,
            &event(6, 7, reusable(1, 11, ReuseReason::AllReadersReleased, true))
        ),
        Err(ReceiptError::TicketRepeated {
            request: 7,
            ticket_id: 1
        })
    );
    assert_eq!(
        ledger.observe(
            GENERATION,
            &event(7, 7, reusable(2, 99, ReuseReason::AllReadersReleased, true))
        ),
        Err(ReceiptError::IdentifierMismatch {
            request: 7,
            field: "identifier"
        })
    );
}

#[test]
fn a_quarantined_ticket_never_makes_storage_reusable() {
    let mut ledger = new_ledger();
    ledger
        .observe(GENERATION, &event(1, 7, accepted(1, 100, false)))
        .expect("accepted");
    ledger
        .observe(GENERATION, &event(2, 7, presented(1, 100, false)))
        .expect("presented");
    ledger
        .observe(
            GENERATION,
            &event(3, 7, reusable(1, 11, ReuseReason::Quarantined, true)),
        )
        .expect("quarantined ticket");
    let settlement = ledger.settlement(GENERATION, 7).expect("tracked");
    assert!(settlement.completed);
    assert!(settlement.quarantined);
    assert!(!settlement.reusable());
    assert!(!ledger.is_reusable(GENERATION, 11));
}

#[test]
fn a_rejected_submit_is_provably_unconsumed_only_before_acceptance() {
    let mut ledger = new_ledger();
    ledger
        .observe(
            GENERATION,
            &event(
                1,
                7,
                EventKind::Error {
                    reason: Reason::Backpressure,
                    detail: None,
                    request_complete: true,
                },
            ),
        )
        .expect("rejected");
    let settlement = ledger.settlement(GENERATION, 7).expect("tracked");
    assert!(settlement.completed);
    assert!(settlement.rejected_without_read());
    assert!(!settlement.reusable());
    assert!(!ledger.is_reusable(GENERATION, 11));
}

#[test]
fn an_error_after_acceptance_is_not_proof_of_an_unread_buffer() {
    let mut ledger = new_ledger();
    ledger
        .observe(GENERATION, &event(1, 7, accepted(1, 100, false)))
        .expect("accepted");
    ledger
        .observe(
            GENERATION,
            &event(
                2,
                7,
                EventKind::Error {
                    reason: Reason::DeviceLost,
                    detail: None,
                    request_complete: true,
                },
            ),
        )
        .expect("error");
    let settlement = ledger.settlement(GENERATION, 7).expect("tracked");
    assert!(settlement.completed);
    assert!(!settlement.rejected_without_read());
}

#[test]
fn a_discarded_frame_returns_storage_only_with_its_completing_receipt() {
    let mut ledger = new_ledger();
    ledger
        .observe(GENERATION, &event(1, 7, accepted(1, 100, false)))
        .expect("accepted");
    ledger
        .observe(
            GENERATION,
            &event(
                2,
                7,
                EventKind::Discarded {
                    frame_id: 1,
                    snapshot_id: 100,
                    reason: DiscardReason::Superseded,
                    request_complete: false,
                },
            ),
        )
        .expect("discarded");
    assert!(!ledger.settlement(GENERATION, 7).expect("tracked").completed);
    assert!(!ledger.is_reusable(GENERATION, 11));
    ledger
        .observe(
            GENERATION,
            &event(3, 7, reusable(1, 11, ReuseReason::AllReadersReleased, true)),
        )
        .expect("release");
    assert!(ledger.is_reusable(GENERATION, 11));
}

#[test]
fn a_repeated_or_backwards_event_id_is_ignored_once() {
    let mut ledger = new_ledger();
    ledger
        .observe(GENERATION, &event(1, 7, accepted(1, 100, false)))
        .expect("accepted");
    assert_eq!(
        ledger.observe(GENERATION, &event(1, 7, accepted(1, 100, false))),
        Ok(Observed::Duplicate)
    );
    assert_eq!(
        ledger.observe(GENERATION, &event(1, 7, presented(1, 100, true))),
        Ok(Observed::Duplicate),
        "an id at or below the high-water mark is a repeat"
    );
    assert_eq!(ledger.duplicates(GENERATION), 2);
    assert_eq!(
        ledger
            .settlement(GENERATION, 7)
            .expect("tracked")
            .tickets
            .len(),
        0
    );
}

#[test]
fn a_receipt_from_an_earlier_generation_only_settles_its_own_tickets() {
    let mut ledger = ReceiptLedger::new(1);
    ledger.track(7, ids());
    ledger
        .observe(1, &event(1, 7, accepted(1, 100, false)))
        .expect("old accepted");
    ledger.advance(2);
    ledger.track(7, ids());
    ledger
        .observe(2, &event(99, 7, accepted(1, 100, false)))
        .expect("new accepted");
    ledger
        .observe(2, &event(100, 7, presented(1, 100, false)))
        .expect("new presented");

    ledger
        .observe(1, &event(2, 7, presented(1, 100, false)))
        .expect("old presented");
    ledger
        .observe(
            1,
            &event(3, 7, reusable(1, 11, ReuseReason::AllReadersReleased, true)),
        )
        .expect("old reusable");
    assert!(ledger.settlement(1, 7).expect("old").completed);
    assert!(ledger.is_reusable(1, 11));
    assert!(
        !ledger.settlement(2, 7).expect("new").completed,
        "an old receipt must not complete the new generation's request"
    );
    assert!(
        !ledger.is_reusable(2, 11),
        "an old receipt must not release the new generation's buffer"
    );
}

#[test]
fn a_release_completes_on_destroyed_and_is_removed_from_the_ledger() {
    let mut ledger = ReceiptLedger::new(GENERATION);
    ledger.track_release(21, 11, 4);
    assert_eq!(ledger.tracked(), 1);
    ledger
        .observe(
            GENERATION,
            &event(
                1,
                21,
                EventKind::BufferRetired {
                    buffer_id: 11,
                    buffer_generation: 4,
                    request_complete: false,
                },
            ),
        )
        .expect("retired");
    assert!(!ledger.release(GENERATION, 21).expect("release").completed);
    ledger
        .observe(
            GENERATION,
            &event(
                2,
                21,
                EventKind::BufferDestroyed {
                    buffer_id: 11,
                    buffer_generation: 4,
                    request_complete: true,
                },
            ),
        )
        .expect("destroyed");
    let release = ledger.take_release(21).expect("release");
    assert!(release.completed);
    assert!(release.destroyed);
    assert_eq!(ledger.tracked(), 0);
}

#[test]
fn an_event_for_an_untracked_request_changes_nothing() {
    let mut ledger = new_ledger();
    assert_eq!(
        ledger.observe(GENERATION, &event(1, 999, accepted(1, 100, true))),
        Ok(Observed::Untracked)
    );
    assert_eq!(ledger.untracked(GENERATION), 1);
    assert_eq!(
        ledger.observe(77, &event(1, 7, accepted(1, 100, false))),
        Err(ReceiptError::UnknownGeneration(77))
    );
}

#[test]
fn a_connection_notice_is_recorded_without_touching_requests() {
    let mut ledger = new_ledger();
    assert_eq!(
        ledger.observe(
            GENERATION,
            &event(
                1,
                0,
                EventKind::Revoked {
                    domain_id: 1,
                    authorization_generation: 2,
                    barrier_id: 3,
                    reason: Reason::Unavailable
                }
            )
        ),
        Ok(Observed::Connection)
    );
    assert_eq!(ledger.unsettled(GENERATION), vec![7]);
    assert!(!ledger.is_reusable(GENERATION, 11));
}
