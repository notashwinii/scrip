use scrip_core::{APP_BUNDLE_ID, clean_tracking_url};

#[test]
fn bundle_id_and_url_cleaning_end_to_end() {
    assert_eq!(APP_BUNDLE_ID, "com.ashwini.scrip");

    let oauth_magic = "https://app.example.com/callback?code=xyz&state=999&utm_medium=login";
    let preserved = clean_tracking_url(oauth_magic);
    assert!(preserved.is_some());
    if let Some(out) = preserved {
        assert_eq!(out.cleaned, oauth_magic);
        assert!(out.stripped_params.is_empty());
    }
}
