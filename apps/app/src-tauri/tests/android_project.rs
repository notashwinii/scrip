//! Checks on the committed Android project that only matter to a shrunk release build. The built
//! APK is checked by `scripts/check-android-release.sh`.

#[test]
fn the_scanner_survives_shrinking() {
    let rules = include_str!("../gen/android/app/proguard-rules.pro");
    let rule = rules
        .split_once("-keep class * implements com.google.firebase.components.ComponentRegistrar {")
        .and_then(|(_, rest)| rest.split_once('}'))
        .map(|(body, _)| body.trim());
    assert_eq!(rule, Some("<init>();"));
}
