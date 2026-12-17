//! Frame assembly from the domain's window tree.
//!
//! A Domain frame is one complete producer-owned image of an authorized
//! output: its size, format, plane layout, colour description, damage and the
//! capability generation it was assembled against. Nothing here defaults a
//! field the snapshot does not carry, and nothing infers a format the snapshot
//! did not announce: an incomplete snapshot is a refusal, not a guess.
//!
//! The frozen server validates damage as non-overlapping rectangles whose area
//! sums to the whole buffer and answers anything else with `ResyncRequired`,
//! without an accepted-frame exemption. Every frame therefore declares the full
//! output: a partial delta cannot be proven to that validator.

use seatloom_protocol::{BufferDescriptor, Capabilities, Format, OutputView, PlaneDesc, Rect};
use thiserror::Error;

/// `DRM_FORMAT_ARGB8888`, the compositor's alpha-capable fallback format.
pub const FOURCC_ARGB8888: u32 = 0x3432_5241;
/// `DRM_FORMAT_XRGB8888`, the compositor's opaque format. The Domain image is
/// a complete opaque desktop, so this is preferred when announced.
pub const FOURCC_XRGB8888: u32 = 0x3432_5258;
/// The only sync type the CPU path can present: an explicit ready descriptor,
/// as used by the reference producer.
pub const SYNC_TYPE_FILE: u16 = 1;

const BYTES_PER_PIXEL: u32 = 4;
#[derive(Debug, Error, PartialEq, Eq)]
pub enum FrameError {
    #[error("output snapshot carries no {field}; nothing is defaulted")]
    IncompleteSnapshot { field: &'static str },
    #[error("no announced buffer format this compositor can import")]
    UnsupportedFormat,
    #[error("capability snapshot does not belong to the queried output generation")]
    SnapshotMismatch,
    #[error("the announced sync types do not include the one this path verifies")]
    UnsupportedSync,
    #[error("output size is not representable")]
    UnrepresentableSize,
    #[error("the connection did not negotiate the buffer submission tier")]
    BufferTierNotAnnounced,
}

impl FrameError {
    /// Stable reason code for diagnostics and operator-facing output.
    pub fn code(&self) -> &'static str {
        match self {
            FrameError::IncompleteSnapshot { .. } => "incomplete_snapshot",
            FrameError::UnsupportedFormat => "unsupported_format",
            FrameError::SnapshotMismatch => "snapshot_mismatch",
            FrameError::UnsupportedSync => "unsupported_sync",
            FrameError::UnrepresentableSize => "unrepresentable_size",
            FrameError::BufferTierNotAnnounced => "not_announced",
        }
    }
}

/// One authorized output and the values a frame must repeat.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputTarget {
    pub output_id: u64,
    pub output_generation: u32,
    pub capability_generation: u32,
    pub layout_generation: u32,
    pub width: u32,
    pub height: u32,
    pub fourcc: u32,
    pub modifier: u64,
    pub stride: u32,
    pub sync_type: u16,
    pub color_space: String,
    pub transfer_function: String,
    pub transform: u16,
}

impl OutputTarget {
    /// Bind a frame target to the snapshot it was queried with.
    ///
    /// The format is chosen only from the announced set: an alpha-capable
    /// format first, then the opaque one, so the compositor never imports a
    /// format the output did not list. Colour, sync and transform values are
    /// taken from the snapshot; a missing one refuses the frame.
    pub fn select(
        view: &OutputView,
        capabilities: &Capabilities,
        negotiated: &[String],
    ) -> Result<Self, FrameError> {
        let announced = crate::tier::Announced::new(negotiated, view, capabilities);
        if announced.admit(crate::tier::SubmissionTier::Buffer, true)
            != crate::tier::TierAdmission::Admitted
        {
            return Err(FrameError::BufferTierNotAnnounced);
        }
        if capabilities.output_id != view.output_id
            || capabilities.output_generation != view.output_generation
        {
            return Err(FrameError::SnapshotMismatch);
        }
        if view.width == 0 || view.height == 0 {
            return Err(FrameError::IncompleteSnapshot { field: "size" });
        }
        let stride = view
            .width
            .checked_mul(BYTES_PER_PIXEL)
            .ok_or(FrameError::UnrepresentableSize)?;
        let format = select_format(&capabilities.formats)?;
        // Only a sync type this path actually drives is accepted; taking the
        // first announced value could claim a fence kind the ready descriptor
        // is not.
        if capabilities.sync_types.is_empty() {
            return Err(FrameError::IncompleteSnapshot { field: "sync_type" });
        }
        if !capabilities.sync_types.contains(&SYNC_TYPE_FILE) {
            return Err(FrameError::UnsupportedSync);
        }
        let sync_type = SYNC_TYPE_FILE;
        let color_space =
            view.color_spaces
                .first()
                .cloned()
                .ok_or(FrameError::IncompleteSnapshot {
                    field: "color_space",
                })?;
        let transfer_function =
            view.transfer_functions
                .first()
                .cloned()
                .ok_or(FrameError::IncompleteSnapshot {
                    field: "transfer_function",
                })?;
        Ok(OutputTarget {
            output_id: view.output_id,
            output_generation: view.output_generation,
            capability_generation: capabilities.capability_generation,
            layout_generation: view.layout_generation,
            width: view.width,
            height: view.height,
            fourcc: format.fourcc,
            modifier: format.modifier,
            stride,
            sync_type,
            color_space,
            transfer_function,
            transform: view.transform,
        })
    }

    pub fn output_rect(&self) -> Rect {
        Rect {
            x: 0,
            y: 0,
            width: self.width as i32,
            height: self.height as i32,
        }
    }

    /// Bytes of pixel storage one frame of this target needs.
    pub fn storage_len(&self) -> u64 {
        u64::from(self.stride) * u64::from(self.height)
    }
}

fn select_format(formats: &[Format]) -> Result<Format, FrameError> {
    // The CPU path allocates one tightly packed, linear plane. A modifier this
    // path does not create would make the descriptor describe storage the
    // frame does not have, so it is refused rather than copied through.
    for fourcc in [FOURCC_XRGB8888, FOURCC_ARGB8888] {
        if let Some(format) = formats
            .iter()
            .find(|format| format.fourcc == fourcc && format.modifier == 0)
        {
            return Ok(format.clone());
        }
    }
    Err(FrameError::UnsupportedFormat)
}

/// A complete Domain frame, ready to register and submit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DomainFrame {
    pub output_id: u64,
    pub output_generation: u32,
    pub capability_generation: u32,
    pub width: u32,
    pub height: u32,
    pub fourcc: u32,
    pub modifier: u64,
    pub stride: u32,
    pub color_space: String,
    pub transfer_function: String,
    pub transform: u16,
    pub content_revision: u64,
}

impl DomainFrame {
    /// Buffer registration descriptor for this frame's storage.
    pub fn descriptor(&self, sync_type: u16) -> BufferDescriptor {
        BufferDescriptor {
            width: self.width,
            height: self.height,
            fourcc: self.fourcc,
            modifier: self.modifier,
            planes: vec![PlaneDesc {
                fd_slot: 0,
                offset: 0,
                stride: self.stride,
            }],
            sync_type,
        }
    }

    pub fn storage_len(&self) -> u64 {
        u64::from(self.stride) * u64::from(self.height)
    }
}

/// Assemble the complete frame that brings the output up to date.
///
/// The frame always covers the whole buffer because the server accepts no
/// smaller damage set; the composed storage is rewritten before submission.
pub fn plan_frame(target: &OutputTarget, content_revision: u64) -> DomainFrame {
    DomainFrame {
        output_id: target.output_id,
        output_generation: target.output_generation,
        capability_generation: target.capability_generation,
        width: target.width,
        height: target.height,
        fourcc: target.fourcc,
        modifier: target.modifier,
        stride: target.stride,
        color_space: target.color_space.clone(),
        transfer_function: target.transfer_function.clone(),
        transform: target.transform,
        content_revision,
    }
}

#[cfg(test)]
#[path = "frame_tests.rs"]
mod tests;
