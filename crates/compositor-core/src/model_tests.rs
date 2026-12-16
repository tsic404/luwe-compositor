use super::*;

const BUFFER: BufferInfo = BufferInfo {
    width: 64,
    height: 48,
    stride: 256,
    format: 0x3432_5258,
};

struct Fixture {
    model: SessionModel,
    client: ClientId,
}

impl Fixture {
    fn new(endpoint_generation: u64) -> Self {
        let mut model = SessionModel::new(endpoint_generation);
        let client = model.begin_client(1, 1000);
        Fixture { model, client }
    }

    fn mapped_window(&mut self, app_id: &str, origin: Point) -> WindowId {
        let surface = self.model.create_surface(self.client).expect("surface");
        let window = self
            .model
            .create_window(surface, None, Some(app_id.to_string()))
            .expect("window");
        self.model.ack_window_configure(window).expect("configure");
        self.model
            .attach_buffer(surface, Some(BUFFER))
            .expect("attach");
        self.model.commit_surface(surface).expect("commit");
        self.model.place_window(window, origin).expect("place");
        window
    }
}

#[test]
fn identities_from_different_endpoint_generations_do_not_collide() {
    let mut first = Fixture::new(1);
    let mut second = Fixture::new(2);
    let first_window = first.mapped_window("first", Point::new(0, 0));
    let second_window = second.mapped_window("second", Point::new(0, 0));

    assert_ne!(first_window, second_window);
    assert!(first.model.window(first_window).is_some());
    assert!(second.model.window(first_window).is_none());
    assert!(!second.model.owns_window(first_window));
    assert_eq!(second_window.endpoint_generation, EndpointGeneration(2));
}

#[test]
fn destroyed_surface_serial_is_not_handed_out_again() {
    let mut fixture = Fixture::new(7);
    let first = fixture
        .model
        .create_surface(fixture.client)
        .expect("surface");
    fixture.model.destroy_surface(first).expect("destroy");
    let second = fixture
        .model
        .create_surface(fixture.client)
        .expect("surface");

    assert_ne!(first, second);
    assert!(fixture.model.surface(first).is_none());
    assert!(fixture.model.surface(second).is_some());
}

#[test]
fn window_maps_only_after_configure_ack_and_buffer_commit() {
    let mut fixture = Fixture::new(1);
    let surface = fixture
        .model
        .create_surface(fixture.client)
        .expect("surface");
    let window = fixture
        .model
        .create_window(surface, None, None)
        .expect("window");

    fixture
        .model
        .attach_buffer(surface, Some(BUFFER))
        .expect("attach");
    let frame = fixture.model.commit_surface(surface).expect("commit");
    assert!(!frame.mapped);
    assert!(!fixture.model.window(window).unwrap().mapped);
    assert_eq!(fixture.model.hit_test(Point::new(10, 10)), None);

    fixture.model.ack_window_configure(window).expect("ack");
    let frame = fixture.model.commit_surface(surface).expect("commit");
    assert!(frame.mapped);
    let snapshot = fixture.model.window(window).unwrap();
    assert!(snapshot.mapped);
    assert_eq!(snapshot.geometry.size(), Size::new(64, 48));
    assert_eq!(fixture.model.keyboard_focus(), Some(window));
}

#[test]
fn committing_null_buffer_unmaps_window_and_keeps_identity() {
    let mut fixture = Fixture::new(1);
    let window = fixture.mapped_window("app", Point::new(100, 100));
    let surface = fixture.model.surface_of_window(window).unwrap();

    fixture
        .model
        .attach_buffer(surface, None)
        .expect("attach null");
    let frame = fixture.model.commit_surface(surface).expect("commit");
    assert!(!frame.mapped);
    let snapshot = fixture.model.window(window).unwrap();
    assert!(!snapshot.mapped);
    assert_eq!(snapshot.geometry.x, 100);
    assert_eq!(snapshot.geometry.y, 100);
    assert_eq!(fixture.model.keyboard_focus(), None);
    assert_eq!(fixture.model.hit_test(Point::new(110, 110)), None);

    fixture
        .model
        .attach_buffer(surface, Some(BUFFER))
        .expect("attach");
    fixture.model.commit_surface(surface).expect("commit");
    assert!(fixture.model.window(window).unwrap().mapped);
    assert_eq!(fixture.model.window(window).unwrap().geometry.x, 100);
}

#[test]
fn hit_test_selects_topmost_window_at_point() {
    let mut fixture = Fixture::new(1);
    let lower = fixture.mapped_window("lower", Point::new(0, 0));
    let upper = fixture.mapped_window("upper", Point::new(32, 32));

    assert_eq!(fixture.model.hit_test(Point::new(10, 10)), Some(lower));
    assert_eq!(fixture.model.hit_test(Point::new(40, 40)), Some(upper));
    assert_eq!(fixture.model.hit_test(Point::new(80, 60)), Some(upper));
    assert_eq!(
        fixture.model.hit_test(Point::new(64, 0)),
        None,
        "outside both windows"
    );
    assert_eq!(fixture.model.hit_test(Point::new(32, 48)), Some(upper));

    fixture.model.raise_window(lower).expect("raise");
    assert_eq!(fixture.model.hit_test(Point::new(40, 40)), Some(lower));
}

#[test]
fn pointer_motion_switches_pointer_focus_between_windows() {
    let mut fixture = Fixture::new(1);
    let first = fixture.mapped_window("first", Point::new(0, 0));
    let second = fixture.mapped_window("second", Point::new(100, 0));

    assert_eq!(fixture.model.pointer_motion(Point::new(5, 5)), Some(first));
    assert_eq!(fixture.model.pointer_focus(), Some(first));
    assert_eq!(
        fixture.model.pointer_motion(Point::new(105, 5)),
        Some(second)
    );
    assert_eq!(fixture.model.pointer_focus(), Some(second));
    assert_eq!(fixture.model.pointer_motion(Point::new(500, 500)), None);
    assert_eq!(fixture.model.pointer_focus(), None);
}

#[test]
fn pointer_press_focuses_and_raises_hit_window() {
    let mut fixture = Fixture::new(1);
    let lower = fixture.mapped_window("lower", Point::new(0, 0));
    let upper = fixture.mapped_window("upper", Point::new(0, 0));
    fixture
        .model
        .place_window(upper, Point::new(0, 0))
        .expect("place");
    assert_eq!(fixture.model.keyboard_focus(), Some(lower));

    assert_eq!(fixture.model.pointer_motion(Point::new(5, 5)), Some(upper));
    assert_eq!(fixture.model.pointer_button(true), Some(upper));
    assert_eq!(fixture.model.keyboard_focus(), Some(upper));
    assert_eq!(fixture.model.stacking_order(), &[lower, upper]);

    fixture.model.raise_window(lower).expect("raise");
    assert_eq!(fixture.model.pointer_button(true), Some(lower));
    assert_eq!(fixture.model.keyboard_focus(), Some(lower));
    assert_eq!(fixture.model.stacking_order(), &[upper, lower]);
}

#[test]
fn click_through_subtracted_input_hole_reaches_lower_window() {
    let mut fixture = Fixture::new(1);
    let lower = fixture.mapped_window("lower", Point::new(0, 0));
    let upper = fixture.mapped_window("upper", Point::new(0, 0));
    let upper_surface = fixture.model.surface_of_window(upper).unwrap();
    let mut region = Region::new();
    region.add(Rect::new(0, 0, 64, 48));
    region.subtract(Rect::new(0, 0, 16, 16));
    fixture
        .model
        .set_input_region(upper_surface, Some(region))
        .expect("region");
    fixture.model.commit_surface(upper_surface).expect("commit");

    assert_eq!(fixture.model.hit_test(Point::new(5, 5)), Some(lower));
    assert_eq!(fixture.model.hit_test(Point::new(20, 5)), Some(upper));
    assert_eq!(fixture.model.hit_test(Point::new(70, 5)), None);
}

#[test]
fn client_disconnect_removes_windows_focus_and_input_routing() {
    let mut fixture = Fixture::new(1);
    let other_client = fixture.model.begin_client(2, 1001);
    let first = fixture.mapped_window("first", Point::new(0, 0));
    let second_surface = fixture.model.create_surface(other_client).unwrap();
    let second = fixture
        .model
        .create_window(second_surface, None, None)
        .unwrap();
    fixture.model.ack_window_configure(second).unwrap();
    fixture
        .model
        .attach_buffer(second_surface, Some(BUFFER))
        .unwrap();
    fixture.model.commit_surface(second_surface).unwrap();
    fixture
        .model
        .place_window(second, Point::new(100, 0))
        .unwrap();
    fixture.model.pointer_motion(Point::new(105, 5));
    fixture.model.pointer_button(true);
    assert_eq!(fixture.model.keyboard_focus(), Some(second));

    let removed = fixture.model.end_client(other_client).expect("end");
    assert_eq!(removed, vec![second]);
    assert!(fixture.model.window(second).is_none());
    assert!(fixture.model.surface(second_surface).is_none());
    assert_eq!(fixture.model.hit_test(Point::new(105, 5)), None);
    assert_eq!(fixture.model.keyboard_focus(), Some(first));
    assert_eq!(fixture.model.pointer_focus(), None);
    assert!(fixture.model.is_consistent());
}

#[test]
fn ending_unknown_client_is_rejected() {
    let mut fixture = Fixture::new(1);
    let removed = fixture.model.end_client(fixture.client).expect("first");
    assert!(removed.is_empty());
    assert_eq!(
        fixture.model.end_client(fixture.client),
        Err(ModelError::UnknownClient(fixture.client))
    );
}

#[test]
fn surface_accepts_only_one_window_role() {
    let mut fixture = Fixture::new(1);
    let surface = fixture.model.create_surface(fixture.client).unwrap();
    fixture.model.create_window(surface, None, None).unwrap();
    assert_eq!(
        fixture.model.create_window(surface, None, None),
        Err(ModelError::SurfaceAlreadyHasRole(surface))
    );
}

#[test]
fn popup_parent_must_belong_to_same_client() {
    let mut fixture = Fixture::new(1);
    let parent = fixture.mapped_window("parent", Point::new(0, 0));
    let foreign = fixture.model.begin_client(9, 1001);
    let foreign_surface = fixture.model.create_surface(foreign).unwrap();
    assert_eq!(
        fixture
            .model
            .create_window(foreign_surface, Some(parent), None),
        Err(ModelError::ParentInOtherClient(parent))
    );

    let child_surface = fixture.model.create_surface(fixture.client).unwrap();
    let child = fixture
        .model
        .create_window(child_surface, Some(parent), None)
        .unwrap();
    assert_eq!(
        fixture.model.set_window_parent(parent, Some(child)),
        Err(ModelError::ParentCycle(child))
    );
}

#[test]
fn destroying_parent_window_cascades_to_children() {
    let mut fixture = Fixture::new(1);
    let parent = fixture.mapped_window("parent", Point::new(0, 0));
    let child_surface = fixture.model.create_surface(fixture.client).unwrap();
    let child = fixture
        .model
        .create_window(child_surface, Some(parent), None)
        .unwrap();
    fixture.model.ack_window_configure(child).unwrap();
    fixture
        .model
        .attach_buffer(child_surface, Some(BUFFER))
        .unwrap();
    fixture.model.commit_surface(child_surface).unwrap();

    let parent_surface = fixture.model.surface_of_window(parent).unwrap();
    let removed = fixture.model.destroy_surface(parent_surface).unwrap();
    assert!(removed.contains(&parent));
    assert!(removed.contains(&child));
    assert!(fixture.model.window(child).is_none());
    assert_eq!(fixture.model.keyboard_focus(), None);
}

#[test]
fn damage_accumulates_until_commit_then_reports_frame() {
    let mut fixture = Fixture::new(1);
    let surface = fixture.model.create_surface(fixture.client).unwrap();
    fixture.model.attach_buffer(surface, Some(BUFFER)).unwrap();
    fixture
        .model
        .damage(surface, Rect::new(0, 0, 10, 10))
        .unwrap();
    fixture
        .model
        .damage(surface, Rect::new(20, 20, 4, 4))
        .unwrap();
    assert!(fixture.model.surface(surface).unwrap().damage.is_empty());

    let frame = fixture.model.commit_surface(surface).unwrap();
    assert_eq!(frame.damage.len(), 2);
    assert_eq!(frame.revision, 1);
    assert_eq!(frame.buffer, Some(BUFFER));
    assert_eq!(fixture.model.surface(surface).unwrap().damage.len(), 2);

    let next = fixture.model.commit_surface(surface).unwrap();
    assert_eq!(next.revision, 2);
    assert!(next.damage.is_empty());
}

#[test]
fn buffer_scale_and_rotation_change_logical_geometry() {
    let mut fixture = Fixture::new(1);
    let surface = fixture.model.create_surface(fixture.client).unwrap();
    let window = fixture.model.create_window(surface, None, None).unwrap();
    fixture.model.ack_window_configure(window).unwrap();
    fixture.model.attach_buffer(surface, Some(BUFFER)).unwrap();
    fixture.model.set_buffer_scale(surface, 2).unwrap();
    fixture
        .model
        .set_buffer_transform(surface, Transform::Rotate90)
        .unwrap();
    fixture.model.commit_surface(surface).unwrap();

    let geometry = fixture.model.window(window).unwrap().geometry;
    assert_eq!(geometry.size(), Size::new(24, 32));
}

#[test]
fn new_windows_receive_distinct_provisional_origins() {
    let mut fixture = Fixture::new(1);
    let a = fixture.model.create_surface(fixture.client).unwrap();
    let a_window = fixture.model.create_window(a, None, None).unwrap();
    fixture.model.ack_window_configure(a_window).unwrap();
    fixture.model.attach_buffer(a, Some(BUFFER)).unwrap();
    fixture.model.commit_surface(a).unwrap();
    let b = fixture.model.create_surface(fixture.client).unwrap();
    let b_window = fixture.model.create_window(b, None, None).unwrap();
    fixture.model.ack_window_configure(b_window).unwrap();
    fixture.model.attach_buffer(b, Some(BUFFER)).unwrap();
    fixture.model.commit_surface(b).unwrap();

    let first = fixture.model.window(a_window).unwrap().geometry;
    let second = fixture.model.window(b_window).unwrap().geometry;
    assert_eq!(Point::new(first.x, first.y), Point::new(0, 0));
    assert_eq!(
        Point::new(second.x, second.y),
        Point::new(PROVISIONAL_PLACEMENT_STEP, PROVISIONAL_PLACEMENT_STEP)
    );
}

#[test]
fn app_id_and_title_are_bounded_declarations() {
    let mut fixture = Fixture::new(1);
    let window = fixture.mapped_window("app", Point::new(0, 0));
    fixture
        .model
        .set_window_app_id(window, Some("x".repeat(1000)))
        .unwrap();
    fixture
        .model
        .set_window_title(window, Some("t".repeat(5000)))
        .unwrap();
    fixture
        .model
        .set_window_app_id(window, Some("renamed".to_string()))
        .unwrap();
    let snapshot = fixture.model.window(window).unwrap();
    assert_eq!(snapshot.app_id.as_deref(), Some("renamed"));
    assert_eq!(snapshot.title.as_deref().map(|t| t.len()), Some(1024));

    fixture.model.set_window_app_id(window, None).unwrap();
    assert_eq!(fixture.model.window(window).unwrap().app_id, None);
}

#[test]
fn focusing_an_unmapped_or_unknown_window_is_rejected() {
    let mut fixture = Fixture::new(1);
    let surface = fixture.model.create_surface(fixture.client).unwrap();
    let unmapped = fixture.model.create_window(surface, None, None).unwrap();
    assert_eq!(
        fixture.model.set_keyboard_focus(Some(unmapped)),
        Err(ModelError::WindowNotMapped(unmapped))
    );
    assert_eq!(fixture.model.set_keyboard_focus(None), Ok(()));
    let foreign = Fixture::new(9).mapped_window("x", Point::new(0, 0));
    assert_eq!(fixture.model.window(foreign), None);
    assert_eq!(
        fixture.model.raise_window(foreign),
        Err(ModelError::UnknownWindow(foreign))
    );
}

#[test]
fn snapshots_report_same_domain_window_facts() {
    let mut fixture = Fixture::new(1);
    let window = fixture.mapped_window("app", Point::new(8, 16));
    let windows = fixture.model.windows();
    assert_eq!(windows.len(), 1);
    let snapshot = &windows[0];
    assert_eq!(snapshot.id, window);
    assert_eq!(snapshot.app_id.as_deref(), Some("app"));
    assert_eq!(snapshot.geometry, Rect::new(8, 16, 64, 48));
    assert!(snapshot.keyboard_focus);
    assert_eq!(
        fixture.model.window_of_surface(snapshot.surface),
        Some(window)
    );
    assert_eq!(
        fixture.model.surface_of_window(window),
        Some(snapshot.surface)
    );
    assert_eq!(fixture.model.client_of_window(window), Some(fixture.client));
    assert_eq!(
        fixture
            .model
            .client(fixture.client)
            .unwrap()
            .login_generation,
        1
    );
    assert_eq!(fixture.model.surfaces().len(), 1);
}
