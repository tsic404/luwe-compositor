use super::*;

#[test]
fn subtracted_hole_is_not_contained() {
    let mut region = Region::new();
    region.add(Rect::new(0, 0, 100, 100));
    region.subtract(Rect::new(10, 10, 20, 20));

    assert!(region.contains(Point::new(5, 5)));
    assert!(!region.contains(Point::new(15, 15)));
    assert!(!region.contains(Point::new(200, 5)));
}

#[test]
fn empty_region_contains_nothing() {
    let region = Region::new();
    assert!(region.is_empty());
    assert!(!region.contains(Point::new(0, 0)));
}

#[test]
fn empty_rectangles_are_ignored() {
    let mut region = Region::new();
    region.add(Rect::new(0, 0, 0, 10));
    region.subtract(Rect::new(0, 0, 10, -1));
    assert!(region.is_empty());
    assert!(region.subtracts().is_empty());
}
