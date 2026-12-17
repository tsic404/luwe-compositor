//! Source profile discovery for the X11 adapter.
//!
//! Only profiles actually compiled into the pinned libxserver and exercised by
//! this stage are announced. X04 transparent windows depend on the
//! `render_argb` profile, which is not verified and remains unavailable; its
//! absence is reported explicitly so callers do not infer it from an omission.

use serde::Serialize;

use compositor_core::WmClass;

/// The modern X11 profiles this stage enables in the libxserver instance.
pub const PROFILE_CORE_MODERN: &str = "core_modern";
pub const PROFILE_XWM_ICCCM_EWMH: &str = "xwm_icccm_ewmh";
/// Stable bit values of the libxserver profile record.
pub const ENABLED_PROFILES: u64 = (1 << 0) | (1 << 1);

pub const CAPABILITY_X11_CORE: &str = "x11.core";
pub const CAPABILITY_X11_TRANSPARENT_WINDOWS: &str = "x11.transparent_windows";

/// Why a capability is not announced.
pub const REASON_PROFILE_RENDER_ARGB_UNVERIFIED: &str = "profile_render_argb_unverified";

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SourceCapability {
    pub id: &'static str,
    pub available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<&'static str>,
}

/// The source profile and capabilities this X11 instance can announce.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SourceProfile {
    pub profiles: Vec<&'static str>,
    pub capabilities: Vec<SourceCapability>,
}

impl SourceProfile {
    pub fn current() -> Self {
        SourceProfile {
            profiles: vec![PROFILE_CORE_MODERN, PROFILE_XWM_ICCCM_EWMH],
            capabilities: vec![
                SourceCapability {
                    id: CAPABILITY_X11_CORE,
                    available: true,
                    reason: None,
                },
                SourceCapability {
                    id: CAPABILITY_X11_TRANSPARENT_WINDOWS,
                    available: false,
                    reason: Some(REASON_PROFILE_RENDER_ARGB_UNVERIFIED),
                },
            ],
        }
    }

    pub fn announces(&self, id: &str) -> bool {
        self.capabilities
            .iter()
            .any(|capability| capability.id == id && capability.available)
    }
}

/// Properties the XWM connection reads for one X window.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WindowProperties {
    pub title: Option<String>,
    pub wm_class: Option<WmClass>,
    pub declares_delete_window: bool,
}

#[cfg(test)]
#[path = "capabilities_tests.rs"]
mod tests;
