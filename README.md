# luwe-compositor

`luwe-compositor` is the LUWE user-level session compositor. It runs once per
graphical login, owns the session's window tree, workspaces, focus, hit
testing, Scope, and user policy, and delivers the session's final Domain
output through the Seatloom client SDK. It is not the system compositor:
Seatloom (`seatloomd`) owns devices, seats, trusted UI, physical output, and
cross-Domain isolation.

## Where it sits

- One instance per authenticated graphical login, started and supervised by
  `luwe-session`; failure is contained to its own Domain.
- Consumes Seatloom's producer protocol (C-90/C-91) through the Seatloom
  compositor SDK (`seatloom-sdk`); Seatloom owns authorization and the final
  physical commit.
- Terminates native Wayland clients directly and X11 clients through
  `libxserver`; neither adapter grants system permission.
- Owns windows, workspaces, focus, hit testing, Scope, and user-level effects;
  these are session facts, not system authorization.

## Status

Stage 1 is implemented: bounded session startup, the Seatloom producer
connection, the native Wayland endpoint (`wl_compositor`, `wl_shm`,
`xdg-shell`, `wl_seat`), and the domain's single Window / Surface / Frame /
Focus model.

Stage 2 is implemented: complete Domain frame assembly from the window tree,
admission of the announced Buffer tier, registration and submission through
`seatloom-sdk`, and ordered settlement of `ACCEPTED` / `PRESENTED` /
`DISCARDED` / `BUFFER_REUSABLE`. X11 sources, render backends and window
effects are later stages and are not part of this crate yet.

### Workspace

| Crate | Responsibility |
| --- | --- |
| `crates/compositor-core` | `SessionModel`: window, surface, frame, focus and hit-test facts for one domain |
| `crates/compositor-output` | Domain output: frame assembly, tier admission, two-frame queue, buffer reuse and receipt settlement |
| `crates/compositor-wayland` | Wayland listening endpoint, per-connection admission and protocol-to-model adapter |
| `crates/luwe-compositor` | Process entry: startup environment, Seatloom connection, readiness file, event loop, input routing and output service |

`seatloom-sdk` and `seatloom-protocol` are pinned to
`tsic404/seatloom@851e6d7fe00cc1acb37c96b8f33ac4243d44f526`
(`crates/seatloom-sdk`, `crates/seatloom-protocol`). The build uses only the
pinned git dependency; no local substitute is selected.

## Build, test and CI

```bash
cargo build --workspace
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
mkdir -p target/coverage
cargo llvm-cov --lib --bins --workspace --lcov --output-path target/coverage/lcov.info
python3 scripts/check-production-coverage.py target/coverage/lcov.info 80
```

CI runs these steps (`.github/workflows/ci.yml`) and uploads the raw LCOV file
as the `coverage-lcov` artifact. The coverage gate measures **production
source lines hit by unit tests only**: `cargo llvm-cov` runs the library and
binary targets (`--lib --bins`), and `scripts/check-production-coverage.py`
counts only `crates/*/src/**` files while excluding unit-test modules named
`*_tests.rs`. The script prints every counted file with its hit/found line
counts and the total numerator and denominator, and fails below 80%. No
integration target from `tests/` contributes to the gate.

`cargo test` also runs the protocol-level tests in the library test modules:
they drive a real `wayland-client` connection against the endpoint and a fake
Seatloom peer that speaks the wire protocol. When `weston-simple-shm` is
installed, two tests additionally exercise a real libwayland client: the
valid launch environment maps a window and cleans up on disconnect, and a
stale login/endpoint generation is refused. Those two tests skip themselves
when the binary is absent.

## Running

The session supervisor starts the process with the bounded startup environment
below and delivers the one-time producer credential on the child's protected
stdin channel.

| Variable | Meaning |
| --- | --- |
| `LUWE_COMPOSITOR_SEATLOOM_ENDPOINT` | Absolute path of the Seatloom producer socket for this login |
| `LUWE_COMPOSITOR_SOCKET` | Absolute path of this login's Wayland socket |
| `LUWE_COMPOSITOR_LOGIN_GENERATION` | Unsigned login generation supplied by the session |
| `LUWE_COMPOSITOR_LOGIN_SESSION` | Canonical logind session-scope name of this login (`session-<N>.scope`, for example `session-7.scope`), supplied by the session supervisor |
| `LUWE_COMPOSITOR_READY_FILE` | Absolute path where the readiness report is published |

All five variables are required, paths must be absolute, and unrelated
variables are ignored. A missing or malformed value exits with status 2 and
starts nothing. `LUWE_COMPOSITOR_LOGIN_SESSION` is the trusted binding to the
kernel login session described under "Wayland endpoint".

Every application launched for this login must also carry two variables in
its launch environment; the session copies them from the readiness report
below:

| Application variable | Value |
| --- | --- |
| `LUWE_LOGIN_GENERATION` | Same value as `LUWE_COMPOSITOR_LOGIN_GENERATION` |
| `LUWE_COMPOSITOR_ENDPOINT_GENERATION` | `endpoint_generation` from the readiness report |

These two values only bind a peer that already passed the kernel session-scope
check to the current endpoint generation; they are not proof of origin by
themselves.

Run the installed binary (or `target/debug/luwe-compositor` during
development) with stdin redirected from the credential file; the shell closes
the read end at EOF:

```bash
LUWE_COMPOSITOR_SEATLOOM_ENDPOINT=/run/seatloom/producer.sock \
LUWE_COMPOSITOR_SOCKET=/run/user/1000/wayland-luwe-0 \
LUWE_COMPOSITOR_LOGIN_GENERATION=7 \
LUWE_COMPOSITOR_LOGIN_SESSION=session-7.scope \
LUWE_COMPOSITOR_READY_FILE=/run/user/1000/luwe-compositor.ready \
  ./target/debug/luwe-compositor < /run/user/1000/compositor.credential
```

With a pipe, the supervisor must close the write end right after writing the
credential, for example `cat credential.bin | luwe-compositor`. The binary
reads stdin until EOF before it binds the Wayland socket, so a supervisor that
waits for the socket to appear before delivering and closing stdin will
deadlock. The credential must be 1–4096 bytes; empty or oversized input is
rejected with status 2. Exit status 1 reports endpoint, producer-handshake or
readiness failures.

Actual startup order:

1. Read the producer credential from stdin until EOF (bounded to 4096 bytes).
   No socket or producer connection exists yet.
2. Bind the Wayland socket at `LUWE_COMPOSITOR_SOCKET` and register the
   endpoint's globals. The socket path belongs to this login only.
3. Complete `seatloom_sdk::Client::connect` against
   `LUWE_COMPOSITOR_SEATLOOM_ENDPOINT` with that credential.
4. Atomically publish `LUWE_COMPOSITOR_READY_FILE` with mode `0600`:

```json
{
  "pid": 1234,
  "socket": "/run/user/1000/wayland-luwe-0",
  "login_generation": 7,
  "endpoint_generation": 18340233418118732486,
  "seatloom_version_major": 1,
  "seatloom_version_minor": 2,
  "producer_id": 11,
  "domain_id": 3,
  "seat_id": 2
}
```

The readiness file is absent while either listening or producer activation is
still pending. The Wayland address is already bound and connectable during
that window, but no admission happens until the event loop starts after
readiness. A failed bind or rejected producer handshake removes the socket and
leaves no readiness file.

When the SDK delivers `EventKind::Revoked`, the process closes this endpoint
generation: it removes the socket path and readiness file, refuses every new
connection, drops connected clients together with their windows and input
routes, and exits. On `SIGTERM`/`SIGINT` it removes its readiness file, closes
the producer connection, unlinks its socket and exits 0. It never signals the
supervisor or `seatloomd`. The session must still re-read the report and
process generation instead of trusting a path alone.

## Wayland endpoint

Advertised globals: `wl_compositor` v4, `wl_shm` v1, `wl_seat` v4 and
`xdg_wm_base` v2. The surface role subset is `xdg_toplevel` and a minimal
`xdg_popup`.

Per-connection admission happens before a client enters the protocol state:

- the peer must run as this process's effective uid (`SO_PEERCRED`), and its
  `/proc/<pid>/status` effective uid must match the socket credential;
- the socket path must still resolve to the inode this process bound, so a
  stale or replaced endpoint path admits nothing;
- the peer must belong to this login's kernel session scope. The startup value
  `LUWE_COMPOSITOR_LOGIN_SESSION` must be a canonical `session-<N>.scope`
  (positive decimal, no leading zeros); shared names such as `user.slice` or
  `user@1000.service` are rejected at startup. Admission requires the peer's
  `/proc/<pid>/cgroup` to have exactly one unified-hierarchy line
  `0::/user.slice/user-<uid>.slice/<session>` (where `<uid>` is the peer's
  effective uid), optionally followed by a `/` and further cgroup components
  nested inside that session scope. Any other placement of a same-named
  component, a different user slice, legacy or mixed hierarchies, or a missing
  line is refused as unverifiable. The session scope is created and enforced
  by the system login authority (logind) and cannot be chosen by the peer, so
  another login's process is refused even at the same uid and even if it sets
  any environment values;
- applications must be started by the login session's trusted supervisor (or
  its descendants) so they inherit that session scope. Processes started by
  the systemd user manager live under `user@<uid>.service/...` rather than the
  logind session scope and are refused; a deployment that cannot place
  applications inside the login's session scope refuses admission rather than
  weakening this check;
- after the session-scope check passes, the peer environment
  (`/proc/<pid>/environ`, bounded to 1 MiB) must contain exactly one
  `LUWE_LOGIN_GENERATION` equal to this login generation and exactly one
  `LUWE_COMPOSITOR_ENDPOINT_GENERATION` equal to this process's endpoint
  generation. Missing, duplicate or mismatched values are refused, so a stale
  launch environment or a restarted endpoint's generation never opens a
  session here. These values bind the connection to the current endpoint
  generation inside the trusted login scope; they are never the trust anchor
  for login attribution;
- all window/surface identities carry the endpoint generation. A restarted
  compositor has a new endpoint generation (a failing entropy source aborts
  startup instead of reusing a fallback value) and never maps an old peer or
  reuses an old window identity.

`xdg_surface.ack_configure` is accepted only with the exact serial last sent
on that surface; an unknown, already-consumed or absent serial raises the
`invalid_serial` protocol error and cannot mark a window configured, so the
window never maps or receives focus.

`wl_shm` buffers are validated for size and format (ARGB8888/XRGB8888) but not
read: stage 1 releases each committed buffer immediately and completes frame
callbacks on commit. A committed `wl_surface` with no buffer unmaps its
window; destroying a surface or disconnecting a client removes its windows and
input routing and moves focus to the next mapped window. Keyboard/pointer
focus is delivered through `wl_seat` enter/leave events.

Provisional placement: new windows are assigned cascade slots so hit testing
between multiple windows is observable. Layout and full focus policy belong to
the M-2 stage; `SessionModel::place_window` is the primitive that stage will
drive.

## Domain output

The compositor submits each complete Domain frame directly to Seatloom through
`seatloom-sdk`; frames never traverse the session supervisor or a shell.
`crates/compositor-output` owns this path.

- **Tier admission.** Only the Buffer tier announced by the *current* effective
  capability set of the connection is used. Admission intersects that set with
  the output's declared modes, so a capability withdrawn after activation
  refuses new frames even while the mode still says `buffer`. Scene, Render
  Graph, the restricted Shader sub-capability and the acceleration tiers are
  refused with stable reasons (`not_announced`, `not_representable`,
  `unverified_copy`); they never claim a fallback when the Buffer tier itself is
  unavailable. Candidate modes stay refused even if a peer advertises them.
- **Frame assembly.** `plan_frame` produces one complete image per authorized
  output from the window tree: size, format, plane offset/stride, modifier,
  colour space, transfer function, transform, damage and content revision.
  Damage always covers the whole buffer: the fixed server accepts only
  non-overlapping rectangles whose area sums to the buffer and answers anything
  smaller with `ResyncRequired`. A
  snapshot that lacks a field refuses the frame (`incomplete_snapshot`,
  `unsupported_format`, `snapshot_mismatch`); nothing is defaulted. The CPU
  path allocates one tightly packed linear plane, so only an announced
  format/modifier it actually creates is selected; a tiled or otherwise
  unproven modifier is refused rather than copied into the descriptor. Every
  frame is a full repaint of the output: a small surface update still carries
  whole-buffer damage, because a delta the validator cannot verify is rejected
  outright.
- **Frame numbers.** Frame ids belong to the producer connection, not to an
  output or snapshot: they strictly increase across every output, capability
  refresh and re-discovery of the same connection.
- **Queue.** Each output holds at most one executing frame and one pending
  frame. A newer frame replaces the pending candidate and reuses its still
  unconsumed storage; the executing frame is never displaced. A terminal
  receipt alone does not free the executing slot: until the completing ticket
  arrives the pending candidate may still be replaced, but no frame is sent.
  Only two source buffers are kept per output, and one connection may hold at
  most `MAX_CONNECTION_REGISTRATIONS` (6) registrations across live and retired
  snapshots; past that, registration stops with `buffer_backpressure` so a
  permanently rejected release cannot accumulate per generation. A submit
  rejected before acceptance with a completing error is provably unconsumed
  and returns its slot; an unknown outcome is quarantined instead.
- **Settlement.** `ACCEPTED` never completes a request. Only the receipt whose
  `request_complete` is set finishes it: the frame terminal
  (`PRESENTED`/`DISCARDED`/`Error`) plus every reader ticket. Storage becomes
  reusable only after a completing `BUFFER_REUSABLE`, and a new submission of
  the same storage clears that reuse result; a quarantined or uncertain submit
  is never reused. Out-of-order, repeated, mismatched or post-completion
  receipts are rejected as `receipt_rejected`. A finished request is forgotten
  once applied, so the ledger and the duplicate high-water mark stay bounded by
  in-flight work rather than by frames ever submitted.
- **Generations.** Receipts are kept per connection generation. A late receipt
  from an earlier generation settles only that generation's tickets and cannot
  complete a newer request or release a newer buffer. Revocation refuses new
  frames, returns unconsumed pending storage and keeps unsettled tickets; the
  revoked output never submits again and the refusal is reported through the
  process entry. Capability or output changes retire the snapshot: the old
  state only settles its receipts and releases its registrations (via
  `RELEASE_BUFFER` and `BUFFER_DESTROYED`) until it holds nothing, then it is
  dropped. A release answered by a retryable `Backpressure` is retried; any
  other rejection keeps the unproven registration without resending the same
  handle, and the connection registration cap bounds how many such
  registrations can be retained. A retired snapshot never submits its pending
  candidate with a stale generation.
- **Diagnostics.** Stable codes only (`output_refused`, `frame_plan_rejected`,
  `frame_compose_rejected`, `frame_submit_rejected`,
  `buffer_registration_rejected`, `buffer_release_rejected`,
  `buffer_backpressure`, `receipt_rejected`). The process entry writes each one
  to stderr and keeps the recent ones for inspection, so an operator sees the
  refusal code rather than a silent no-op. They never report a device commit or
  a physical presentation; a protocol receipt is not evidence of physical
  presentation.

`OutputSet::discover` runs on demand the first time the output path is
serviced. A domain with no authorized output records a blocker and keeps
serving its Wayland clients.

### Current frame content

The CPU path composes the actual committed pixels: the native Wayland adapter
copies the bounded `wl_shm` region a client committed before releasing that
buffer, and `compositor_output::raster::compose` blits each mapped window from
its committed revision in stacking order (opaque ARGB/XRGB copy or alpha
blend) over the background. A mapped window whose pixels were not captured, or
whose surface is scaled or rotated, refuses the frame
(`frame_compose_rejected`); it is never replaced by a colour rectangle.

Declared limits of this path: single-plane linear ARGB8888/XRGB8888 storage
only, no GPU/EGL/Vulkan target, and the acquire fence is a ready protocol-level
descriptor matching the reference client rather than a `sync_file`. Those are
recorded as missing evidence for the render backend stage, not claimed as
verified capabilities. No other tier is announced or reported as available.

## Design traceability

Design anchor: `tsic/lume-design@12f78c2d259b07933aaa653c95045e824461e465`.

| Design item | Implementation | Tests |
| --- | --- | --- |
| M-1 (Wayland sources) | `compositor-wayland::endpoint::{Endpoint, EndpointConfig}` and `compositor-wayland::admission::verify_peer`; `compositor-wayland::protocols::EndpointState` | `crates/compositor-wayland/src/endpoint_tests.rs`: `two_mapped_windows_are_one_domain_fact_with_switchable_focus`, `second_endpoint_does_not_admit_this_domain`, `restarted_endpoint_does_not_reuse_window_identities`, `stale_socket_path_admits_no_client`, `invalid_configure_ack_does_not_map_window`, `absent_configure_ack_keeps_window_unmapped`, `protocol_lifecycle_requests_are_handled`, `forged_current_generations_from_another_login_are_refused`; `crates/compositor-wayland/src/admission_tests.rs`; `crates/luwe-compositor/src/app_tests.rs`: `weston_client_window_enters_the_domain_model_and_cleans_up`, `weston_client_with_stale_generation_is_refused` |
| M-2 (focus/hit basis) | `compositor-core::SessionModel` (`create_window`, `commit_surface`, `hit_test`, `pointer_motion`, `pointer_button`, `set_keyboard_focus`, `end_client`, `clear`) | `crates/compositor-core/src/model_tests.rs`: `hit_test_selects_topmost_window_at_point`, `pointer_motion_switches_pointer_focus_between_windows`, `pointer_press_focuses_and_raises_hit_window`, `click_through_subtracted_input_hole_reaches_lower_window`, `client_disconnect_removes_windows_focus_and_input_routing` |
| C-1 (per-login endpoint and admission) | `Endpoint::bind` / `Endpoint::admit` / `Endpoint::identity_is_current`; `admission::verify_peer` (peer uid, login generation and endpoint generation from the peer launch environment); `EndpointState::admit`; `Endpoint::shutdown` | `admission_tests.rs`, `second_endpoint_does_not_admit_this_domain`, `restarted_endpoint_does_not_reuse_window_identities`, `stale_socket_path_admits_no_client`, `shutdown_clears_clients_and_closes_admission`, `producer_revocation_closes_admission_and_invalidates_readiness` |
| C-2 (single domain window authority) | `SessionModel` snapshots; `EndpointState::sync_focus`, `pointer_motion`, `pointer_button`; configure serial binding in the xdg-surface adapter | `two_mapped_windows_are_one_domain_fact_with_switchable_focus`, `snapshots_report_same_domain_window_facts`, `geometry_and_input_region_facts_are_reported_from_the_model`, `invalid_configure_ack_does_not_map_window`, `absent_configure_ack_keeps_window_unmapped` |
| C-5 (process life cycle, bounded startup, readiness) | `startup::StartupEnv`, `startup::read_credential`, `startup::write_ready`, `app::App::start`, `app::App::step`, `app::App::run` | `crates/luwe-compositor/src/startup_tests.rs`; `readiness_follows_listening_endpoint_and_producer_connection`, `rejected_producer_leaves_no_readiness_and_no_socket`, `producer_revocation_closes_admission_and_invalidates_readiness` |
| C-90 (producer admission) | `app::App::start` uses `seatloom_sdk::Client::connect` with the session credential; revocation consumes `EventKind::Revoked`; no self-issued endpoint, path or uid permission | `readiness_follows_listening_endpoint_and_producer_connection`, `rejected_producer_leaves_no_readiness_and_no_socket`, `producer_revocation_closes_admission_and_invalidates_readiness` |
| AC-1 / AC-2 (stage-1 slice) | endpoint isolation, generation-scoped identities, same-uid wrong-login rejection, single model and focus/hit routing | the endpoint, admission and startup tests above |
| M-3 / C-3 (direct Domain submission, Buffer compatibility entry) | `compositor_output::frame::plan_frame`, `compositor_output::output::{OutputState, OutputSet}`, `compositor_output::Producer`, `app::App::service_outputs`, `app::App::submit_domain_frame` | `crates/compositor-output/src/frame_tests.rs`; `crates/compositor-output/src/output_tests.rs`: `known_source_pixels_map_into_the_submitted_storage`, `storage_is_not_reusable_until_the_completing_receipt`, `a_newer_frame_replaces_the_pending_candidate_and_returns_its_storage`; `crates/luwe-compositor/src/session_tests.rs`: `a_domain_frame_settles_in_protocol_order_and_is_not_reused_early` |
| C-3 / C-101–C-106 (tier admission; no unproven tier) | `compositor_output::tier::{Announced, SubmissionTier, TierRefusal}`; `OutputTarget::select` checks the negotiated Buffer tier | `crates/compositor-output/src/tier_tests.rs`: `buffer_is_the_only_usable_mode`, `candidate_modes_fall_back_to_buffer_and_are_refused_when_required`, `an_announced_candidate_mode_is_still_not_representable`, `hardware_paths_without_evidence_are_refused_with_stable_reasons`; `output_tests.rs`: `an_output_without_the_buffer_tier_is_refused_with_a_stable_reason` |
| C-12 (protocol receipts are not physical presentation; generation-bound results) | `compositor_output::ledger::{ReceiptLedger, Settlement, ReceiptError}`; `OutputState::observe`; `DIAGNOSTIC_CODES` | `crates/compositor-output/src/ledger_tests.rs`: `a_frame_settles_only_after_its_last_reader_ticket`, `a_receipt_from_an_earlier_generation_only_settles_its_own_tickets`, `a_quarantined_ticket_never_makes_storage_reusable`; `output_tests.rs`: `a_receipt_from_another_generation_does_not_touch_this_one`, `diagnostics_never_claim_a_device_or_physical_commit` |
| C-91 / C-10 (complete frame fields, full-buffer damage, two-frame queue, no premature reuse) | `frame::{plan_frame, DomainFrame}`; `queue::{OutputQueue, Offer}`; `OutputState::service` | `frame_tests.rs`: `the_frame_declares_every_field_of_the_target`, `only_the_verified_sync_type_is_selected`; `session_tests.rs`: `a_domain_frame_settles_in_protocol_order_and_is_not_reused_early` (second local update accepted by the mirrored damage validator); `output_tests.rs`: `a_discarded_frame_promotes_its_pending_frame_only_after_the_completing_ticket`, `frame_numbers_increase_across_outputs_and_snapshots_of_one_connection`; `queue_tests.rs`; `output_tests.rs`: `storage_is_not_reusable_until_the_completing_receipt`, `a_newer_frame_replaces_the_pending_candidate_and_returns_its_storage`, `a_quarantined_source_is_never_reused_and_pressure_is_visible` |
| C-90 / C-91 (revocation and termination boundary) | `OutputState::revoke`, `OutputSet::revoke`, `app::App::route_sdk_events` (`Revoked`, `OutputsChanged`, `CapabilitiesChanged`) | `output_tests.rs`: `revocation_refuses_new_frames_and_keeps_unsettled_tickets`, `an_invalidated_output_is_retired_and_keeps_settling_while_a_new_snapshot_submits`; `session_tests.rs`: `revocation_refuses_the_next_frame_and_keeps_the_ticket_unsettled`, `the_neighbour_domain_keeps_submitting_after_one_is_terminated`; `output_tests.rs`: `revocation_before_discovery_refuses_and_queries_nothing`, `revocation_after_a_snapshot_was_invalidated_is_still_refused` |
| C-91 / C-10 (connection-scoped frame numbers, bounded retirement, confirmed rejection) | `FrameIds` in `compositor_output::output`; `OutputState::{retire, release_retired, drained}`; `ReceiptLedger::{track_release, forget}`; `Producer::release` | `output_tests.rs::frame_numbers_increase_across_outputs_and_snapshots_of_one_connection`, `a_retired_snapshot_settles_old_tickets_without_submitting_its_pending_frame`, `the_connection_bounds_registrations_across_generations`, `the_connection_rotates_its_last_registration_for_a_starved_output`, `a_completed_rejection_before_acceptance_returns_both_storage_slots`, `settled_requests_and_registrations_stay_bounded_over_many_frames`, `a_failed_promotion_never_blocks_the_previous_request`, `a_retired_snapshot_retries_the_last_tickets_release_that_never_left`, `a_release_that_never_left_the_process_is_retried_and_never_lost`, `a_retryable_release_rejection_is_retried_instead_of_staying_stuck`, `a_permanent_release_rejection_keeps_the_registration_without_resending`, `a_late_receipt_from_a_retired_generation_only_settles_its_own_ticket` |
| M-3 / C-3 (actual Domain image, not a stand-in) | `compositor-wayland` shm capture (`capture_source`, `FrameSources`); `compositor_output::raster::compose`; `OutputState::read_buffer` for verification | `raster_tests.rs` (premultiplied ARGB source-over); `endpoint_tests.rs::a_commit_without_attach_keeps_the_captured_pixels`; `output_tests.rs::known_source_pixels_map_into_the_submitted_storage`, `a_frame_that_cannot_be_composed_is_refused_before_anything_is_registered`, `a_scaled_surface_is_refused_instead_of_submitting_a_wrong_image`; `frame_tests.rs::only_a_linear_format_the_cpu_path_allocates_is_selected` |
| C-3 / C-90 (effective negotiated set, visible refusal) | `OutputSet::{set_negotiated, discover}`; `App::route_sdk_events` refresh; `App::{output_diagnostics, report_output_diagnostics}` | `tier_tests.rs::candidate_tiers_never_fall_back_when_the_buffer_tier_is_unavailable`; `output_tests.rs::an_output_without_the_buffer_tier_in_the_current_set_is_refused`; `session_tests.rs::a_capability_withdrawal_after_a_valid_handshake_refuses_new_frames` |
| AC-3 / AC-4 (stage-2 slice) | revoked frame refusal through the production entry, source storage not reusable before settlement, old-generation receipts only settle old tickets, no KMS/physical wording in receipts or diagnostics | the output, ledger and session tests above |

## Explicitly out of scope for this stage

- X11 source adaptation and `libxserver` hosting.
- Render backends (window pixel composition, sync-file acquire fences) and
  window effects; the current frame content is the declared stand-in above.
- Scene / Render Graph / restricted Shader submission and `sl_effect_register`;
  those tiers remain refused with stable reasons.
- Opening DRM/KMS devices or taking KMS master; frames never traverse the
  session supervisor.
- Platform assets (agents, skills, MCP configuration) are not stored here.

## Unverified in CI

- The test against a live `seatloomd` deployment and a real login/session
  supervisor is not part of this repository's CI; the wire-protocol fake peer
  covers the producer handshake, output/capability discovery, buffer
  registration, frame submission and ordered receipts, and `weston-simple-shm`
  covers a real libwayland client when installed.
- GPU render targets, DMA-BUF import and sync-file acquire fences are not
  exercised; only the declared CPU Buffer stand-in is submitted.
- No CI job opens DRM/KMS, selects physical output paths or checks physical
  presentation.
