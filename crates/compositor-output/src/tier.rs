//! Submission-tier admission for one authorized output.
//!
//! The producer protocol currently announces exactly one submission mode: one
//! complete producer-owned Buffer per frame. Scene, Render Graph and the
//! restricted Shader sub-capability are candidate clauses with no wire
//! message, and the acceleration tiers have no evidence on this surface. Each
//! of them gets a stable refusal instead of an implied fallback, so the
//! compositor never advertises a tier it cannot represent.

use std::fmt;

use seatloom_protocol::{Capabilities, Format, OutputView};

pub const BUFFER_CAPABILITY: &str = "buffer.v1";
pub const INPUT_CAPABILITY: &str = "input.v1";
pub const SCENE_CAPABILITY: &str = "scene.v1";
pub const GRAPH_CAPABILITY: &str = "graph.v1";
pub const SHADER_CAPABILITY: &str = "shader.v1";
pub const BUFFER_MODE: &str = "buffer";
pub const SCENE_MODE: &str = "scene";
pub const GRAPH_MODE: &str = "graph";
pub const SHADER_MODE: &str = "shader";

/// A submission or acceleration tier this compositor can be asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubmissionTier {
    /// One complete producer-owned image of the Domain output.
    Buffer,
    /// Restricted Scene snapshot (candidate clause, no wire message yet).
    Scene,
    /// Render Graph execution (candidate clause, no wire message yet).
    RenderGraph,
    /// Restricted Shader effect (candidate clause, no wire message yet).
    RestrictedShader,
    /// X11 DRI3 accelerated drawable.
    X11Dri3,
    /// X11 GLX accelerated drawable.
    X11Glx,
    /// Zero-copy import of a buffer that lives on another GPU.
    CrossGpuZeroCopy,
    /// Per-window export of a guest (VM or remote) window.
    GuestWindowExport,
    /// An output that belongs to a second Seat.
    SecondSeat,
}

impl SubmissionTier {
    pub fn label(self) -> &'static str {
        match self {
            SubmissionTier::Buffer => "buffer",
            SubmissionTier::Scene => "scene",
            SubmissionTier::RenderGraph => "graph",
            SubmissionTier::RestrictedShader => "shader",
            SubmissionTier::X11Dri3 => "x11_dri3",
            SubmissionTier::X11Glx => "x11_glx",
            SubmissionTier::CrossGpuZeroCopy => "cross_gpu_zero_copy",
            SubmissionTier::GuestWindowExport => "guest_window_export",
            SubmissionTier::SecondSeat => "second_seat",
        }
    }

    fn capability(self) -> Option<&'static str> {
        match self {
            SubmissionTier::Buffer => Some(BUFFER_CAPABILITY),
            SubmissionTier::Scene => Some(SCENE_CAPABILITY),
            SubmissionTier::RenderGraph => Some(GRAPH_CAPABILITY),
            SubmissionTier::RestrictedShader => Some(SHADER_CAPABILITY),
            SubmissionTier::X11Dri3
            | SubmissionTier::X11Glx
            | SubmissionTier::CrossGpuZeroCopy
            | SubmissionTier::GuestWindowExport
            | SubmissionTier::SecondSeat => None,
        }
    }

    fn mode(self) -> Option<&'static str> {
        match self {
            SubmissionTier::Buffer => Some(BUFFER_MODE),
            SubmissionTier::Scene => Some(SCENE_MODE),
            SubmissionTier::RenderGraph => Some(GRAPH_MODE),
            SubmissionTier::RestrictedShader => Some(SHADER_MODE),
            SubmissionTier::X11Dri3
            | SubmissionTier::X11Glx
            | SubmissionTier::CrossGpuZeroCopy
            | SubmissionTier::GuestWindowExport
            | SubmissionTier::SecondSeat => None,
        }
    }
}

/// Stable reason a tier was refused or demoted to the announced Buffer path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TierRefusal {
    /// The connection or output snapshot does not announce this tier.
    NotAnnounced,
    /// The server announces the tier but the protocol has no message for it,
    /// so this compositor cannot express it without inventing a wire contract.
    NotRepresentable,
    /// The path needs an import or copy with no evidence on this surface.
    UnverifiedCopy,
    /// The snapshot lacks a field the frame must declare; nothing is inferred.
    IncompleteSnapshot,
}

impl TierRefusal {
    pub fn code(self) -> &'static str {
        match self {
            TierRefusal::NotAnnounced => "not_announced",
            TierRefusal::NotRepresentable => "not_representable",
            TierRefusal::UnverifiedCopy => "unverified_copy",
            TierRefusal::IncompleteSnapshot => "incomplete_snapshot",
        }
    }
}

impl fmt::Display for TierRefusal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.code())
    }
}

impl std::error::Error for TierRefusal {}

/// What this compositor does with a requested tier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TierAdmission {
    /// Announced and implemented by this compositor.
    Admitted,
    /// Refused; the announced complete-Buffer path is used instead.
    FallbackToBuffer(TierRefusal),
    /// Refused with no usable alternative.
    Refused(TierRefusal),
}

/// The capability surface one connection and one output generation announce.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Announced {
    capabilities: Vec<String>,
    modes: Vec<String>,
}

impl Announced {
    pub fn new(negotiated: &[String], _view: &OutputView, capabilities: &Capabilities) -> Self {
        Announced {
            capabilities: negotiated.to_vec(),
            modes: capabilities.modes.clone(),
        }
    }

    /// A tier is announced only when the connection negotiated its capability
    /// and the output snapshot lists its mode; neither half is inferred.
    pub fn announces(&self, tier: SubmissionTier) -> bool {
        let (Some(capability), Some(mode)) = (tier.capability(), tier.mode()) else {
            return false;
        };
        self.capabilities.iter().any(|value| value == capability)
            && self.modes.iter().any(|value| value == mode)
    }

    /// Modes this compositor can actually use on the output. Candidate modes
    /// are never listed even when a peer starts advertising them.
    pub fn usable_modes(&self) -> Vec<&'static str> {
        if self.announces(SubmissionTier::Buffer) {
            vec![BUFFER_MODE]
        } else {
            Vec::new()
        }
    }

    /// Decide a tier. `required` means the caller cannot continue without it,
    /// so the only honest outcome is a refusal; otherwise the compositor falls
    /// back to the announced Buffer path.
    pub fn admit(&self, tier: SubmissionTier, required: bool) -> TierAdmission {
        let buffer_ok = self.announces(SubmissionTier::Buffer);
        match tier {
            SubmissionTier::Buffer => {
                if buffer_ok {
                    TierAdmission::Admitted
                } else {
                    TierAdmission::Refused(TierRefusal::NotAnnounced)
                }
            }
            SubmissionTier::Scene
            | SubmissionTier::RenderGraph
            | SubmissionTier::RestrictedShader => {
                let refusal = if self.announces(tier) {
                    TierRefusal::NotRepresentable
                } else {
                    TierRefusal::NotAnnounced
                };
                if required || !buffer_ok {
                    // Nothing to fall back to when the Buffer tier itself is
                    // not announced by the current effective set.
                    TierAdmission::Refused(refusal)
                } else {
                    TierAdmission::FallbackToBuffer(refusal)
                }
            }
            SubmissionTier::X11Dri3
            | SubmissionTier::X11Glx
            | SubmissionTier::GuestWindowExport
            | SubmissionTier::SecondSeat => TierAdmission::Refused(TierRefusal::NotRepresentable),
            SubmissionTier::CrossGpuZeroCopy => {
                if required || !buffer_ok {
                    TierAdmission::Refused(TierRefusal::UnverifiedCopy)
                } else {
                    TierAdmission::FallbackToBuffer(TierRefusal::UnverifiedCopy)
                }
            }
        }
    }

    /// Check an import against the output's advertised formats and sync types
    /// before a descriptor is sent. A format, modifier or sync type the
    /// snapshot does not carry never reaches the server as a guess.
    pub fn admit_import(
        &self,
        formats: &[Format],
        sync_types: &[u16],
        fourcc: u32,
        modifier: u64,
        sync_type: u16,
    ) -> Result<(), TierRefusal> {
        let format_ok = formats
            .iter()
            .any(|format| format.fourcc == fourcc && format.modifier == modifier);
        if format_ok && sync_types.contains(&sync_type) {
            Ok(())
        } else {
            Err(TierRefusal::NotAnnounced)
        }
    }
}

#[cfg(test)]
#[path = "tier_tests.rs"]
mod tests;
