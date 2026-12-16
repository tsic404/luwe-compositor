/// A position in the domain's logical layout space.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Point {
    pub x: i32,
    pub y: i32,
}

impl Point {
    pub const fn new(x: i32, y: i32) -> Self {
        Point { x, y }
    }
}

/// A size in the unit stated by its owner: buffer pixels for buffer metadata,
/// logical pixels for layout geometry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub struct Size {
    pub width: u32,
    pub height: u32,
}

impl Size {
    pub const fn new(width: u32, height: u32) -> Self {
        Size { width, height }
    }
}

/// A half-open rectangle: `left <= x < right`, `top <= y < bottom`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl Rect {
    pub const fn new(x: i32, y: i32, width: i32, height: i32) -> Self {
        Rect {
            x,
            y,
            width,
            height,
        }
    }

    pub fn size(&self) -> Size {
        Size::new(self.width.max(0) as u32, self.height.max(0) as u32)
    }

    pub fn is_empty(&self) -> bool {
        self.width <= 0 || self.height <= 0
    }

    pub fn contains(&self, point: Point) -> bool {
        if self.is_empty() {
            return false;
        }
        let right = self.x as i64 + self.width as i64;
        let bottom = self.y as i64 + self.height as i64;
        (point.x as i64) >= self.x as i64
            && (point.x as i64) < right
            && (point.y as i64) >= self.y as i64
            && (point.y as i64) < bottom
    }

    pub fn intersection(&self, other: &Rect) -> Option<Rect> {
        let left = self.x.max(other.x) as i64;
        let top = self.y.max(other.y) as i64;
        let right = (self.x as i64 + self.width as i64).min(other.x as i64 + other.width as i64);
        let bottom = (self.y as i64 + self.height as i64).min(other.y as i64 + other.height as i64);
        if right <= left || bottom <= top {
            return None;
        }
        Some(Rect::new(
            left as i32,
            top as i32,
            (right - left) as i32,
            (bottom - top) as i32,
        ))
    }
}

/// Buffer transform as declared by the source protocol.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum Transform {
    #[default]
    Normal,
    Rotate90,
    Rotate180,
    Rotate270,
    Flipped,
    FlippedRotate90,
    FlippedRotate180,
    FlippedRotate270,
}

impl Transform {
    /// Logical size of a buffer with this transform applied.
    pub fn apply(&self, width: u32, height: u32) -> Size {
        match self {
            Transform::Normal
            | Transform::Rotate180
            | Transform::Flipped
            | Transform::FlippedRotate180 => Size::new(width, height),
            Transform::Rotate90
            | Transform::Rotate270
            | Transform::FlippedRotate90
            | Transform::FlippedRotate270 => Size::new(height, width),
        }
    }
}

/// Convert a buffer size in pixels to logical units for an output scale.
pub fn logical_size(buffer: Size, scale: u32, transform: Transform) -> Size {
    let scale = scale.max(1);
    let scaled = Size::new(buffer.width.div_ceil(scale), buffer.height.div_ceil(scale));
    transform.apply(scaled.width, scaled.height)
}
