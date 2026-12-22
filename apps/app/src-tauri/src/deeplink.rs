//! Links that open Scrip from outside: `scrip://pair/<invite>`, `scrip://drop?payload=…` and
//! `scrip://import`.
//!
//! Parsing is pure and runs (and is tested) on any host. Nothing here joins a mesh: a pair link
//! only becomes a ticket the window shows in the join form, and the person still confirms the
//! six-digit code with the other device before the core is asked to join. The same is true for
//! a drop: the text is shown in a system dialog before it is added.
//!
//! On iOS the system Camera, Messages and Safari open `scrip://` links directly (see
//! `Info.ios.plist`); the "Drop to Scrip" Shortcut uses `scrip://drop` and `scrip://import`.

use std::sync::Mutex;

use scrip_proto::ticket::{PairingTicket, TICKET_PREFIX};

/// Longest pair or import link accepted before parsing.
pub const MAX_LINK_LEN: usize = 4096;
/// Longest text a `scrip://drop?payload=…` link may carry.
pub const MAX_DROP_TEXT: usize = 1024 * 1024;
/// A hard ceiling on any link before it is parsed, so a hostile URL cannot make us allocate.
const ABSOLUTE_MAX: usize = MAX_DROP_TEXT * 3 + MAX_LINK_LEN;
/// Event carrying a freshly opened invite to the window (`@tauri-apps/api/event`).
pub const INVITE_EVENT: &str = "scrip://invite";

/// What a link asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Link {
    /// A verified invite, canonical (`scrip://pair/<base64url>`), for the join form.
    Pair { ticket: String },
    /// Text or a lone link from the "Drop to Scrip" Shortcut.
    Drop { text: String },
    /// Import what the Shortcut left in `On My iPhone/Scrip/Inbox`.
    Import,
}

/// Why a link could not be used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkError {
    /// Nothing but whitespace.
    Empty,
    /// Longer than any link this app accepts.
    TooLong,
    /// A URL, but not a `scrip://` one.
    NotScrip,
    /// A `scrip://` link naming no target this app knows.
    UnknownTarget,
    /// Not a URL, or a URL with userinfo, a port, a query or a fragment where none belongs.
    Malformed,
    /// A `pair` link whose body is not a well-formed invite.
    BadInvite,
    /// A `drop` link with no text, or text that is only whitespace.
    BadPayload,
    /// A `drop` link carrying more text than [`MAX_DROP_TEXT`].
    TooMuchText,
}

impl std::fmt::Display for LinkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for LinkError {}

impl LinkError {
    /// A short reason for logs.
    pub fn message(self) -> &'static str {
        match self {
            Self::Empty => "empty link",
            Self::TooLong => "link is too long",
            Self::NotScrip => "not a scrip link",
            Self::UnknownTarget => "unknown scrip link",
            Self::Malformed => "malformed link",
            Self::BadInvite => "not a valid invite",
            Self::BadPayload => "no text to drop",
            Self::TooMuchText => "too much text to drop",
        }
    }
}

/// Parses a link a phone opened. Whitespace around the link (a pasted invite often has a final
/// newline) is dropped; whitespace inside it is refused rather than guessed at.
pub fn parse(input: &str) -> Result<Link, LinkError> {
    let text = input.trim();
    if text.is_empty() {
        return Err(LinkError::Empty);
    }
    if text.len() > ABSOLUTE_MAX {
        return Err(LinkError::TooLong);
    }
    if text.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(LinkError::Malformed);
    }
    let url = url::Url::parse(text).map_err(|_| LinkError::Malformed)?;
    if url.scheme() != "scrip" {
        return Err(LinkError::NotScrip);
    }
    if !url.username().is_empty() || url.password().is_some() || url.port().is_some() {
        return Err(LinkError::Malformed);
    }
    match url.host_str() {
        Some("pair") => pair_link(&url, text.len()),
        Some("drop") => drop_link(&url),
        Some("import") => import_link(&url),
        _ => Err(LinkError::UnknownTarget),
    }
}

fn pair_link(url: &url::Url, len: usize) -> Result<Link, LinkError> {
    if len > MAX_LINK_LEN {
        return Err(LinkError::TooLong);
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(LinkError::Malformed);
    }
    let body = url.path().strip_prefix('/').ok_or(LinkError::Malformed)?;
    if body.is_empty() || body.contains('/') {
        return Err(LinkError::BadInvite);
    }
    // Decode and re-encode the ticket, so the window and the core only ever see the canonical
    // form (and a link that is merely shaped like an invite is refused before it is shown).
    let ticket = PairingTicket::decode(&format!("{TICKET_PREFIX}{body}"))
        .map_err(|_| LinkError::BadInvite)?;
    let ticket = ticket.encode().map_err(|_| LinkError::BadInvite)?;
    Ok(Link::Pair { ticket })
}

fn drop_link(url: &url::Url) -> Result<Link, LinkError> {
    if url.fragment().is_some() {
        return Err(LinkError::Malformed);
    }
    if !matches!(url.path(), "" | "/") {
        return Err(LinkError::Malformed);
    }
    let raw = raw_query_value(url.query(), "payload").ok_or(LinkError::BadPayload)?;
    // Percent triples only: form decoding would read a `+` in the text as a space, and a
    // dropped `1+1` or a pasted password must arrive exactly as it was written.
    let text = percent_encoding::percent_decode_str(raw)
        .decode_utf8()
        .map_err(|_| LinkError::Malformed)?
        .into_owned();
    if text.trim().is_empty() {
        return Err(LinkError::BadPayload);
    }
    if text.len() > MAX_DROP_TEXT {
        return Err(LinkError::TooMuchText);
    }
    Ok(Link::Drop { text })
}

/// The still-encoded value of `key` in a query string (its first occurrence), so only the
/// value is decoded and a literal `+` survives it.
fn raw_query_value<'a>(query: Option<&'a str>, key: &str) -> Option<&'a str> {
    query?.split('&').find_map(|pair| {
        let (name, value) = pair.split_once('=')?;
        (name == key).then_some(value)
    })
}

fn import_link(url: &url::Url) -> Result<Link, LinkError> {
    if url.query().is_some() || url.fragment().is_some() {
        return Err(LinkError::Malformed);
    }
    if !matches!(url.path(), "" | "/") {
        return Err(LinkError::Malformed);
    }
    Ok(Link::Import)
}

/// The canonical invite in text scanned from a QR code: a `scrip://pair/...` link, or the ticket
/// itself (an older invite carries no prefix). The ticket is decoded and re-encoded, so the
/// window only ever shows a well-formed invite; anything else is [`LinkError::BadInvite`].
pub fn invite_from_text(input: &str) -> Result<String, LinkError> {
    let text = input.trim();
    if text.is_empty() {
        return Err(LinkError::Empty);
    }
    if text.len() > MAX_LINK_LEN {
        return Err(LinkError::TooLong);
    }
    if text.starts_with("scrip:") {
        return match parse(text)? {
            Link::Pair { ticket } => Ok(ticket),
            _ => Err(LinkError::BadInvite),
        };
    }
    // A bare base64url body (an invite shown as text and copied into a QR) gains the prefix, the
    // same way `pairInviteLink` does in the window.
    PairingTicket::decode(&format!("{TICKET_PREFIX}{text}"))
        .map_err(|_| LinkError::BadInvite)?
        .encode()
        .map_err(|_| LinkError::BadInvite)
}

/// The invite a link opened before the window was ready. One is enough: a newer link replaces
/// an older one, and taking it clears it.
#[derive(Default)]
pub struct PendingInvite(Mutex<Option<String>>);

impl PendingInvite {
    pub fn set(&self, ticket: String) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(ticket);
    }

    pub fn take(&self) -> Option<String> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).take()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn invite() -> Result<String, Box<dyn std::error::Error>> {
        let ticket = PairingTicket::new([7; 32], 1_000, vec![], None)?;
        Ok(ticket.encode()?)
    }

    #[test]
    fn a_valid_invite_is_kept_in_canonical_form() -> Result<(), Box<dyn std::error::Error>> {
        let ticket = invite()?;
        assert_eq!(parse(&ticket)?, Link::Pair { ticket });
        Ok(())
    }

    /// The Android plugin drops every link whose scheme its configuration does not list, even
    /// when the manifest sent it to the app.
    #[test]
    fn android_is_configured_to_hand_over_scrip_links() -> Result<(), Box<dyn std::error::Error>> {
        let config: serde_json::Value =
            serde_json::from_str(include_str!("../tauri.android.conf.json"))?;
        assert_eq!(
            config.pointer("/plugins/deep-link/mobile"),
            Some(&serde_json::json!([{ "scheme": ["scrip"] }]))
        );
        let manifest = include_str!("../gen/android/app/src/main/AndroidManifest.xml");
        assert!(manifest.contains(r#"<data android:scheme="scrip" />"#));
        Ok(())
    }

    #[test]
    fn whitespace_around_a_link_is_trimmed() -> Result<(), Box<dyn std::error::Error>> {
        let ticket = invite()?;
        let wrapped = format!(" \n\t{ticket}\n ");
        assert_eq!(parse(&wrapped)?, Link::Pair { ticket });
        Ok(())
    }

    #[test]
    fn whitespace_inside_a_link_is_refused() {
        assert_eq!(parse("scrip://pair/ab cd"), Err(LinkError::Malformed));
        assert_eq!(parse("scrip://pair/ab\ncd"), Err(LinkError::Malformed));
        assert_eq!(parse("scrip://pair/ab\tcd"), Err(LinkError::Malformed));
    }

    #[test]
    fn blank_links_are_refused() {
        assert_eq!(parse(""), Err(LinkError::Empty));
        assert_eq!(parse(" \n\t "), Err(LinkError::Empty));
    }

    #[test]
    fn wrong_schemes_and_garbage_are_refused() {
        for bad in [
            "https://pair/abc",
            "http://example.com",
            "file:///etc/passwd",
            "not a link",
            "scrip:pair/abc",
            "scrip:///pair/abc",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
        assert_eq!(parse("https://pair/abc"), Err(LinkError::NotScrip));
        assert_eq!(parse("scrip://join/abc"), Err(LinkError::UnknownTarget));
    }

    #[test]
    fn invites_that_do_not_decode_are_refused() {
        for bad in [
            "scrip://pair/",
            "scrip://pair/AAAA",
            "scrip://pair/abc-def_ghi",
            "scrip://pair/a/b",
            "scrip://pair/not?base64",
            "scrip://pair/abc#fragment",
            "scrip://user@pair/AAAA",
            "scrip://pair:80/AAAA",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn oversized_links_are_refused() {
        let huge = format!("scrip://pair/{}", "A".repeat(MAX_LINK_LEN));
        assert_eq!(parse(&huge), Err(LinkError::TooLong));
        let enormous = format!("scrip://drop?payload={}", "a".repeat(MAX_DROP_TEXT + 1));
        assert_eq!(parse(&enormous), Err(LinkError::TooMuchText));
    }

    #[test]
    fn the_drop_and_import_shortcuts_parse() -> Result<(), LinkError> {
        assert_eq!(
            parse("scrip://drop?payload=hello%20world")?,
            Link::Drop {
                text: "hello world".into()
            }
        );
        assert_eq!(parse("scrip://import")?, Link::Import);
        assert_eq!(parse("scrip://import/")?, Link::Import);
        assert_eq!(parse("scrip://drop"), Err(LinkError::BadPayload));
        assert_eq!(
            parse("scrip://drop?payload=%20%20"),
            Err(LinkError::BadPayload)
        );
        assert_eq!(parse("scrip://drop?other=1"), Err(LinkError::BadPayload));
        assert_eq!(parse("scrip://import?x=1"), Err(LinkError::Malformed));
        assert_eq!(parse("scrip://import/now"), Err(LinkError::Malformed));
        Ok(())
    }

    #[test]
    fn drop_text_keeps_a_plus_and_decodes_percent_triples() -> Result<(), LinkError> {
        // An encoded plus and a literal one are both a plus: neither is a space.
        assert_eq!(
            parse("scrip://drop?payload=1%2B1")?,
            Link::Drop { text: "1+1".into() }
        );
        assert_eq!(
            parse("scrip://drop?payload=1+1")?,
            Link::Drop { text: "1+1".into() }
        );
        // A space is still %20.
        assert_eq!(
            parse("scrip://drop?payload=hello%20world")?,
            Link::Drop {
                text: "hello world".into()
            }
        );
        // A plus-only payload is text, not blank.
        assert_eq!(
            parse("scrip://drop?payload=%2B")?,
            Link::Drop { text: "+".into() }
        );
        Ok(())
    }

    #[test]
    fn scanned_invites_may_be_a_link_or_a_bare_ticket() -> Result<(), Box<dyn std::error::Error>> {
        let ticket = invite()?;
        assert_eq!(invite_from_text(&ticket)?, ticket);
        assert_eq!(invite_from_text(&format!(" \n{ticket}\n"))?, ticket);
        let bare = ticket
            .strip_prefix(TICKET_PREFIX)
            .ok_or("the ticket has no prefix")?;
        assert_eq!(invite_from_text(bare)?, ticket);
        Ok(())
    }

    #[test]
    fn scanned_non_invites_are_refused() {
        for bad in [
            "",
            " \n\t ",
            "https://example.com",
            "scrip://drop?payload=x",
            "scrip://pair/",
            "scrip://pair/AAAA",
            "scrip://pair/abc?query=1",
            "not a ticket",
            "abc",
        ] {
            assert!(invite_from_text(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn pending_invites_keep_the_newest_and_are_taken_once() {
        let pending = PendingInvite::default();
        assert_eq!(pending.take(), None);
        pending.set("scrip://pair/first".into());
        pending.set("scrip://pair/second".into());
        assert_eq!(pending.take(), Some("scrip://pair/second".into()));
        assert_eq!(pending.take(), None);
    }
}
