use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;

use super::*;
use compositor_core::{
    BufferInfo, FrameSources, Point, SessionModel, SourceImage, SourcePixels, SurfaceId,
};
use seatloom_protocol::{EffectRef, Format, OutputView, Rect, ReuseReason};
use seatloom_sdk::EventKind;

const WIDTH: u32 = 64;
const HEIGHT: u32 = 48;
const OUTPUT_ID: u64 = 2;
const OUTPUT_GENERATION: u32 = 3;
const BUFFER: BufferInfo = BufferInfo {
    width: 32,
    height: 24,
    stride: 128,
    format: 1,
};

fn view(output_id: u64, alias: &str) -> OutputView {
    OutputView {
        alias: alias.to_string(),
        output_id,
        output_generation: OUTPUT_GENERATION,
        width: WIDTH,
        height: HEIGHT,
        logical: Rect {
            x: 0,
            y: 0,
            width: WIDTH as i32,
            height: HEIGHT as i32,
        },
        scale_num: 1,
        scale_den: 1,
        transform: 0,
        color_formats: vec!["rgb".to_string()],
        color_spaces: vec!["srgb".to_string()],
        transfer_functions: vec!["srgb".to_string()],
        refresh_min_mhz: 0,
        refresh_max_mhz: 0,
        layout_generation: 1,
        effects: Vec::<EffectRef>::new(),
    }
}

fn caps(output_id: u64, capability_generation: u32, mode: &str) -> Capabilities {
    Capabilities {
        output_id,
        output_generation: OUTPUT_GENERATION,
        capability_generation,
        formats: vec![Format {
            fourcc: crate::frame::FOURCC_XRGB8888,
            modifier: 0,
        }],
        sync_types: vec![1],
        modes: vec![mode.to_string()],
        budget: 0,
        effects: Vec::new(),
        capabilities: vec!["buffer.v1".to_string()],
        negotiated_generation: 1,
    }
}

struct FakeProducer {
    views: RefCell<Vec<OutputView>>,
    capabilities: RefCell<Vec<Capabilities>>,
    next_buffer: Cell<u64>,
    next_request: Cell<u64>,
    registrations: Cell<usize>,
    submissions: RefCell<Vec<SubmitBuffer>>,
    submission_requests: RefCell<Vec<u64>>,
    releases: RefCell<Vec<u64>>,
    release_targets: RefCell<Vec<BufferHandle>>,
    outputs_calls: Cell<usize>,
    fail_next_submit: RefCell<Option<SdkError>>,
    fail_next_release: RefCell<Option<SdkError>>,
    fail_outputs: Cell<bool>,
}

impl FakeProducer {
    fn new() -> Self {
        FakeProducer::with_views(vec![view(OUTPUT_ID, "primary")])
    }

    fn with_views(views: Vec<OutputView>) -> Self {
        let capabilities = views
            .iter()
            .map(|view| caps(view.output_id, 4, "buffer"))
            .collect();
        FakeProducer {
            views: RefCell::new(views),
            capabilities: RefCell::new(capabilities),
            next_buffer: Cell::new(1),
            next_request: Cell::new(1),
            registrations: Cell::new(0),
            submissions: RefCell::new(Vec::new()),
            submission_requests: RefCell::new(Vec::new()),
            releases: RefCell::new(Vec::new()),
            release_targets: RefCell::new(Vec::new()),
            outputs_calls: Cell::new(0),
            fail_next_submit: RefCell::new(None),
            fail_next_release: RefCell::new(None),
            fail_outputs: Cell::new(false),
        }
    }

    fn submissions(&self) -> Vec<SubmitBuffer> {
        self.submissions.borrow().clone()
    }

    fn registrations(&self) -> usize {
        self.registrations.get()
    }

    fn releases(&self) -> Vec<u64> {
        self.releases.borrow().clone()
    }

    fn release_targets(&self) -> Vec<BufferHandle> {
        self.release_targets.borrow().clone()
    }

    fn submission_requests(&self) -> Vec<u64> {
        self.submission_requests.borrow().clone()
    }

    /// A real re-discovery reads a new snapshot generation for every output.
    fn bump_generations(&self) {
        let generations: Vec<u32> = {
            let mut views = self.views.borrow_mut();
            for view in views.iter_mut() {
                view.output_generation += 1;
            }
            views.iter().map(|view| view.output_generation).collect()
        };
        for (capabilities, generation) in self.capabilities.borrow_mut().iter_mut().zip(generations)
        {
            capabilities.output_generation = generation;
        }
    }

    fn outputs_calls(&self) -> usize {
        self.outputs_calls.get()
    }

    /// Replace the authorized outputs seen by the next discovery.
    fn set_views(&self, views: Vec<OutputView>) {
        let capabilities = views
            .iter()
            .map(|view| caps(view.output_id, 4, "buffer"))
            .collect();
        *self.views.borrow_mut() = views;
        *self.capabilities.borrow_mut() = capabilities;
    }
}

impl Producer for FakeProducer {
    fn outputs(&self) -> Result<Outputs, SdkError> {
        self.outputs_calls.set(self.outputs_calls.get() + 1);
        if self.fail_outputs.get() {
            return Err(SdkError::Disconnected);
        }
        Ok(Outputs {
            output_revision: 1,
            outputs: self.views.borrow().clone(),
        })
    }

    fn capabilities(
        &self,
        output_id: u64,
        output_generation: u32,
    ) -> Result<Capabilities, SdkError> {
        self.capabilities
            .borrow()
            .iter()
            .find(|capabilities| {
                capabilities.output_id == output_id
                    && capabilities.output_generation == output_generation
            })
            .cloned()
            .ok_or(SdkError::Unavailable)
    }

    fn register(
        &self,
        _descriptor: &BufferDescriptor,
        _fds: &[BorrowedFd<'_>],
    ) -> Result<BufferHandle, SdkError> {
        let id = self.next_buffer.get();
        self.next_buffer.set(id + 1);
        self.registrations.set(self.registrations.get() + 1);
        Ok(BufferHandle { id, generation: 1 })
    }

    fn submit(
        &self,
        submission: SubmitBuffer,
        _acquire_fence: BorrowedFd<'_>,
    ) -> Result<u64, SdkError> {
        if let Some(error) = self.fail_next_submit.borrow_mut().take() {
            return Err(error);
        }
        self.submissions.borrow_mut().push(submission);
        let request = self.next_request.get();
        self.next_request.set(request + 1);
        self.submission_requests.borrow_mut().push(request);
        Ok(request)
    }

    fn release(&self, buffer: &BufferHandle) -> Result<u64, SdkError> {
        if let Some(error) = self.fail_next_release.borrow_mut().take() {
            return Err(error);
        }
        let request = self.next_request.get();
        self.next_request.set(request + 1);
        self.releases.borrow_mut().push(request);
        self.release_targets.borrow_mut().push(BufferHandle {
            id: buffer.id,
            generation: buffer.generation,
        });
        Ok(request)
    }
}

#[derive(Default)]
struct TestSources {
    images: BTreeMap<SurfaceId, SourceImage>,
}

impl TestSources {
    fn from_model(model: &SessionModel) -> Self {
        let mut sources = TestSources::default();
        for surface in model.surfaces() {
            let Some(buffer) = surface.buffer else {
                continue;
            };
            let stride = buffer.width * 4;
            let mut pixels = vec![0u8; (stride * buffer.height) as usize];
            for y in 0..buffer.height {
                for x in 0..buffer.width {
                    let offset = (y * stride + x * 4) as usize;
                    let colour = 0xff00_0000u32 | (y << 8) | x;
                    pixels[offset..offset + 4].copy_from_slice(&colour.to_le_bytes());
                }
            }
            sources.images.insert(
                surface.id,
                SourceImage {
                    revision: surface.revision,
                    width: buffer.width,
                    height: buffer.height,
                    stride,
                    format: 1,
                    pixels: pixels.into(),
                },
            );
        }
        sources
    }
}

impl FrameSources for TestSources {
    fn source(&self, surface: SurfaceId, revision: u64) -> Option<SourcePixels<'_>> {
        let image = self.images.get(&surface)?;
        if image.revision != revision {
            return None;
        }
        Some(SourcePixels {
            width: image.width,
            height: image.height,
            stride: image.stride,
            format: image.format,
            valid: compositor_core::Rect::new(0, 0, image.width as i32, image.height as i32),
            bytes: &image.pixels,
        })
    }
}

fn model_with_window(point: Point) -> (SessionModel, SurfaceId, compositor_core::ClientId) {
    let mut model = SessionModel::new(1);
    let client = model.begin_client(7, 1000);
    let surface = model.create_surface(client).expect("surface");
    let window = model
        .create_window(surface, None, Some("app".to_string()))
        .expect("window");
    model.ack_window_configure(window).expect("configure");
    model.attach_buffer(surface, Some(BUFFER)).expect("buffer");
    model.commit_surface(surface).expect("commit");
    model.place_window(window, point).expect("place");
    (model, surface, client)
}

fn target(producer: &FakeProducer, index: usize) -> OutputTarget {
    let view = producer.views.borrow()[index].clone();
    let capabilities = producer.capabilities.borrow()[index].clone();
    OutputTarget::select(&view, &capabilities, &["buffer.v1".to_string()]).expect("target")
}

fn event(event_id: u64, request: u64, kind: EventKind) -> seatloom_sdk::Event {
    seatloom_sdk::Event {
        event_id,
        request_id: request,
        kind,
    }
}

fn accepted(request: u64, frame_id: u64, snapshot_id: u64, event_id: u64) -> seatloom_sdk::Event {
    event(
        event_id,
        request,
        EventKind::Accepted {
            frame_id,
            snapshot_id,
            request_complete: false,
        },
    )
}

fn presented(
    request: u64,
    frame_id: u64,
    snapshot_id: u64,
    event_id: u64,
    complete: bool,
) -> seatloom_sdk::Event {
    presented_on(
        request,
        frame_id,
        snapshot_id,
        OUTPUT_GENERATION,
        event_id,
        complete,
    )
}

fn presented_on(
    request: u64,
    frame_id: u64,
    snapshot_id: u64,
    output_generation: u32,
    event_id: u64,
    complete: bool,
) -> seatloom_sdk::Event {
    presented_at(
        OUTPUT_ID,
        output_generation,
        request,
        frame_id,
        snapshot_id,
        event_id,
        complete,
    )
}

fn presented_at(
    output_id: u64,
    output_generation: u32,
    request: u64,
    frame_id: u64,
    snapshot_id: u64,
    event_id: u64,
    complete: bool,
) -> seatloom_sdk::Event {
    event(
        event_id,
        request,
        EventKind::Presented {
            frame_id,
            snapshot_id,
            output_id,
            output_generation,
            output_frame_id: 11,
            monotonic_time_ns: 1,
            request_complete: complete,
        },
    )
}

fn reusable(
    request: u64,
    frame_id: u64,
    snapshot_id: u64,
    buffer_id: u64,
    ticket_id: u64,
    event_id: u64,
    complete: bool,
) -> seatloom_sdk::Event {
    event(
        event_id,
        request,
        EventKind::BufferReusable {
            frame_id,
            snapshot_id,
            buffer_id,
            buffer_generation: 1,
            ticket_id,
            reason: ReuseReason::AllReadersReleased,
            request_complete: complete,
        },
    )
}

fn request_error(
    request: u64,
    event_id: u64,
    reason: seatloom_protocol::Reason,
) -> seatloom_sdk::Event {
    event(
        event_id,
        request,
        EventKind::Error {
            reason,
            detail: None,
            request_complete: true,
        },
    )
}

fn release_destroyed(request: u64, buffer_id: u64, event_id: u64) -> seatloom_sdk::Event {
    event(
        event_id,
        request,
        EventKind::BufferDestroyed {
            buffer_id,
            buffer_generation: 1,
            request_complete: true,
        },
    )
}

fn discarded(
    request: u64,
    frame_id: u64,
    snapshot_id: u64,
    event_id: u64,
    complete: bool,
) -> seatloom_sdk::Event {
    event(
        event_id,
        request,
        EventKind::Discarded {
            frame_id,
            snapshot_id,
            reason: seatloom_protocol::DiscardReason::Superseded,
            request_complete: complete,
        },
    )
}

fn settle_frame(
    state: &mut OutputState,
    producer: &FakeProducer,
    ids: &FrameIds,
    request: u64,
    snapshot_id: u64,
    event_base: u64,
) {
    let in_flight = state.queue().in_flight().cloned().expect("in flight");
    state
        .observe(
            producer,
            &accepted(request, in_flight.frame_id, snapshot_id, event_base),
            ids,
        )
        .expect("accepted");
    state
        .observe(
            producer,
            &presented(
                request,
                in_flight.frame_id,
                snapshot_id,
                event_base + 1,
                false,
            ),
            ids,
        )
        .expect("terminal");
    state
        .observe(
            producer,
            &reusable(
                request,
                in_flight.frame_id,
                snapshot_id,
                in_flight.buffer_id,
                1,
                event_base + 2,
                true,
            ),
            ids,
        )
        .expect("reusable");
}

fn serve(state: &mut OutputState, producer: &FakeProducer, model: &SessionModel, ids: &FrameIds) {
    let sources = TestSources::from_model(model);
    state
        .service(producer, model, &sources, model.commit_count(), ids, true)
        .expect("service");
}

#[test]
fn storage_is_not_reusable_until_the_completing_receipt_and_each_submission_resets_it() {
    let producer = FakeProducer::new();
    let (mut model, surface, _) = model_with_window(Point::new(4, 4));
    let mut state = OutputState::new(1, target(&producer, 0));
    let ids = FrameIds::new();
    serve(&mut state, &producer, &model, &ids);
    assert_eq!(producer.submissions().len(), 1);
    let first = state.queue().in_flight().cloned().expect("in flight");
    let buffer_id = first.buffer_id;
    assert!(!state.buffer_available(buffer_id));

    state
        .observe(
            &producer,
            &accepted(first.request, first.frame_id, 100, 1),
            &ids,
        )
        .expect("accepted");
    assert!(!state.is_reusable(buffer_id));
    state
        .observe(
            &producer,
            &presented(first.request, first.frame_id, 100, 2, false),
            &ids,
        )
        .expect("terminal");
    assert!(
        state.queue().tracks(first.request),
        "a terminal receipt does not free the slot before the last ticket"
    );
    assert!(!state.is_reusable(buffer_id));
    assert!(!state.buffer_available(buffer_id));
    state
        .observe(
            &producer,
            &reusable(first.request, first.frame_id, 100, buffer_id, 1, 3, false),
            &ids,
        )
        .expect("first ticket");
    assert!(!state.is_reusable(buffer_id));
    state
        .observe(
            &producer,
            &reusable(first.request, first.frame_id, 100, buffer_id, 2, 4, true),
            &ids,
        )
        .expect("last ticket");
    assert!(state.is_reusable(buffer_id));
    assert_eq!(
        state.tracked_requests(),
        0,
        "a finished request is forgotten"
    );

    // The same storage is submitted again: reuse is not inherited.
    model.commit_surface(surface).expect("commit");
    serve(&mut state, &producer, &model, &ids);
    let second = state.queue().in_flight().cloned().expect("second frame");
    assert_eq!(second.buffer_id, buffer_id);
    assert_eq!(producer.registrations(), 1, "settled storage is reused");
    assert!(
        !state.is_reusable(buffer_id),
        "new submission revokes reuse"
    );
    assert!(!state.buffer_available(buffer_id));
    state
        .observe(
            &producer,
            &accepted(second.request, second.frame_id, 101, 5),
            &ids,
        )
        .expect("accepted");
    assert!(!state.is_reusable(buffer_id));
    state
        .observe(
            &producer,
            &presented(second.request, second.frame_id, 101, 6, false),
            &ids,
        )
        .expect("terminal");
    assert!(!state.is_reusable(buffer_id));
    state
        .observe(
            &producer,
            &reusable(second.request, second.frame_id, 101, buffer_id, 1, 7, false),
            &ids,
        )
        .expect("first ticket");
    assert!(!state.is_reusable(buffer_id));
    state
        .observe(
            &producer,
            &reusable(second.request, second.frame_id, 101, buffer_id, 2, 8, true),
            &ids,
        )
        .expect("last ticket");
    assert!(state.is_reusable(buffer_id));
}

#[test]
fn frame_numbers_increase_across_outputs_and_snapshots_of_one_connection() {
    let producer = FakeProducer::with_views(vec![view(2, "first"), view(4, "second")]);
    let (model, _, _) = model_with_window(Point::new(0, 0));
    let mut set = OutputSet::new(1);
    set.set_negotiated(vec!["buffer.v1".to_string()]);

    set.service(
        &producer,
        &model,
        &TestSources::from_model(&model),
        model.commit_count(),
    );
    assert_eq!(producer.submission_requests(), vec![1, 2]);
    assert_eq!(
        producer
            .submissions()
            .iter()
            .map(|s| s.frame_id)
            .collect::<Vec<_>>(),
        vec![1, 2]
    );

    // The first output's frame reaches a terminal receipt before re-discovery,
    // so the old ticket used later is a valid one, not a pre-terminal reject.
    let first_frame = set.states()[0]
        .queue()
        .in_flight()
        .cloned()
        .expect("first frame");
    let first_output = set.states()[0].target().output_id;
    let first_generation = set.states()[0].target().output_generation;
    set.observe(
        &producer,
        &accepted(first_frame.request, first_frame.frame_id, 100, 1),
    );
    set.observe(
        &producer,
        &presented_at(
            first_output,
            first_generation,
            first_frame.request,
            first_frame.frame_id,
            100,
            2,
            false,
        ),
    );

    // A re-discovery must continue the connection sequence, not restart it.
    set.invalidate();
    set.service(
        &producer,
        &model,
        &TestSources::from_model(&model),
        model.commit_count(),
    );
    assert_eq!(producer.submission_requests(), vec![1, 2, 3, 4]);
    assert_eq!(
        producer
            .submissions()
            .iter()
            .map(|s| s.frame_id)
            .collect::<Vec<_>>(),
        vec![1, 2, 3, 4],
        "frame numbers are strictly increasing across outputs and re-discovery"
    );

    // Each live output settles by its own output id, generation and buffer.
    let first_live = set.states()[0]
        .queue()
        .in_flight()
        .cloned()
        .expect("first live");
    let second_live = set.states()[1]
        .queue()
        .in_flight()
        .cloned()
        .expect("second live");
    assert_eq!(first_live.request, 3);
    assert_eq!(second_live.request, 4);
    let second_output = set.states()[1].target().output_id;
    let second_generation = set.states()[1].target().output_generation;

    set.observe(
        &producer,
        &accepted(first_live.request, first_live.frame_id, 200, 3),
    );
    set.observe(
        &producer,
        &presented_at(
            first_output,
            first_generation,
            first_live.request,
            first_live.frame_id,
            200,
            4,
            false,
        ),
    );
    assert!(
        set.states()[1].queue().tracks(second_live.request),
        "the second output's request is untouched by the first one's terminal"
    );
    assert!(!set.states()[0].is_reusable(first_live.buffer_id));
    assert!(!set.states()[1].buffer_available(second_live.buffer_id));

    // The valid old ticket completes the retired generation while both new
    // requests are still executing; it must not settle or release either.
    set.observe(
        &producer,
        &reusable(
            first_frame.request,
            first_frame.frame_id,
            100,
            first_frame.buffer_id,
            2,
            5,
            true,
        ),
    );
    assert!(set.retired()[0].is_reusable(first_frame.buffer_id));
    assert!(set.states()[0].queue().tracks(first_live.request));
    assert!(set.states()[1].queue().tracks(second_live.request));

    set.observe(
        &producer,
        &reusable(
            first_live.request,
            first_live.frame_id,
            200,
            first_live.buffer_id,
            1,
            6,
            true,
        ),
    );
    assert!(set.states()[0].is_reusable(first_live.buffer_id));
    assert!(
        !set.states()[1].buffer_available(second_live.buffer_id),
        "settling one output never returns the other output's storage"
    );

    // The second output goes through its own three steps. A completing ticket
    // with the other output's buffer identity is rejected, and the storage is
    // only returned by the matching ticket.
    set.observe(
        &producer,
        &accepted(second_live.request, second_live.frame_id, 200, 7),
    );
    set.observe(
        &producer,
        &presented_at(
            second_output,
            second_generation,
            second_live.request,
            second_live.frame_id,
            200,
            8,
            false,
        ),
    );
    assert!(!set.states()[1].is_reusable(second_live.buffer_id));
    set.observe(
        &producer,
        &reusable(
            second_live.request,
            second_live.frame_id,
            200,
            first_live.buffer_id,
            1,
            9,
            true,
        ),
    );
    assert!(
        !set.states()[1].is_reusable(second_live.buffer_id),
        "a ticket with another output's buffer identity cannot settle this storage"
    );
    assert!(
        set.states()[1]
            .diagnostics()
            .any(|diagnostic| diagnostic.code == "receipt_rejected"),
        "the mismatched ticket is recorded as a rejected receipt"
    );
    assert_eq!(producer.submissions().len(), 4);

    set.observe(
        &producer,
        &reusable(
            second_live.request,
            second_live.frame_id,
            200,
            second_live.buffer_id,
            2,
            10,
            true,
        ),
    );
    assert!(set.states()[1].is_reusable(second_live.buffer_id));
    assert!(set.states()[0].is_reusable(first_live.buffer_id));
}
#[test]
fn a_retired_snapshot_settles_old_tickets_without_submitting_its_pending_frame() {
    let producer = FakeProducer::new();
    let (mut model, surface, _) = model_with_window(Point::new(4, 4));
    let mut state = OutputState::new(1, target(&producer, 0));
    let ids = FrameIds::new();
    serve(&mut state, &producer, &model, &ids);
    let executing = state.queue().in_flight().cloned().expect("in flight");
    model.commit_surface(surface).expect("commit");
    serve(&mut state, &producer, &model, &ids);
    let pending = state.queue().pending().cloned().expect("pending candidate");
    assert!(state.queue().pending().is_some());

    state.retire();
    assert!(state.queue().pending().is_none());
    state
        .observe(
            &producer,
            &accepted(executing.request, executing.frame_id, 100, 1),
            &ids,
        )
        .expect("accepted");
    state
        .observe(
            &producer,
            &presented(executing.request, executing.frame_id, 100, 2, false),
            &ids,
        )
        .expect("terminal");
    assert_eq!(
        producer.submissions().len(),
        1,
        "a retired snapshot never submits its old pending candidate"
    );
    state
        .observe(
            &producer,
            &reusable(
                executing.request,
                executing.frame_id,
                100,
                executing.buffer_id,
                1,
                3,
                true,
            ),
            &ids,
        )
        .expect("last ticket");
    assert!(
        !state.buffer_available(executing.buffer_id),
        "a retired snapshot releases storage instead of reusing it"
    );
    assert_eq!(producer.releases().len(), 1, "settled storage is released");
    let release_request = producer.releases()[0];
    state
        .observe(
            &producer,
            &release_destroyed(release_request, executing.buffer_id, 4),
            &ids,
        )
        .expect("release completes");
    state.release_retired(&producer);
    assert_eq!(
        producer.releases().len(),
        2,
        "the unconsumed pending storage is released too"
    );
    let pending_release = producer.releases()[1];
    state
        .observe(
            &producer,
            &release_destroyed(pending_release, pending.buffer_id, 5),
            &ids,
        )
        .expect("pending release completes");
    assert!(state.drained(), "no ticket or registration remains");
}

#[test]
fn a_completed_rejection_before_acceptance_returns_both_storage_slots() {
    let producer = FakeProducer::new();
    let (mut model, surface, _) = model_with_window(Point::new(4, 4));
    let mut state = OutputState::new(1, target(&producer, 0));
    let ids = FrameIds::new();
    serve(&mut state, &producer, &model, &ids);
    let first = state.queue().in_flight().cloned().expect("in flight");
    model.commit_surface(surface).expect("commit");
    serve(&mut state, &producer, &model, &ids);
    let pending = state.queue().pending().cloned().expect("pending");

    state
        .observe(
            &producer,
            &request_error(first.request, 1, seatloom_protocol::Reason::Backpressure),
            &ids,
        )
        .expect("rejected frame settles");
    assert!(
        state.buffer_available(first.buffer_id),
        "a completed rejection before acceptance is provably unconsumed"
    );
    let second = state
        .queue()
        .in_flight()
        .cloned()
        .expect("pending promoted");
    assert_eq!(second.buffer_id, pending.buffer_id);

    state
        .observe(
            &producer,
            &request_error(second.request, 2, seatloom_protocol::Reason::Backpressure),
            &ids,
        )
        .expect("second rejection settles");
    assert!(state.buffer_available(second.buffer_id));
    assert_eq!(state.quarantined_buffers(), 0);

    model.commit_surface(surface).expect("commit");
    serve(&mut state, &producer, &model, &ids);
    assert_eq!(
        producer.submissions().len(),
        3,
        "a confirmed rejection never exhausts the storage slots"
    );
    assert!(!state
        .diagnostics()
        .any(|diagnostic| diagnostic.code == "buffer_backpressure"));
}

#[test]
fn an_unknown_submit_outcome_stays_quarantined_and_pressure_is_visible() {
    let producer = FakeProducer::new();
    let (mut model, surface, _) = model_with_window(Point::new(4, 4));
    let mut state = OutputState::new(1, target(&producer, 0));
    let ids = FrameIds::new();
    *producer.fail_next_submit.borrow_mut() = Some(SdkError::Timeout);
    assert!(matches!(
        state.service(
            &producer,
            &model,
            &TestSources::from_model(&model),
            model.commit_count(),
            &ids,
            true
        ),
        Err(OutputError::Producer(SdkError::Timeout))
    ));
    assert_eq!(state.buffer_count(), 1);
    assert!(
        !state.buffer_available(1),
        "uncertain outcome is quarantined"
    );

    model.commit_surface(surface).expect("commit");
    *producer.fail_next_submit.borrow_mut() = Some(SdkError::Timeout);
    assert!(state
        .service(
            &producer,
            &model,
            &TestSources::from_model(&model),
            model.commit_count(),
            &ids,
            true
        )
        .is_err());
    assert_eq!(state.buffer_count(), 2);

    model.commit_surface(surface).expect("commit");
    state
        .service(
            &producer,
            &model,
            &TestSources::from_model(&model),
            model.commit_count(),
            &ids,
            true,
        )
        .expect("backpressure is not an error path");
    assert_eq!(producer.submissions().len(), 0);
    assert!(state
        .diagnostics()
        .any(|diagnostic| diagnostic.code == "buffer_backpressure"));
}

#[test]
fn revocation_refuses_new_frames_while_unsettled_tickets_remain() {
    let producer = FakeProducer::new();
    let (mut model, surface, _) = model_with_window(Point::new(4, 4));
    let mut state = OutputState::new(1, target(&producer, 0));
    let ids = FrameIds::new();
    serve(&mut state, &producer, &model, &ids);
    let in_flight = state.queue().in_flight().cloned().expect("in flight");
    model.commit_surface(surface).expect("commit");
    serve(&mut state, &producer, &model, &ids);
    let pending = state.queue().pending().cloned().expect("pending");
    state.revoke();
    assert!(state.revoked());
    assert!(state.queue().pending().is_none());
    assert!(state.buffer_available(pending.buffer_id));
    model.commit_surface(surface).expect("commit");
    assert!(matches!(
        state.service(
            &producer,
            &model,
            &TestSources::from_model(&model),
            model.commit_count(),
            &ids,
            true
        ),
        Err(OutputError::Revoked)
    ));
    assert_eq!(producer.submissions().len(), 1);

    state
        .observe(
            &producer,
            &accepted(in_flight.request, in_flight.frame_id, 100, 1),
            &ids,
        )
        .expect("accepted");
    state
        .observe(
            &producer,
            &presented(in_flight.request, in_flight.frame_id, 100, 2, false),
            &ids,
        )
        .expect("terminal");
    state
        .observe(
            &producer,
            &reusable(
                in_flight.request,
                in_flight.frame_id,
                100,
                in_flight.buffer_id,
                1,
                3,
                true,
            ),
            &ids,
        )
        .expect("reusable");
    assert!(state.is_reusable(in_flight.buffer_id));
}

#[test]
fn a_frame_that_cannot_be_composed_is_refused_before_anything_is_registered() {
    let producer = FakeProducer::new();
    let (model, _, _) = model_with_window(Point::new(4, 4));
    let mut state = OutputState::new(1, target(&producer, 0));
    let ids = FrameIds::new();
    let empty = TestSources::default();
    assert!(matches!(
        state.service(&producer, &model, &empty, model.commit_count(), &ids, true),
        Err(OutputError::Raster(RasterError::MissingSource(_)))
    ));
    assert_eq!(producer.registrations(), 0);
    assert_eq!(producer.submissions().len(), 0);
    assert!(state
        .diagnostics()
        .any(|diagnostic| diagnostic.code == "frame_compose_rejected"));
}

#[test]
fn a_scaled_surface_is_refused_instead_of_submitting_a_wrong_image() {
    let producer = FakeProducer::new();
    let (mut model, surface, _) = model_with_window(Point::new(4, 4));
    let mut state = OutputState::new(1, target(&producer, 0));
    let ids = FrameIds::new();
    model.set_buffer_scale(surface, 2).expect("scale");
    model.commit_surface(surface).expect("commit");
    assert!(matches!(
        state.service(
            &producer,
            &model,
            &TestSources::from_model(&model),
            model.commit_count(),
            &ids,
            true
        ),
        Err(OutputError::Raster(RasterError::UnsupportedSurface(_)))
    ));
    assert_eq!(producer.submissions().len(), 0);
}

#[test]
fn known_source_pixels_map_into_the_submitted_storage() {
    let producer = FakeProducer::new();
    let (model, surface, _) = model_with_window(Point::new(4, 4));
    let mut state = OutputState::new(1, target(&producer, 0));
    let ids = FrameIds::new();
    let sources = TestSources::from_model(&model);
    state
        .service(
            &producer,
            &model,
            &sources,
            model.commit_count(),
            &ids,
            true,
        )
        .expect("submit");
    let submission = &producer.submissions()[0];
    assert_eq!(submission.damage.len(), 1);
    let buffer_id = submission.buffer_id;
    let len = (WIDTH * HEIGHT * 4) as usize;
    let pixels = state
        .read_buffer(buffer_id, len)
        .expect("read storage")
        .expect("registered storage");

    let pixel = |x: u32, y: u32| -> u32 {
        let offset = ((y * WIDTH + x) * 4) as usize;
        u32::from_le_bytes(pixels[offset..offset + 4].try_into().expect("pixel"))
    };
    // The source pattern is `0xff_y_xx`; window origin is (4, 4).
    assert_eq!(pixel(4, 4), 0xff00_0000);
    assert_eq!(pixel(5, 5), 0xff00_0101);
    assert_eq!(pixel(35, 27), 0xff00_171f, "window-local (31, 23)");
    assert_eq!(pixel(0, 0), crate::raster::BACKGROUND);
    assert_eq!(
        &pixels[..],
        &state
            .read_buffer(buffer_id, len)
            .expect("read again")
            .expect("storage"),
    );

    // The source image is the committed revision of the surface.
    let snapshot = model.surface(surface).expect("surface");
    assert!(sources.source(surface, snapshot.revision).is_some());
}

#[test]
fn an_output_without_the_buffer_tier_in_the_current_set_is_refused() {
    let producer = FakeProducer::new();
    let mut set = OutputSet::new(1);
    set.set_negotiated(vec!["input.v1".to_string()]);
    assert!(matches!(
        set.discover(&producer),
        Err(OutputError::NoOutputs)
    ));
    assert_eq!(set.blocker(), Some(&OutputBlocker::NoOutputs));
    let rendered: Vec<String> = set
        .drain_diagnostics()
        .iter()
        .map(|diagnostic| diagnostic.render())
        .collect();
    assert_eq!(rendered, ["output_refused: primary: not_announced"]);
    set.service(&producer, &SessionModel::new(1), &TestSources::default(), 0);
    assert_eq!(producer.submissions().len(), 0);
}

#[test]
fn a_failed_discovery_is_a_stable_blocker() {
    let producer = FakeProducer::new();
    producer.fail_outputs.set(true);
    let mut set = OutputSet::new(1);
    assert!(matches!(
        set.discover(&producer),
        Err(OutputError::Producer(SdkError::Disconnected))
    ));
    assert_eq!(
        set.blocker(),
        Some(&OutputBlocker::Discovery(
            "connection is disconnected".to_string()
        ))
    );
}

#[test]
fn diagnostics_never_claim_a_device_or_physical_commit() {
    for code in DIAGNOSTIC_CODES {
        let diagnostic = Diagnostic { code, detail: None };
        let text = diagnostic.render().to_ascii_lowercase();
        for forbidden in ["kms", "drm", "scanout", "physical", "flip", "displayed"] {
            assert!(!text.contains(forbidden), "{code} must not use {forbidden}");
        }
    }
}

#[test]
fn window_tree_changes_without_a_surface_commit_still_redraw() {
    let producer = FakeProducer::new();
    let (mut model, _, client) = model_with_window(Point::new(4, 4));
    let mut state = OutputState::new(1, target(&producer, 0));
    let ids = FrameIds::new();
    serve(&mut state, &producer, &model, &ids);
    assert_eq!(producer.submissions().len(), 1);
    settle_frame(&mut state, &producer, &ids, 1, 100, 1);
    let commits = model.commit_count();
    model.end_client(client).expect("disconnect");
    assert!(
        model.commit_count() > commits,
        "removing a client changes the visible tree"
    );
    serve(&mut state, &producer, &model, &ids);
    assert_eq!(
        producer.submissions().len(),
        2,
        "a disconnect redraws without waiting for another surface commit"
    );
    assert_eq!(
        producer.submissions()[1].damage,
        vec![Rect {
            x: 0,
            y: 0,
            width: WIDTH as i32,
            height: HEIGHT as i32
        }],
        "a disappearing visible window changes the visible set"
    );
}

#[test]
fn restacking_without_a_surface_commit_still_redraws() {
    let producer = FakeProducer::new();
    let (mut model, _, _) = model_with_window(Point::new(0, 0));
    let client = model.begin_client(7, 1000);
    let surface = model.create_surface(client).expect("surface");
    let second = model
        .create_window(surface, None, Some("second".to_string()))
        .expect("window");
    model.ack_window_configure(second).expect("configure");
    model.attach_buffer(surface, Some(BUFFER)).expect("buffer");
    model.commit_surface(surface).expect("commit");
    model
        .place_window(second, Point::new(10, 10))
        .expect("place");
    let mut state = OutputState::new(1, target(&producer, 0));
    let ids = FrameIds::new();
    serve(&mut state, &producer, &model, &ids);
    assert_eq!(producer.submissions().len(), 1);
    settle_frame(&mut state, &producer, &ids, 1, 100, 1);
    let commits = model.commit_count();
    let first = model.stacking_order()[0];
    model.raise_window(first).expect("raise");
    assert!(
        model.commit_count() > commits,
        "restacking touches the output"
    );
    serve(&mut state, &producer, &model, &ids);
    assert_eq!(producer.submissions().len(), 2);
}

#[test]
fn settled_requests_and_registrations_stay_bounded_over_many_frames() {
    let producer = FakeProducer::new();
    let (mut model, surface, _) = model_with_window(Point::new(4, 4));
    let mut state = OutputState::new(1, target(&producer, 0));
    let ids = FrameIds::new();
    for frame in 0..20u64 {
        model.commit_surface(surface).expect("commit");
        serve(&mut state, &producer, &model, &ids);
        let in_flight = state.queue().in_flight().cloned().expect("in flight");
        let event_base = frame * 3;
        state
            .observe(
                &producer,
                &accepted(in_flight.request, in_flight.frame_id, 100, event_base + 1),
                &ids,
            )
            .expect("accepted");
        state
            .observe(
                &producer,
                &presented(
                    in_flight.request,
                    in_flight.frame_id,
                    100,
                    event_base + 2,
                    false,
                ),
                &ids,
            )
            .expect("terminal");
        state
            .observe(
                &producer,
                &reusable(
                    in_flight.request,
                    in_flight.frame_id,
                    100,
                    in_flight.buffer_id,
                    1,
                    event_base + 3,
                    true,
                ),
                &ids,
            )
            .expect("reusable");
        assert_eq!(
            state.tracked_requests(),
            0,
            "finished requests are forgotten"
        );
        assert!(state.buffer_count() <= 2);
    }
    assert_eq!(producer.submissions().len(), 20);
    assert_eq!(
        producer.registrations(),
        1,
        "one buffer is reused throughout"
    );
    assert_eq!(producer.releases().len(), 0);
}

#[test]
fn a_long_lived_output_keeps_at_most_two_candidates() {
    let producer = FakeProducer::new();
    let (mut model, surface, _) = model_with_window(Point::new(4, 4));
    let mut state = OutputState::new(1, target(&producer, 0));
    let ids = FrameIds::new();
    for _ in 0..5 {
        model.commit_surface(surface).expect("commit");
        serve(&mut state, &producer, &model, &ids);
    }
    assert_eq!(producer.submissions().len(), 1);
    assert!(state.queue().pending().is_some());
    assert!(state.buffer_count() <= 2);
}

#[test]
fn a_failed_promotion_never_blocks_the_previous_request() {
    let producer = FakeProducer::new();
    let (mut model, surface, _) = model_with_window(Point::new(4, 4));
    let mut state = OutputState::new(1, target(&producer, 0));
    let ids = FrameIds::new();
    serve(&mut state, &producer, &model, &ids);
    let executing = state.queue().in_flight().cloned().expect("in flight");
    model.commit_surface(surface).expect("commit");
    serve(&mut state, &producer, &model, &ids);
    state.queue().pending().cloned().expect("pending");

    // The next candidate cannot be submitted; the old request must still settle.
    *producer.fail_next_submit.borrow_mut() = Some(SdkError::Backpressure);
    state
        .observe(
            &producer,
            &request_error(
                executing.request,
                1,
                seatloom_protocol::Reason::Backpressure,
            ),
            &ids,
        )
        .expect("old request settles despite the failed promotion");
    assert!(
        state.buffer_available(executing.buffer_id),
        "the old storage is returned before the promotion is attempted"
    );
    assert_eq!(state.tracked_requests(), 0, "the old request is finished");
    assert_eq!(
        producer.submissions().len(),
        1,
        "the failed promotion sends nothing"
    );
    assert!(state
        .diagnostics()
        .any(|diagnostic| diagnostic.code == "frame_submit_rejected"));
    assert!(
        state.queue().pending().is_none(),
        "the failed candidate is consumed instead of blocking later frames"
    );

    // The failed candidate is gone, but a later commit can submit again.
    *producer.fail_next_submit.borrow_mut() = None;
    model.commit_surface(surface).expect("commit");
    serve(&mut state, &producer, &model, &ids);
    assert_eq!(producer.submissions().len(), 2);
    assert!(state.queue().in_flight().is_some());
}

#[test]
fn a_release_that_never_left_the_process_is_retried_and_never_lost() {
    let producer = FakeProducer::new();
    let (model, _surface, _) = model_with_window(Point::new(4, 4));
    let mut state = OutputState::new(1, target(&producer, 0));
    let ids = FrameIds::new();
    serve(&mut state, &producer, &model, &ids);
    let executing = state.queue().in_flight().cloned().expect("in flight");
    settle_frame(&mut state, &producer, &ids, executing.request, 100, 1);
    state.retire();

    *producer.fail_next_release.borrow_mut() = Some(SdkError::Backpressure);
    state.release_retired(&producer);
    assert_eq!(state.buffer_count(), 1, "the registration is kept");
    assert!(
        !state.drained(),
        "a release that never left the process keeps the state"
    );
    assert_eq!(producer.releases().len(), 0);

    state.release_retired(&producer);
    assert_eq!(producer.releases().len(), 1);
    let release_request = producer.releases()[0];
    state
        .observe(
            &producer,
            &release_destroyed(release_request, executing.buffer_id, 10),
            &ids,
        )
        .expect("destroyed");
    assert!(state.drained());
}

#[test]
fn a_retired_snapshot_retries_the_last_tickets_release_that_never_left() {
    let producer = FakeProducer::new();
    let (model, _, _) = model_with_window(Point::new(4, 4));
    let mut state = OutputState::new(1, target(&producer, 0));
    let ids = FrameIds::new();
    serve(&mut state, &producer, &model, &ids);
    let executing = state.queue().in_flight().cloned().expect("in flight");
    state
        .observe(
            &producer,
            &accepted(executing.request, executing.frame_id, 100, 1),
            &ids,
        )
        .expect("accepted");
    state
        .observe(
            &producer,
            &presented(executing.request, executing.frame_id, 100, 2, false),
            &ids,
        )
        .expect("presented");

    // The snapshot is retired while the read ticket is still open, so the
    // buffer is still `InFrame` when the last ticket completes.
    state.retire();
    *producer.fail_next_release.borrow_mut() = Some(SdkError::Backpressure);
    state
        .observe(
            &producer,
            &reusable(
                executing.request,
                executing.frame_id,
                100,
                executing.buffer_id,
                1,
                3,
                true,
            ),
            &ids,
        )
        .expect("last ticket");
    assert_eq!(producer.releases().len(), 0, "the release never left");
    assert!(
        state.buffer_available(executing.buffer_id),
        "a release that never left must stay retryable, not stuck in frame"
    );
    assert!(!state.drained());

    // The retirement pass retries it and never duplicates an in-flight release.
    state.release_retired(&producer);
    assert_eq!(producer.releases().len(), 1);
    state.release_retired(&producer);
    assert_eq!(
        producer.releases().len(),
        1,
        "an in-flight release is not sent twice"
    );
    state
        .observe(
            &producer,
            &release_destroyed(producer.releases()[0], executing.buffer_id, 10),
            &ids,
        )
        .expect("destroyed");
    assert_eq!(state.buffer_count(), 0);
    assert!(state.drained());
}

#[test]
fn a_retryable_release_rejection_is_retried_instead_of_staying_stuck() {
    let producer = FakeProducer::new();
    let (model, _, _) = model_with_window(Point::new(4, 4));
    let mut state = OutputState::new(1, target(&producer, 0));
    let ids = FrameIds::new();
    serve(&mut state, &producer, &model, &ids);
    let executing = state.queue().in_flight().cloned().expect("in flight");
    settle_frame(&mut state, &producer, &ids, executing.request, 100, 1);
    state.retire();
    state.release_retired(&producer);
    let first_request = producer.releases()[0];
    state.release_retired(&producer);
    assert_eq!(producer.releases().len(), 1, "no duplicate while in flight");

    // A request-level backpressure answer is retryable for the same handle.
    state
        .observe(
            &producer,
            &event(
                10,
                first_request,
                EventKind::Error {
                    reason: seatloom_protocol::Reason::Backpressure,
                    detail: None,
                    request_complete: true,
                },
            ),
            &ids,
        )
        .expect("backpressure release");
    assert_eq!(state.buffer_count(), 1, "the record is not dropped");
    assert!(
        !state.drained(),
        "a backpressure release is retried, not stuck"
    );

    state.release_retired(&producer);
    assert_eq!(producer.releases().len(), 2, "backpressure is retried");
    let retry_request = producer.releases()[1];
    state
        .observe(
            &producer,
            &release_destroyed(retry_request, executing.buffer_id, 11),
            &ids,
        )
        .expect("destroyed on retry");
    assert!(state.drained());
}

#[test]
fn a_permanent_release_rejection_keeps_the_registration_without_resending() {
    let producer = FakeProducer::new();
    let (model, _, _) = model_with_window(Point::new(4, 4));
    let mut state = OutputState::new(1, target(&producer, 0));
    let ids = FrameIds::new();
    serve(&mut state, &producer, &model, &ids);
    let executing = state.queue().in_flight().cloned().expect("in flight");
    settle_frame(&mut state, &producer, &ids, executing.request, 100, 1);
    state.retire();
    state.release_retired(&producer);
    let first_request = producer.releases()[0];

    // `INVALID` is permanent for this handle: the destruction proof is missing,
    // so the registration stays, but resending it cannot succeed.
    state
        .observe(
            &producer,
            &event(
                10,
                first_request,
                EventKind::Error {
                    reason: seatloom_protocol::Reason::Invalid,
                    detail: None,
                    request_complete: true,
                },
            ),
            &ids,
        )
        .expect("permanent rejection");
    assert_eq!(state.buffer_count(), 1, "the registration is retained");
    assert!(!state.drained(), "an unproven destruction keeps the state");

    state.release_retired(&producer);
    state.release_retired(&producer);
    assert_eq!(
        producer.releases().len(),
        1,
        "a permanent rejection is never resent for the same handle"
    );
}

#[test]
fn a_discarded_frame_promotes_its_pending_frame_only_after_the_completing_ticket() {
    let producer = FakeProducer::new();
    let (mut model, surface, _) = model_with_window(Point::new(4, 4));
    let mut state = OutputState::new(1, target(&producer, 0));
    let ids = FrameIds::new();

    // A is accepted and presented, so it is the reusable previous frame.
    serve(&mut state, &producer, &model, &ids);
    let first = state.queue().in_flight().cloned().expect("in flight");
    settle_frame(&mut state, &producer, &ids, first.request, 100, 1);

    model.commit_surface(surface).expect("commit B");
    serve(&mut state, &producer, &model, &ids);
    let second = state
        .queue()
        .in_flight()
        .cloned()
        .expect("second in flight");
    state
        .observe(
            &producer,
            &accepted(second.request, second.frame_id, 100, 10),
            &ids,
        )
        .expect("B accepted");

    model.commit_surface(surface).expect("commit C");
    serve(&mut state, &producer, &model, &ids);
    assert!(state.queue().pending().is_some(), "C is queued");
    assert_eq!(producer.submissions().len(), 2, "C is not submitted yet");

    // The discard is terminal but does not complete the request by itself.
    state
        .observe(
            &producer,
            &discarded(second.request, second.frame_id, 100, 11, false),
            &ids,
        )
        .expect("B discarded");
    assert!(
        !state.is_reusable(second.buffer_id),
        "B is not returned before its completing ticket"
    );
    assert_eq!(
        producer.submissions().len(),
        2,
        "C waits for B's completing ticket"
    );

    // A new commit between the terminal receipt and the completing ticket may
    // replace the pending candidate, but it must not send a frame: the slot is
    // still held by the unfinished request.
    model.commit_surface(surface).expect("commit D");
    serve(&mut state, &producer, &model, &ids);
    assert_eq!(
        producer.submissions().len(),
        2,
        "no frame is sent between the terminal receipt and the ticket"
    );
    assert!(
        state.queue().pending().is_some(),
        "a newer candidate is still allowed before the ticket"
    );

    // The matching final ticket completes B and only then promotes the latest
    // candidate.
    state
        .observe(
            &producer,
            &reusable(
                second.request,
                second.frame_id,
                100,
                second.buffer_id,
                1,
                12,
                true,
            ),
            &ids,
        )
        .expect("B's completing ticket");
    assert!(
        state.buffer_available(second.buffer_id),
        "B's storage is returned"
    );
    assert_eq!(producer.submissions().len(), 3, "C is the third submission");
    let promoted = producer.submissions().last().cloned().expect("C promoted");
    assert_eq!(
        promoted.damage,
        vec![Rect {
            x: 0,
            y: 0,
            width: WIDTH as i32,
            height: HEIGHT as i32,
        }],
        "the promoted frame repaints the whole output"
    );
}

#[test]
fn the_connection_bounds_registrations_across_generations() {
    let producer = FakeProducer::new();
    let (mut model, surface, _) = model_with_window(Point::new(4, 4));
    let mut set = OutputSet::new(1);
    set.set_negotiated(vec!["buffer.v1".to_string()]);
    let mut event_id = 1u64;
    let mut retired_registrations = 0;

    // Every generation retires its frame and the release is rejected
    // permanently, so its registration stays. The connection must still stop
    // registering once its total budget is exhausted.
    while set.registration_total() < MAX_CONNECTION_REGISTRATIONS {
        let submissions = producer.submissions().len();
        set.service(
            &producer,
            &model,
            &TestSources::from_model(&model),
            model.commit_count(),
        );
        if producer.submissions().len() == submissions {
            break;
        }
        let frame = set.states()[0].queue().in_flight().cloned().expect("frame");
        set.invalidate();
        set.observe(
            &producer,
            &accepted(frame.request, frame.frame_id, 100, event_id),
        );
        set.observe(
            &producer,
            &presented(frame.request, frame.frame_id, 100, event_id + 1, false),
        );
        set.observe(
            &producer,
            &reusable(
                frame.request,
                frame.frame_id,
                100,
                frame.buffer_id,
                1,
                event_id + 2,
                true,
            ),
        );
        event_id += 3;
        let release = *producer.releases().last().expect("release");
        set.observe(
            &producer,
            &event(
                event_id,
                release,
                EventKind::Error {
                    reason: seatloom_protocol::Reason::Invalid,
                    detail: None,
                    request_complete: true,
                },
            ),
        );
        event_id += 1;
        retired_registrations += 1;
        model.commit_surface(surface).expect("commit");
        assert!(set.registration_total() <= MAX_CONNECTION_REGISTRATIONS);
    }

    assert_eq!(set.registration_total(), MAX_CONNECTION_REGISTRATIONS);
    assert_eq!(producer.registrations(), MAX_CONNECTION_REGISTRATIONS);
    assert_eq!(producer.releases().len(), retired_registrations);

    // Further commits neither register nor resend a permanently rejected
    // release; the cap closes registration for the whole connection.
    for _ in 0..3 {
        model.commit_surface(surface).expect("commit");
        set.service(
            &producer,
            &model,
            &TestSources::from_model(&model),
            model.commit_count(),
        );
    }
    assert_eq!(producer.registrations(), MAX_CONNECTION_REGISTRATIONS);
    assert_eq!(
        producer.releases().len(),
        retired_registrations,
        "a permanently rejected handle is never resent"
    );
    assert!(set
        .drain_diagnostics()
        .iter()
        .any(|diagnostic| diagnostic.code == "buffer_backpressure"));

    // Revocation still refuses new frames and never returns unproven storage.
    let total = set.registration_total();
    set.revoke();
    model.commit_surface(surface).expect("commit");
    set.service(
        &producer,
        &model,
        &TestSources::from_model(&model),
        model.commit_count(),
    );
    assert!(set.any_revoked());
    assert_eq!(set.registration_total(), total);
    assert_eq!(producer.submissions().len(), retired_registrations);
}

#[test]
fn the_connection_rotates_its_last_registration_for_a_starved_output() {
    let producer = FakeProducer::new();
    let (mut model, surface, _) = model_with_window(Point::new(4, 4));
    let mut set = OutputSet::new(1);
    set.set_negotiated(vec!["buffer.v1".to_string()]);
    let mut event_id = 1u64;
    let mut retained = 0;

    // Five old-generation registrations stay because their releases were
    // rejected permanently.
    while retained < 5 {
        set.service(
            &producer,
            &model,
            &TestSources::from_model(&model),
            model.commit_count(),
        );
        let frame = set.states()[0].queue().in_flight().cloned().expect("frame");
        set.invalidate();
        set.observe(
            &producer,
            &accepted(frame.request, frame.frame_id, 100, event_id),
        );
        set.observe(
            &producer,
            &presented(frame.request, frame.frame_id, 100, event_id + 1, false),
        );
        set.observe(
            &producer,
            &reusable(
                frame.request,
                frame.frame_id,
                100,
                frame.buffer_id,
                1,
                event_id + 2,
                true,
            ),
        );
        event_id += 3;
        let release = *producer.releases().last().expect("release");
        set.observe(
            &producer,
            &event(
                event_id,
                release,
                EventKind::Error {
                    reason: seatloom_protocol::Reason::Invalid,
                    detail: None,
                    request_complete: true,
                },
            ),
        );
        event_id += 1;
        retained += 1;
        model.commit_surface(surface).expect("commit");
        assert!(set.registration_total() <= MAX_CONNECTION_REGISTRATIONS);
    }
    assert_eq!(set.registration_total(), 5);
    let retained_releases = producer.releases().len();
    assert_eq!(retained_releases, 5);

    // Two authorized outputs rediscover with one free slot in the connection.
    producer.set_views(vec![view(2, "first"), view(4, "second")]);
    set.service(
        &producer,
        &model,
        &TestSources::from_model(&model),
        model.commit_count(),
    );
    assert_eq!(set.states().len(), 2);
    assert_eq!(set.registration_total(), MAX_CONNECTION_REGISTRATIONS);
    let submissions = producer.submissions().len();
    assert_eq!(submissions, 6, "the first output takes the last slot");
    let first = set.states()[0]
        .queue()
        .in_flight()
        .cloned()
        .expect("first output progresses");
    let first_output = set.states()[0].target().output_id;
    let first_generation = set.states()[0].target().output_generation;
    assert_eq!(
        set.states()[1].buffer_count(),
        0,
        "the second output is starved"
    );

    // Once the holder's storage is settled, a service pass yields it.
    set.observe(
        &producer,
        &accepted(first.request, first.frame_id, 200, event_id),
    );
    set.observe(
        &producer,
        &presented_at(
            first_output,
            first_generation,
            first.request,
            first.frame_id,
            200,
            event_id + 1,
            false,
        ),
    );
    set.observe(
        &producer,
        &reusable(
            first.request,
            first.frame_id,
            200,
            first.buffer_id,
            1,
            event_id + 2,
            true,
        ),
    );
    event_id += 3;
    set.service(
        &producer,
        &model,
        &TestSources::from_model(&model),
        model.commit_count(),
    );
    assert_eq!(
        producer.releases().len(),
        retained_releases + 1,
        "the holder yields its settled registration"
    );
    assert_eq!(
        set.registration_total(),
        MAX_CONNECTION_REGISTRATIONS,
        "a pending release still counts until destruction is proven"
    );
    let yield_request = *producer.releases().last().expect("yield release");
    set.observe(
        &producer,
        &release_destroyed(yield_request, first.buffer_id, event_id),
    );
    event_id += 1;
    assert_eq!(set.registration_total(), MAX_CONNECTION_REGISTRATIONS - 1);

    // The freed slot goes to the starved output, not back to the holder.
    model.commit_surface(surface).expect("commit");
    set.service(
        &producer,
        &model,
        &TestSources::from_model(&model),
        model.commit_count(),
    );
    assert_eq!(set.registration_total(), MAX_CONNECTION_REGISTRATIONS);
    assert_eq!(producer.submissions().len(), submissions + 1);
    let second = set.states()[1]
        .queue()
        .in_flight()
        .cloned()
        .expect("second output progresses");
    assert_eq!(
        set.states()[0].buffer_count(),
        0,
        "the holder waits its turn"
    );

    // The second output settles, yields, and the first output progresses again.
    let second_output = set.states()[1].target().output_id;
    let second_generation = set.states()[1].target().output_generation;
    set.observe(
        &producer,
        &accepted(second.request, second.frame_id, 300, event_id),
    );
    set.observe(
        &producer,
        &presented_at(
            second_output,
            second_generation,
            second.request,
            second.frame_id,
            300,
            event_id + 1,
            false,
        ),
    );
    set.observe(
        &producer,
        &reusable(
            second.request,
            second.frame_id,
            300,
            second.buffer_id,
            1,
            event_id + 2,
            true,
        ),
    );
    event_id += 3;
    set.service(
        &producer,
        &model,
        &TestSources::from_model(&model),
        model.commit_count(),
    );
    assert_eq!(producer.releases().len(), retained_releases + 2);
    let yield_request = *producer.releases().last().expect("second yield");
    set.observe(
        &producer,
        &release_destroyed(yield_request, second.buffer_id, event_id),
    );
    model.commit_surface(surface).expect("commit");
    set.service(
        &producer,
        &model,
        &TestSources::from_model(&model),
        model.commit_count(),
    );
    assert_eq!(producer.submissions().len(), submissions + 2);
    assert!(
        set.states()[0].queue().in_flight().is_some(),
        "the first output progresses again after the rotation"
    );
    assert!(set.registration_total() <= MAX_CONNECTION_REGISTRATIONS);

    // The old registrations were never released or presumed destroyed.
    assert_eq!(set.retired().len(), 5);
    assert_eq!(
        set.retired()
            .iter()
            .map(|state| state.buffer_count())
            .sum::<usize>(),
        5
    );
}

#[test]
fn revocation_before_discovery_refuses_and_queries_nothing() {
    let producer = FakeProducer::new();
    let (model, _, _) = model_with_window(Point::new(4, 4));
    let mut set = OutputSet::new(1);
    set.revoke();
    assert!(matches!(set.discover(&producer), Err(OutputError::Revoked)));
    assert_eq!(
        producer.outputs_calls(),
        0,
        "a revoked connection is never queried"
    );
    set.service(
        &producer,
        &model,
        &TestSources::from_model(&model),
        model.commit_count(),
    );
    assert_eq!(producer.registrations(), 0);
    assert_eq!(producer.submissions().len(), 0);
}

#[test]
fn revocation_after_a_snapshot_was_invalidated_is_still_refused() {
    let producer = FakeProducer::new();
    let (model, _, _) = model_with_window(Point::new(4, 4));
    let mut set = OutputSet::new(1);
    set.set_negotiated(vec!["buffer.v1".to_string()]);
    set.discover(&producer).expect("discover");
    set.invalidate();
    assert_eq!(set.states().len(), 0);
    set.revoke();
    assert!(set.any_revoked());
    set.service(
        &producer,
        &model,
        &TestSources::from_model(&model),
        model.commit_count(),
    );
    assert_eq!(producer.submissions().len(), 0);
    assert!(matches!(set.discover(&producer), Err(OutputError::Revoked)));
}

#[test]
fn a_late_receipt_from_a_retired_generation_only_settles_its_own_ticket() {
    let producer = FakeProducer::new();
    let (mut model, surface, _) = model_with_window(Point::new(4, 4));
    let mut set = OutputSet::new(1);
    set.set_negotiated(vec!["buffer.v1".to_string()]);
    set.discover(&producer).expect("discover");

    set.service(
        &producer,
        &model,
        &TestSources::from_model(&model),
        model.commit_count(),
    );
    let old_frame = set.states()[0]
        .queue()
        .in_flight()
        .cloned()
        .expect("old frame");
    let old_generation = set.states()[0].target().output_generation;

    // A real re-discovery reads a different snapshot generation.
    model.commit_surface(surface).expect("commit");
    producer.bump_generations();
    set.invalidate();
    set.service(
        &producer,
        &model,
        &TestSources::from_model(&model),
        model.commit_count(),
    );
    let new_generation = set.states()[0].target().output_generation;
    let new_frame = set.states()[0]
        .queue()
        .in_flight()
        .cloned()
        .expect("new frame");
    assert_ne!(old_generation, new_generation);
    assert_eq!(set.retired()[0].target().output_generation, old_generation);
    assert_ne!(old_frame.buffer_id, new_frame.buffer_id);

    // A receipt of the retired generation settles only its own ticket.
    set.observe(
        &producer,
        &accepted(old_frame.request, old_frame.frame_id, 100, 1),
    );
    set.observe(
        &producer,
        &presented(old_frame.request, old_frame.frame_id, 100, 2, false),
    );
    set.observe(
        &producer,
        &reusable(
            old_frame.request,
            old_frame.frame_id,
            100,
            old_frame.buffer_id,
            1,
            3,
            true,
        ),
    );
    assert!(
        set.retired()[0].is_reusable(old_frame.buffer_id),
        "the old generation's ticket settles on the old state"
    );
    assert!(
        !set.states()[0].is_reusable(new_frame.buffer_id),
        "the late receipt of the old generation cannot release the new state's storage"
    );
    assert!(
        !set.states()[0].buffer_available(new_frame.buffer_id),
        "the new storage is still executing and untouched"
    );
    assert_eq!(producer.submissions().len(), 2);

    // The release goes to the old registration only, and its destruction
    // removes that snapshot while the live request stays executing.
    set.service(
        &producer,
        &model,
        &TestSources::from_model(&model),
        model.commit_count(),
    );
    let targets = producer.release_targets();
    assert_eq!(targets.len(), 1);
    assert_eq!(targets[0].id, old_frame.buffer_id);
    assert_eq!(set.states()[0].buffer_count(), 1);
    set.observe(
        &producer,
        &release_destroyed(producer.releases()[0], old_frame.buffer_id, 4),
    );
    assert!(
        set.retired().is_empty(),
        "the old snapshot is removed once its release is complete"
    );
    assert_eq!(
        set.states()[0]
            .queue()
            .in_flight()
            .cloned()
            .expect("live frame")
            .request,
        new_frame.request,
        "destroying the old registration leaves the live request executing"
    );
    assert!(!set.states()[0].buffer_available(new_frame.buffer_id));

    // The new generation settles on its own ticket afterwards.
    set.observe(
        &producer,
        &accepted(new_frame.request, new_frame.frame_id, 200, 5),
    );
    set.observe(
        &producer,
        &presented_on(
            new_frame.request,
            new_frame.frame_id,
            200,
            new_generation,
            6,
            false,
        ),
    );
    set.observe(
        &producer,
        &reusable(
            new_frame.request,
            new_frame.frame_id,
            200,
            new_frame.buffer_id,
            1,
            7,
            true,
        ),
    );
    assert!(set.states()[0].is_reusable(new_frame.buffer_id));
    assert!(set.retired().is_empty());
}
