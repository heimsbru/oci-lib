//! Integration tests verifying selective feature gating on the `oci-lib` bundle crate.

#[test]
fn enabled_features_matches_cfg_flags() {
    let features = oci_lib::enabled_features();

    assert_eq!(features.contains(&"builder"), cfg!(feature = "builder"));
    assert_eq!(features.contains(&"cri"), cfg!(feature = "cri"));
    assert_eq!(features.contains(&"runner"), cfg!(feature = "runner"));
    assert_eq!(features.contains(&"util"), cfg!(feature = "util"));
}

#[cfg(not(any(
    feature = "builder",
    feature = "cri",
    feature = "runner",
    feature = "util"
)))]
#[test]
fn default_build_enables_no_optional_crates() {
    assert!(oci_lib::enabled_features().is_empty());
}
