//! Protocol-neutral window facts for one authenticated graphical login.
//!
//! The model owns the domain's window, surface, frame and focus state. Source
//! adapters translate Wayland or X11 protocol events into these calls and never
//! keep a second copy of the window facts. Identities carry the endpoint
//! generation so an object from an earlier compositor instance can never be
//! mistaken for a live one.

mod geometry;
mod model;
pub mod peer;
mod region;
mod source;

pub use geometry::{Point, Rect, Size, Transform};
pub use model::{
    BufferInfo, ClientId, ClientSnapshot, EndpointGeneration, Frame, ModelError, SessionModel,
    SurfaceId, SurfaceSnapshot, WindowId, WindowSnapshot, WmClass,
};
pub use region::Region;
pub use source::{FrameSources, SourceImage, SourcePixels};
