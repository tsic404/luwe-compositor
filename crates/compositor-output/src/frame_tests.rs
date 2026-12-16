use super::*;

fn view(width: u32, height: u32, layout_generation: u32) -> OutputView {
    OutputView {
        alias: "primary".to_string(),
        output_id: 9,
        output_generation: 3,
        width,
        height,
        logical: Rect {
            x: 0,
            y: 0,
            width: width as i32,
            height: height as i32,
        },
        scale_num: 1,
        scale_den: 1,
        transform: 0,
        color_formats: vec!["rgb".to_string()],
        color_spaces: vec!["srgb".to_string()],
        transfer_functions: vec!["srgb".to_string()],
        refresh_min_mhz: 0,
        refresh_max_mhz: 0,
        layout_generation,
        effects: Vec::new(),
    }
}

fn caps() -> Capabilities {
    Capabilities {
        output_id: 9,
        output_generation: 3,
        capability_generation: 4,
        formats: vec![
            Format {
                fourcc: FOURCC_XRGB8888,
                modifier: 0,
            },
            Format {
                fourcc: FOURCC_ARGB8888,
                modifier: 0,
            },
        ],
        sync_types: vec![1],
        modes: vec!["buffer".to_string()],
        budget: 0,
        effects: Vec::new(),
        capabilities: vec!["buffer.v1".to_string()],
        negotiated_generation: 1,
    }
}

fn negotiated() -> Vec<String> {
    vec!["buffer.v1".to_string(), "input.v1".to_string()]
}

fn target() -> OutputTarget {
    OutputTarget::select(&view(800, 600, 1), &caps(), &negotiated()).expect("target")
}

#[test]
fn the_frame_declares_every_field_of_the_target() {
    let target = target();
    let frame = plan_frame(&target, 7);
    assert_eq!(frame.output_id, 9);
    assert_eq!(frame.output_generation, 3);
    assert_eq!(frame.capability_generation, 4);
    assert_eq!(frame.width, 800);
    assert_eq!(frame.height, 600);
    // The announced opaque format is chosen, never a default.
    assert_eq!(frame.fourcc, FOURCC_XRGB8888);
    assert_eq!(frame.stride, 3200);
    assert_eq!(frame.color_space, "srgb");
    assert_eq!(frame.transfer_function, "srgb");
    assert_eq!(frame.content_revision, 7);
    assert_eq!(frame.storage_len(), 3200 * 600);
    let descriptor = frame.descriptor(target.sync_type);
    assert_eq!(descriptor.width, 800);
    assert_eq!(descriptor.height, 600);
    assert_eq!(descriptor.planes.len(), 1);
    assert_eq!(descriptor.planes[0].stride, 3200);
    assert_eq!(descriptor.planes[0].offset, 0);
    assert_eq!(descriptor.sync_type, 1);
}

#[test]
fn only_a_linear_format_the_cpu_path_allocates_is_selected() {
    let mut only_tiled = caps();
    only_tiled.formats = vec![
        Format {
            fourcc: FOURCC_ARGB8888,
            modifier: 2,
        },
        Format {
            fourcc: FOURCC_XRGB8888,
            modifier: 2,
        },
    ];
    assert_eq!(
        OutputTarget::select(&view(800, 600, 1), &only_tiled, &negotiated()),
        Err(FrameError::UnsupportedFormat),
        "a modifier the storage does not use must not be declared"
    );

    let mut mixed = caps();
    mixed.formats = vec![
        Format {
            fourcc: FOURCC_ARGB8888,
            modifier: 2,
        },
        Format {
            fourcc: FOURCC_XRGB8888,
            modifier: 0,
        },
    ];
    let target = OutputTarget::select(&view(800, 600, 1), &mixed, &negotiated()).expect("target");
    assert_eq!(target.fourcc, FOURCC_XRGB8888);
    assert_eq!(target.modifier, 0);
}

#[test]
fn target_selection_refuses_snapshots_with_missing_fields() {
    assert_eq!(
        OutputTarget::select(&view(800, 600, 1), &caps(), &negotiated())
            .map(|target| target.fourcc),
        Ok(FOURCC_XRGB8888)
    );

    let mut no_format = caps();
    no_format.formats.clear();
    assert_eq!(
        OutputTarget::select(&view(800, 600, 1), &no_format, &negotiated()),
        Err(FrameError::UnsupportedFormat)
    );

    let mut no_sync = caps();
    no_sync.sync_types.clear();
    assert_eq!(
        OutputTarget::select(&view(800, 600, 1), &no_sync, &negotiated()),
        Err(FrameError::IncompleteSnapshot { field: "sync_type" })
    );

    let mut no_colour = view(800, 600, 1);
    no_colour.color_spaces.clear();
    assert_eq!(
        OutputTarget::select(&no_colour, &caps(), &negotiated()),
        Err(FrameError::IncompleteSnapshot {
            field: "color_space"
        })
    );

    let mut no_transfer = view(800, 600, 1);
    no_transfer.transfer_functions.clear();
    assert_eq!(
        OutputTarget::select(&no_transfer, &caps(), &negotiated()),
        Err(FrameError::IncompleteSnapshot {
            field: "transfer_function"
        })
    );

    let mismatched = Capabilities {
        output_generation: 99,
        ..caps()
    };
    assert_eq!(
        OutputTarget::select(&view(800, 600, 1), &mismatched, &negotiated()),
        Err(FrameError::SnapshotMismatch)
    );
}

#[test]
fn only_the_verified_sync_type_is_selected() {
    let mut unsupported = caps();
    unsupported.sync_types = vec![2];
    assert_eq!(
        OutputTarget::select(&view(800, 600, 1), &unsupported, &negotiated()),
        Err(FrameError::UnsupportedSync)
    );

    let mut mixed = caps();
    mixed.sync_types = vec![2, 1];
    let target = OutputTarget::select(&view(800, 600, 1), &mixed, &negotiated()).expect("target");
    assert_eq!(target.sync_type, SYNC_TYPE_FILE);
}
