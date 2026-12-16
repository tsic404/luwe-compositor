//! Domain output: complete-frame assembly, tier admission and receipt
//! settlement for one authenticated login.
//!
//! The compositor owns the Domain image and its own read tickets; it submits
//! each frame directly to Seatloom and settles the protocol receipts in order.
//! It never reports a receipt as a physical presentation, never reuses a
//! source before its settlement, and never uses a tier the connection has not
//! announced.

pub mod frame;
pub mod ledger;
pub mod output;
pub mod queue;
pub mod raster;
pub mod tier;

pub use frame::{
    plan_frame, DomainFrame, FrameError, OutputTarget, FOURCC_ARGB8888, FOURCC_XRGB8888,
};
pub use ledger::{Observed, ReceiptError, ReceiptLedger, Release, Settlement, SubmitIds, Terminal};
pub use output::{
    Diagnostic, FrameIds, OutputBlocker, OutputError, OutputSet, OutputState, Producer,
    DIAGNOSTIC_CODES,
};
pub use queue::{InFlight, Offer, OutputQueue, Queued};
pub use raster::{compose, RasterError, BACKGROUND};
pub use tier::{
    Announced, SubmissionTier, TierAdmission, TierRefusal, BUFFER_CAPABILITY, BUFFER_MODE,
    GRAPH_CAPABILITY, INPUT_CAPABILITY, SCENE_CAPABILITY, SHADER_CAPABILITY,
};
