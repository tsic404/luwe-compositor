//! Committed source pixels for one surface revision.
//!
//! Source adapters capture the pixels a client committed and expose them to the
//! Domain output path. The compositor never reads a client buffer later than
//! the commit that made it current; the adapter copies the bounded region it
//! validated before releasing the buffer back to the client.

use std::sync::Arc;

use crate::geometry::Rect;
use crate::model::SurfaceId;

/// One committed image, owned by the domain for as long as its revision is the
/// current one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceImage {
    pub revision: u64,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    /// Source format as the adapter declared it; `0` is ARGB8888 and `1` is
    /// XRGB8888, matching `wl_shm`.
    pub format: u32,
    /// Shared so an attribute-only commit can carry the same pixels to a new
    /// revision without copying.
    pub pixels: Arc<[u8]>,
}

/// A borrowed view of one committed source image.
#[derive(Debug, Clone, Copy)]
pub struct SourcePixels<'a> {
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub format: u32,
    /// Window-local region these bytes actually represent; a source that only
    /// knows part of its window describes that part. The remainder is unknown
    /// and composition refuses to paint it.
    pub valid: Rect,
    pub bytes: &'a [u8],
}

/// Source pixels for the committed revision of a surface.
pub trait FrameSources {
    fn source(&self, surface: SurfaceId, revision: u64) -> Option<SourcePixels<'_>>;
}
