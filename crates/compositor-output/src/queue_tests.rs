use super::*;
use crate::frame::DomainFrame;

fn frame(revision: u64) -> DomainFrame {
    DomainFrame {
        output_id: 1,
        output_generation: 1,
        capability_generation: 1,
        width: 8,
        height: 8,
        fourcc: 1,
        modifier: 0,
        stride: 32,
        color_space: "srgb".to_string(),
        transfer_function: "srgb".to_string(),
        transform: 0,
        content_revision: revision,
    }
}

fn queued(buffer_id: u64, revision: u64) -> Queued {
    Queued {
        frame: frame(revision),
        buffer_id,
        buffer_generation: 1,
    }
}

fn in_flight(request: u64, buffer_id: u64) -> InFlight {
    InFlight {
        request,
        frame_id: 1,
        buffer_id,
        buffer_generation: 1,
    }
}

#[test]
fn the_first_frame_is_submitted_and_the_second_is_held() {
    let mut queue = OutputQueue::new();
    assert!(matches!(queue.offer(queued(1, 0)), Offer::Submit(_)));
    queue.on_submitted(in_flight(10, 1));
    assert_eq!(queue.offer(queued(2, 1)), Offer::Hold);
    assert_eq!(queue.pending().expect("pending").buffer_id, 2);
    assert_eq!(queue.in_flight().expect("in flight").request, 10);
}

#[test]
fn a_newer_frame_replaces_the_pending_candidate_without_displacing_the_executing_one() {
    let mut queue = OutputQueue::new();
    queue.on_submitted(in_flight(10, 1));
    assert_eq!(queue.offer(queued(2, 1)), Offer::Hold);
    let displaced = queue.take_pending_for_replace().expect("pending");
    assert_eq!(displaced.buffer_id, 2);
    assert_eq!(queue.offer(queued(3, 2)), Offer::Hold);
    assert_eq!(queue.pending().expect("pending").buffer_id, 3);
    assert_eq!(
        queue.in_flight().expect("executing frame").request,
        10,
        "the executing frame is never displaced"
    );
}

#[test]
fn a_terminal_receipt_frees_the_slot_for_the_pending_frame() {
    let mut queue = OutputQueue::new();
    queue.on_submitted(in_flight(10, 1));
    assert_eq!(queue.offer(queued(2, 1)), Offer::Hold);
    assert!(!queue.on_terminal(11));
    assert!(queue.in_flight().is_some());
    assert!(queue.on_terminal(10));
    assert!(queue.in_flight().is_none());
    let pending = queue.take_pending().expect("pending");
    assert_eq!(pending.buffer_id, 2);
    assert!(queue.pending().is_none());
}

#[test]
fn pending_is_taken_only_once_the_executing_slot_is_free() {
    let mut queue = OutputQueue::new();
    queue.on_submitted(in_flight(10, 1));
    queue.offer(queued(2, 1));
    assert!(queue.take_pending().is_none());
    queue.on_terminal(10);
    assert!(queue.take_pending().is_some());
}

#[test]
fn the_queue_reports_the_storage_it_uses() {
    let mut queue = OutputQueue::new();
    queue.on_submitted(in_flight(10, 1));
    queue.offer(queued(2, 1));
    assert!(queue.uses_buffer(1));
    assert!(queue.uses_buffer(2));
    assert!(!queue.uses_buffer(3));
    assert!(queue.tracks(10));
    assert!(!queue.tracks(11));
}
