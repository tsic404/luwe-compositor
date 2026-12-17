//! X11 source endpoint for one authenticated graphical login.
//!
//! The compositor hosts a per-login `libxserver` instance through its C ABI
//! major 2, projects X11 windows and ICCCM facts into the domain's single
//! `SessionModel`, and publishes only the X11 capabilities this stage actually
//! implements. It does not depend on Xwayland, hold DRM/KMS, or keep a second
//! window tree.

pub mod adapter;
pub mod backend;
pub mod capabilities;
pub mod xauthority;
pub mod xwm;

pub use adapter::{AdapterError, WindowFacts, X11Adapter, X11Config, X11Ready};
pub use backend::{LibxServer, X11Error, XServerBackend};
pub use capabilities::{SourceCapability, SourceProfile, WindowProperties};
pub use xwm::XwmClient;

/// Pixel format of the X11 CPU image returned by `GetImage` (BGRX in memory).
pub const SOURCE_FORMAT_XRGB8888: u32 = 1;
/// Root extent used until the layout stage owns the logical workspace.
pub const DEFAULT_ROOT_WIDTH: u32 = adapter::DEFAULT_ROOT_WIDTH;
pub const DEFAULT_ROOT_HEIGHT: u32 = adapter::DEFAULT_ROOT_HEIGHT;
