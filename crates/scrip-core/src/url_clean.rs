//! Safe tracker parameter stripping (`spec.md` §6.5).
//!
//! Strips only an explicit allowlist of known ad/social tracking parameters and
//! bypasses mutation entirely whenever cryptographic signature or auth parameters
//! (such as AWS S3 presigned query keys or OAuth state/code tokens) are present.

use url::Url;

/// Result of inspecting and optionally stripping tracking query parameters from a URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanedUrl {
    pub cleaned: String,
    pub raw: String,
    pub stripped_params: Vec<String>,
}

const SENSITIVE_AUTH_KEYS: &[&str] = &[
    "sig",
    "signature",
    "token",
    "access_token",
    "id_token",
    "code",
    "state",
    "expires",
    "jwt",
    "policy",
    "key-pair-id",
];

const EXACT_TRACKER_KEYS: &[&str] = &[
    "fbclid",
    "gclid",
    "dclid",
    "gbraid",
    "wbraid",
    "msclkid",
    "twclid",
    "igshid",
    "mc_eid",
    "mc_cid",
    "mkt_tok",
    "oly_anon_id",
    "oly_enc_id",
    "_hsenc",
    "_hsmi",
    "vero_id",
];

fn is_sensitive_auth_param(key_lower: &str) -> bool {
    key_lower.starts_with("x-amz-")
        || key_lower.starts_with("x-goog-")
        || SENSITIVE_AUTH_KEYS.contains(&key_lower)
}

fn is_known_tracker_param(host_lower: &str, key_lower: &str) -> bool {
    if key_lower.starts_with("utm_") || EXACT_TRACKER_KEYS.contains(&key_lower) {
        return true;
    }
    if key_lower == "si"
        && (host_lower == "youtu.be"
            || host_lower.ends_with("youtube.com")
            || host_lower.ends_with("spotify.com"))
    {
        return true;
    }
    false
}

/// Cleans known tracking query parameters from `input` while preserving signed or authenticated URLs.
/// Returns `None` if `input` is not a valid `http` or `https` URL.
pub fn clean_tracking_url(input: &str) -> Option<CleanedUrl> {
    let trimmed = input.trim();
    let mut parsed = Url::parse(trimmed).ok()?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return None;
    }

    let pairs: Vec<(String, String)> = parsed
        .query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();

    if pairs.is_empty() {
        return Some(CleanedUrl {
            cleaned: parsed.to_string(),
            raw: trimmed.to_owned(),
            stripped_params: Vec::new(),
        });
    }

    // Never touch URLs carrying presigned cloud storage or OAuth/magic-link parameters.
    if pairs
        .iter()
        .any(|(k, _)| is_sensitive_auth_param(&k.to_ascii_lowercase()))
    {
        return Some(CleanedUrl {
            cleaned: trimmed.to_owned(),
            raw: trimmed.to_owned(),
            stripped_params: Vec::new(),
        });
    }

    let host_lower = parsed.host_str().unwrap_or_default().to_ascii_lowercase();
    let mut kept: Vec<(String, String)> = Vec::with_capacity(pairs.len());
    let mut stripped_params: Vec<String> = Vec::new();

    for (k, v) in pairs {
        if is_known_tracker_param(&host_lower, &k.to_ascii_lowercase()) {
            stripped_params.push(k);
        } else {
            kept.push((k, v));
        }
    }

    if stripped_params.is_empty() {
        return Some(CleanedUrl {
            cleaned: trimmed.to_owned(),
            raw: trimmed.to_owned(),
            stripped_params,
        });
    }

    if kept.is_empty() {
        parsed.set_query(None);
    } else {
        let mut serializer = url::form_urlencoded::Serializer::new(String::new());
        for (k, v) in &kept {
            serializer.append_pair(k, v);
        }
        let query = serializer.finish();
        parsed.set_query(Some(&query));
    }

    Some(CleanedUrl {
        cleaned: parsed.to_string(),
        raw: trimmed.to_owned(),
        stripped_params,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn strips_utm_and_social_trackers_while_keeping_real_params() {
        let res = clean_tracking_url(
            "https://example.com/post?id=42&utm_source=twitter&fbclid=abc123&page=2",
        )
        .unwrap();
        assert_eq!(res.cleaned, "https://example.com/post?id=42&page=2");
        assert_eq!(res.stripped_params, vec!["utm_source", "fbclid"]);
    }

    #[test]
    fn preserves_presigned_s3_and_oauth_urls_untouched() {
        let presigned = "https://bucket.s3.amazonaws.com/doc.pdf?X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Signature=deadbeef&utm_source=email";
        let res = clean_tracking_url(presigned).unwrap();
        assert_eq!(res.cleaned, presigned);
        assert!(res.stripped_params.is_empty());
    }

    #[test]
    fn strips_si_only_on_youtube_and_spotify() {
        let yt = clean_tracking_url("https://youtu.be/dQw4w9WgXcQ?si=trackme&t=30").unwrap();
        assert_eq!(yt.cleaned, "https://youtu.be/dQw4w9WgXcQ?t=30");

        let other = clean_tracking_url("https://docs.rs/iroh?si=keepme").unwrap();
        assert_eq!(other.cleaned, "https://docs.rs/iroh?si=keepme");
    }

    #[test]
    fn rejects_non_http_schemes() {
        assert!(clean_tracking_url("javascript:alert(1)").is_none());
        assert!(clean_tracking_url("not a url").is_none());
    }
}
