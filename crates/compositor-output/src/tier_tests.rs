use super::*;
use seatloom_protocol::{EffectRef, Format, Rect};

fn view() -> OutputView {
    OutputView {
        alias: "primary".to_string(),
        output_id: 1,
        output_generation: 1,
        width: 640,
        height: 480,
        logical: Rect {
            x: 0,
            y: 0,
            width: 640,
            height: 480,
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

fn caps(modes: &[&str]) -> Capabilities {
    Capabilities {
        output_id: 1,
        output_generation: 1,
        capability_generation: 1,
        formats: vec![Format {
            fourcc: 0x3432_5258,
            modifier: 0,
        }],
        sync_types: vec![1],
        modes: modes.iter().map(|mode| mode.to_string()).collect(),
        budget: 0,
        effects: Vec::new(),
        capabilities: vec!["buffer.v1".to_string()],
        negotiated_generation: 1,
    }
}

fn announced() -> Announced {
    Announced::new(
        &[BUFFER_CAPABILITY.to_string(), INPUT_CAPABILITY.to_string()],
        &view(),
        &caps(&[BUFFER_MODE]),
    )
}

#[test]
fn buffer_is_the_only_usable_mode() {
    let surface = announced();
    assert_eq!(surface.usable_modes(), ["buffer"]);
    assert_eq!(
        surface.admit(SubmissionTier::Buffer, true),
        TierAdmission::Admitted
    );
}

#[test]
fn candidate_modes_fall_back_to_buffer_and_are_refused_when_required() {
    let surface = announced();
    for tier in [
        SubmissionTier::Scene,
        SubmissionTier::RenderGraph,
        SubmissionTier::RestrictedShader,
    ] {
        assert_eq!(
            surface.admit(tier, false),
            TierAdmission::FallbackToBuffer(TierRefusal::NotAnnounced),
            "{tier:?} must fall back to the announced Buffer path"
        );
        assert_eq!(
            surface.admit(tier, true),
            TierAdmission::Refused(TierRefusal::NotAnnounced),
            "{tier:?} must not be reported as available"
        );
    }
}

#[test]
fn an_announced_candidate_mode_is_still_not_representable() {
    let surface = Announced::new(
        &[
            BUFFER_CAPABILITY.to_string(),
            SCENE_CAPABILITY.to_string(),
            GRAPH_CAPABILITY.to_string(),
            SHADER_CAPABILITY.to_string(),
        ],
        &view(),
        &caps(&[BUFFER_MODE, SCENE_MODE, GRAPH_MODE, SHADER_MODE]),
    );
    for tier in [
        SubmissionTier::Scene,
        SubmissionTier::RenderGraph,
        SubmissionTier::RestrictedShader,
    ] {
        assert_eq!(
            surface.admit(tier, false),
            TierAdmission::FallbackToBuffer(TierRefusal::NotRepresentable),
            "{tier:?} has no wire message, so announcing it must not make it usable"
        );
    }
    assert_eq!(
        surface.usable_modes(),
        ["buffer"],
        "candidate modes are never advertised as usable"
    );
}

#[test]
fn hardware_paths_without_evidence_are_refused_with_stable_reasons() {
    let surface = announced();
    for tier in [
        SubmissionTier::X11Dri3,
        SubmissionTier::X11Glx,
        SubmissionTier::GuestWindowExport,
        SubmissionTier::SecondSeat,
    ] {
        assert_eq!(
            surface.admit(tier, false),
            TierAdmission::Refused(TierRefusal::NotRepresentable)
        );
        assert_eq!(TierRefusal::NotRepresentable.code(), "not_representable");
    }
    assert_eq!(
        surface.admit(SubmissionTier::CrossGpuZeroCopy, false),
        TierAdmission::FallbackToBuffer(TierRefusal::UnverifiedCopy)
    );
    assert_eq!(
        surface.admit(SubmissionTier::CrossGpuZeroCopy, true),
        TierAdmission::Refused(TierRefusal::UnverifiedCopy)
    );
    assert_eq!(TierRefusal::UnverifiedCopy.code(), "unverified_copy");
}

#[test]
fn a_buffer_mode_that_was_not_negotiated_is_refused() {
    let surface = Announced::new(&[], &view(), &caps(&[BUFFER_MODE]));
    assert_eq!(
        surface.admit(SubmissionTier::Buffer, true),
        TierAdmission::Refused(TierRefusal::NotAnnounced)
    );
    assert!(surface.usable_modes().is_empty());

    let no_mode = Announced::new(&[BUFFER_CAPABILITY.to_string()], &view(), &caps(&[]));
    assert_eq!(
        no_mode.admit(SubmissionTier::Buffer, true),
        TierAdmission::Refused(TierRefusal::NotAnnounced)
    );
}

#[test]
fn an_import_outside_the_snapshot_is_refused() {
    let capabilities = caps(&[BUFFER_MODE]);
    assert_eq!(
        announced().admit_import(
            &capabilities.formats,
            &capabilities.sync_types,
            0x3432_5258,
            0,
            1
        ),
        Ok(())
    );
    assert_eq!(
        announced().admit_import(
            &capabilities.formats,
            &capabilities.sync_types,
            0x3231_564e,
            0,
            1
        ),
        Err(TierRefusal::NotAnnounced)
    );
    assert_eq!(
        announced().admit_import(
            &capabilities.formats,
            &capabilities.sync_types,
            0x3432_5258,
            2,
            1
        ),
        Err(TierRefusal::NotAnnounced),
        "a modifier the snapshot does not carry is not a verified import"
    );
    assert_eq!(
        announced().admit_import(
            &capabilities.formats,
            &capabilities.sync_types,
            0x3432_5258,
            0,
            2
        ),
        Err(TierRefusal::NotAnnounced)
    );
}

#[test]
fn candidate_tiers_never_fall_back_when_the_buffer_tier_is_unavailable() {
    let surface = Announced::new(&["input.v1".to_string()], &view(), &caps(&[BUFFER_MODE]));
    for tier in [
        SubmissionTier::Scene,
        SubmissionTier::RenderGraph,
        SubmissionTier::RestrictedShader,
        SubmissionTier::CrossGpuZeroCopy,
    ] {
        assert!(
            matches!(surface.admit(tier, false), TierAdmission::Refused(_)),
            "{tier:?} must not claim a fallback the connection does not announce"
        );
    }
    assert_eq!(
        surface.admit(SubmissionTier::Buffer, true),
        TierAdmission::Refused(TierRefusal::NotAnnounced)
    );
}
