use super::*;

#[test]
fn only_the_verified_x11_core_tier_is_announced() {
    let profile = SourceProfile::current();
    assert_eq!(
        profile.profiles,
        vec![PROFILE_CORE_MODERN, PROFILE_XWM_ICCCM_EWMH]
    );
    assert!(profile.announces(CAPABILITY_X11_CORE));
    assert!(!profile.announces(CAPABILITY_X11_TRANSPARENT_WINDOWS));
    assert!(!profile.announces("x11.dri3"));
    assert!(!profile.announces("x11.glx"));

    let transparent = profile
        .capabilities
        .iter()
        .find(|capability| capability.id == CAPABILITY_X11_TRANSPARENT_WINDOWS)
        .expect("transparent capability reported");
    assert!(!transparent.available);
    assert_eq!(
        transparent.reason,
        Some(REASON_PROFILE_RENDER_ARGB_UNVERIFIED)
    );
}
