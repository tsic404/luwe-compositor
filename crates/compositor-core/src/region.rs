use crate::geometry::{Point, Rect};

/// An additive/subtractive rectangle set as sent by a Wayland client.
///
/// Rectangles are kept as ordered add/subtract lists rather than a bounding box
/// so a subtracted hole stays outside hit testing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Region {
    adds: Vec<Rect>,
    subtracts: Vec<Rect>,
}

impl Region {
    pub fn new() -> Self {
        Region::default()
    }

    pub fn add(&mut self, rect: Rect) {
        if !rect.is_empty() {
            self.adds.push(rect);
        }
    }

    pub fn subtract(&mut self, rect: Rect) {
        if !rect.is_empty() {
            self.subtracts.push(rect);
        }
    }

    pub fn adds(&self) -> &[Rect] {
        &self.adds
    }

    pub fn subtracts(&self) -> &[Rect] {
        &self.subtracts
    }

    pub fn contains(&self, point: Point) -> bool {
        self.adds.iter().any(|rect| rect.contains(point))
            && !self.subtracts.iter().any(|rect| rect.contains(point))
    }

    pub fn is_empty(&self) -> bool {
        self.adds.is_empty()
    }
}

#[cfg(test)]
#[path = "region_tests.rs"]
mod tests;
