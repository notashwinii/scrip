//! Guest rooms: sharing clips and files with someone who has no Scrip install, through a link.
//!
//! A room is one random 32-byte [`GuestRoomKey`]. It is a separate type from
//! [`crate::MeshSecret`] with its own derive contexts, and neither converts into the other, so a
//! personal mesh's secret can never end up in a guest link. From the room key come, through
//! domain-separated BLAKE3 `derive_key`:
//!
//! ```text
//! envelope_key = derive_key("scrip-guest-room-envelope-v1 2026-12-13", room_key)
//! mailbox_seed = derive_key("scrip-guest-room-mailbox-auth-v1 2026-12-13", room_key)
//! mailbox_id   = derive_key("scrip-mailbox-id-v1 2026-12-12", Ed25519_pub(mailbox_seed))
//! ```
//!
//! The mailbox id uses the spool's usual derivation, because the spool checks it against the
//! signing key. Items travel as ordinary spool envelopes ([`crate::envelope`]) holding one
//! [`GuestCard`] each, and every request is signed as usual ([`crate::spool_auth`]).
//!
//! **Link.** `<web>#k=<base64url key>&e=<expiry, unix secs>&s=<percent-encoded spool URL>`. The
//! key travels only in the fragment, which browsers never send to a server (not in requests and
//! not in `Referer`); nothing secret is ever in the path or query.
//!
//! **Trust model.** The link carries the whole room key, including the mailbox signing key.
//! Anyone holding it can read every item, add items, delete or replace items, and upload
//! envelopes that live up to the spool's maximum (48 h) whatever the room's lifetime. Nothing
//! says which items the room's creator wrote, and a card's claimed creation time is just a
//! claim: the AEAD proves only that the writer held the link. A [`CardBody::Closed`] card is
//! honoured by cooperating clients only. A room is a shared drop box, not an identity-checked
//! conversation, so receivers treat every card as untrusted input (sanitized names, validated
//! kinds, size caps).
//!
//! **Card layout** (inside the envelope's padded plaintext; integers big-endian):
//!
//! ```text
//! version (0x01) || kind (1 text, 2 link, 3 file) || created_ms (u64)
//!   || name_len (u16) || name (UTF-8) || mime_len (u8) || mime (ASCII) || body
//! ```
//!
//! Text, link and closing cards have empty names and MIME types. A text or link body is the
//! UTF-8 text (1 to [`MAX_CARD_TEXT`] bytes) or an `http(s)` URL of printable ASCII (at most
//! [`MAX_CARD_LINK`] bytes); a closing card (kind 4) has an empty body. A file card has a 1 to [`MAX_CARD_NAME`] byte name, an optional
//! lowercase `type/subtype` MIME type, and up to [`MAX_CARD_FILE`] bytes of content.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ed25519_dalek::SigningKey;
use subtle::ConstantTimeEq;
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use crate::envelope::MAX_ENVELOPE_PAYLOAD;
use crate::keys::{EnvelopeKey, MailboxCredentials, MailboxId, random_bytes};
use crate::{ProtoError, Result};

const ROOM_ENVELOPE_CONTEXT: &str = "scrip-guest-room-envelope-v1 2026-12-13";
const ROOM_MAILBOX_AUTH_CONTEXT: &str = "scrip-guest-room-mailbox-auth-v1 2026-12-13";

/// Shortest room lifetime (the spool's minimum envelope TTL).
pub const MIN_ROOM_TTL_SECS: u64 = 60;
/// Default room lifetime: one hour.
pub const DEFAULT_ROOM_TTL_SECS: u64 = 60 * 60;
/// Longest room lifetime: one day.
pub const MAX_ROOM_TTL_SECS: u64 = 24 * 60 * 60;
/// Latest expiry a link may carry: 2^53 - 1, the largest integer JavaScript holds exactly, so
/// the guest page and this parser accept the same links.
pub const MAX_LINK_EXPIRY: u64 = (1 << 53) - 1;
/// Longest spool URL a link may carry.
pub const MAX_LINK_SPOOL_LEN: usize = 2048;

/// The secret behind one guest room. Zeroized on drop; compared in constant time; never
/// printed by `Debug`.
#[derive(Clone, Zeroize, ZeroizeOnDrop)]
pub struct GuestRoomKey([u8; 32]);

impl PartialEq for GuestRoomKey {
    fn eq(&self, other: &Self) -> bool {
        self.0.ct_eq(&other.0).into()
    }
}

impl Eq for GuestRoomKey {}

impl std::fmt::Debug for GuestRoomKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("GuestRoomKey(<redacted>)")
    }
}

impl GuestRoomKey {
    pub fn generate() -> Result<Self> {
        random_bytes().map(Self)
    }

    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// Unpadded base64url, as carried in a link.
    pub fn to_base64url(&self) -> String {
        URL_SAFE_NO_PAD.encode(self.0)
    }

    /// Parses exactly 32 bytes of canonical unpadded base64url.
    pub fn from_base64url(s: &str) -> Result<Self> {
        let bad = || ProtoError::Decode("room key must be 32 bytes of base64url".into());
        if s.len() != 43 {
            return Err(bad());
        }
        let bytes = Zeroizing::new(URL_SAFE_NO_PAD.decode(s).map_err(|_| bad())?);
        let arr: [u8; 32] = bytes.as_slice().try_into().map_err(|_| bad())?;
        let key = Self(arr);
        // Reject non-canonical encodings (stray bits in the last character), so each key has
        // exactly one link.
        if key.to_base64url() != s {
            return Err(bad());
        }
        Ok(key)
    }

    /// The room's envelope key, mailbox signing key and mailbox id.
    pub fn keys(&self) -> GuestRoomKeys {
        let seed = Zeroizing::new(blake3::derive_key(ROOM_MAILBOX_AUTH_CONTEXT, &self.0));
        let signing_key = SigningKey::from_bytes(&seed);
        let mailbox_id = MailboxId::from_pubkey(&signing_key.verifying_key().to_bytes());
        GuestRoomKeys {
            envelope_key: EnvelopeKey(blake3::derive_key(ROOM_ENVELOPE_CONTEXT, &self.0)),
            signing_key,
            mailbox_id,
        }
    }
}

/// A guest room's derived keys (see the module docs).
pub struct GuestRoomKeys {
    pub envelope_key: EnvelopeKey,
    /// Owns the room's mailbox on the spool (held by everyone with the link).
    pub signing_key: SigningKey,
    pub mailbox_id: MailboxId,
}

impl std::fmt::Debug for GuestRoomKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GuestRoomKeys")
            .field("mailbox_id", &self.mailbox_id)
            .finish_non_exhaustive()
    }
}

impl MailboxCredentials for GuestRoomKeys {
    fn signing_key(&self) -> &SigningKey {
        &self.signing_key
    }

    fn mailbox_id(&self) -> MailboxId {
        self.mailbox_id
    }
}

// ---- links --------------------------------------------------------------------------------

/// Everything a guest needs to join a room: the key, the spool, and when the room expires.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GuestLink {
    pub key: GuestRoomKey,
    /// The spool's base URL (validated further by whoever uses it).
    pub spool: String,
    /// Unix seconds.
    pub expires_at: u64,
}

/// Whether `b` is left as is by JavaScript's `encodeURIComponent`.
const fn is_uri_unreserved(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')'
        )
}

/// Percent-encodes exactly like JavaScript's `encodeURIComponent`.
pub fn encode_uri_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        if is_uri_unreserved(b) {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Decodes `application/x-www-form-urlencoded` like the browser's `URLSearchParams`: `+` is a
/// space and `%XX` a byte; the result must be UTF-8.
fn decode_form_component(s: &str) -> Result<String> {
    let bad = || ProtoError::Decode("bad percent-encoding in link".into());
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while let Some(&b) = bytes.get(i) {
        match b {
            b'+' => out.push(b' '),
            b'%' => {
                let hex = bytes.get(i + 1..i + 3).ok_or_else(bad)?;
                let hex = std::str::from_utf8(hex).map_err(|_| bad())?;
                out.push(u8::from_str_radix(hex, 16).map_err(|_| bad())?);
                i += 2;
            }
            _ => out.push(b),
        }
        i += 1;
    }
    String::from_utf8(out).map_err(|_| bad())
}

fn plausible_spool(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    !s.is_empty()
        && s.len() <= MAX_LINK_SPOOL_LEN
        && (lower.starts_with("https://") || lower.starts_with("http://"))
        && s.bytes().all(|b| b.is_ascii_graphic())
        && !s.contains('#')
}

impl GuestLink {
    /// The fragment, without the leading `#`.
    pub fn fragment(&self) -> String {
        format!(
            "k={}&e={}&s={}",
            self.key.to_base64url(),
            self.expires_at,
            encode_uri_component(&self.spool)
        )
    }

    /// The full link: `web` (anything after a `#` in it is dropped) plus the fragment.
    pub fn to_url(&self, web: &str) -> String {
        let base = web.split('#').next().unwrap_or(web);
        format!("{base}#{}", self.fragment())
    }

    /// Parses a link, or just its fragment (with or without the `#`). Only the fragment is
    /// read; unknown parameters are ignored, repeated ones refused.
    pub fn parse(link: &str) -> Result<Self> {
        let bad = |why: &str| ProtoError::Decode(format!("guest link {why}"));
        let fragment = match link.split_once('#') {
            Some((_, f)) => f,
            None => link,
        };
        let (mut key, mut expires, mut spool) = (None, None, None);
        for pair in fragment.split('&').filter(|p| !p.is_empty()) {
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
            let slot = match name {
                "k" => &mut key,
                "e" => &mut expires,
                "s" => &mut spool,
                _ => continue,
            };
            if slot.replace(value).is_some() {
                return Err(bad("repeats a parameter"));
            }
        }
        let key = GuestRoomKey::from_base64url(key.ok_or_else(|| bad("has no key"))?)?;
        let expires = expires.ok_or_else(|| bad("has no expiry"))?;
        if expires.is_empty() || expires.len() > 20 || !expires.bytes().all(|b| b.is_ascii_digit())
        {
            return Err(bad("has a bad expiry"));
        }
        let expires_at = expires
            .parse::<u64>()
            .ok()
            .filter(|&e| e <= MAX_LINK_EXPIRY)
            .ok_or_else(|| bad("has a bad expiry"))?;
        let spool = decode_form_component(spool.ok_or_else(|| bad("has no spool"))?)?;
        if !plausible_spool(&spool) {
            return Err(bad("has a bad spool URL"));
        }
        Ok(Self {
            key,
            spool,
            expires_at,
        })
    }
}

// ---- cards --------------------------------------------------------------------------------

pub const CARD_VERSION: u8 = 1;
/// Largest text card body (the mesh's inline text limit).
pub const MAX_CARD_TEXT: usize = 32 * 1024;
pub const MAX_CARD_LINK: usize = 8 * 1024;
pub const MAX_CARD_NAME: usize = 255;
pub const MAX_CARD_MIME: usize = 127;
/// Largest file in one card: what fits one envelope after the largest header (395 bytes).
pub const MAX_CARD_FILE: usize = MAX_ENVELOPE_PAYLOAD - 512;
const FIXED_HEADER: usize = 1 + 1 + 8 + 2 + 1;

const KIND_TEXT: u8 = 1;
const KIND_LINK: u8 = 2;
const KIND_FILE: u8 = 3;
const KIND_CLOSED: u8 = 4;

/// What a card carries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CardBody {
    Text(String),
    Link(String),
    File {
        /// As sent: untrusted. Use [`sanitize_card_name`] before showing or saving it.
        name: String,
        /// Lowercase `type/subtype`, or empty when unknown.
        mime: String,
        bytes: Vec<u8>,
    },
    /// The room's creator closed it: pages stop sending into it. Empty name, type and body.
    /// Like every card it is only as trustworthy as the link (anyone with it can write one).
    Closed,
}

/// One item in a guest room.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GuestCard {
    /// The writer's claimed creation time (ms since the epoch); display only.
    pub created_ms: u64,
    pub body: CardBody,
}

fn card_err(why: &str) -> ProtoError {
    ProtoError::Decode(format!("guest card {why}"))
}

/// Whether `s` is a lowercase `type/subtype` MIME type of RFC 6838 token characters.
pub fn is_valid_mime(s: &str) -> bool {
    let token = |t: &str| {
        !t.is_empty()
            && t.bytes().enumerate().all(|(i, b)| {
                b.is_ascii_lowercase()
                    || b.is_ascii_digit()
                    || (i > 0
                        && matches!(
                            b,
                            b'!' | b'#' | b'$' | b'&' | b'^' | b'_' | b'.' | b'+' | b'-'
                        ))
            })
    };
    s.len() <= MAX_CARD_MIME
        && s.split_once('/')
            .is_some_and(|(t, sub)| token(t) && token(sub))
}

/// Whether `s` is an `http(s)` URL of printable ASCII within [`MAX_CARD_LINK`].
pub fn is_valid_link(s: &str) -> bool {
    let lower = s.get(..8).unwrap_or(s).to_ascii_lowercase();
    let rest = if lower.starts_with("https://") {
        s.get(8..)
    } else if lower.starts_with("http://") {
        s.get(7..)
    } else {
        None
    };
    s.len() <= MAX_CARD_LINK
        && rest.is_some_and(|r| !r.is_empty())
        && s.bytes().all(|b| b.is_ascii_graphic())
}

/// A card's file name made safe to show and to save: [`crate::names::sanitize_file_name`], the
/// same rules as mesh file names (guest-web applies them too).
pub fn sanitize_card_name(name: &str) -> String {
    crate::names::sanitize_file_name(name)
}

impl GuestCard {
    pub fn text(text: impl Into<String>, created_ms: u64) -> Self {
        Self {
            created_ms,
            body: CardBody::Text(text.into()),
        }
    }

    /// Checks every field against the format's rules.
    pub fn validate(&self) -> Result<()> {
        match &self.body {
            CardBody::Text(t) if t.is_empty() => Err(card_err("has empty text")),
            CardBody::Text(t) if t.len() > MAX_CARD_TEXT => Err(card_err("text is too long")),
            CardBody::Link(l) if !is_valid_link(l) => Err(card_err("link is not an http(s) URL")),
            CardBody::File { name, .. } if name.is_empty() || name.len() > MAX_CARD_NAME => {
                Err(card_err("file name is empty or too long"))
            }
            CardBody::File { mime, .. } if !mime.is_empty() && !is_valid_mime(mime) => {
                Err(card_err("has a bad MIME type"))
            }
            CardBody::File { bytes, .. } if bytes.len() > MAX_CARD_FILE => {
                Err(card_err("file is too large"))
            }
            _ => Ok(()),
        }
    }

    pub fn encode(&self) -> Result<Vec<u8>> {
        self.validate()?;
        let (kind, name, mime, body): (u8, &str, &str, &[u8]) = match &self.body {
            CardBody::Text(t) => (KIND_TEXT, "", "", t.as_bytes()),
            CardBody::Link(l) => (KIND_LINK, "", "", l.as_bytes()),
            CardBody::File { name, mime, bytes } => (KIND_FILE, name, mime, bytes),
            CardBody::Closed => (KIND_CLOSED, "", "", &[]),
        };
        let name_len = u16::try_from(name.len()).map_err(|_| card_err("file name is too long"))?;
        let mime_len = u8::try_from(mime.len()).map_err(|_| card_err("has a bad MIME type"))?;
        let mut out = Vec::with_capacity(FIXED_HEADER + name.len() + mime.len() + body.len());
        out.push(CARD_VERSION);
        out.push(kind);
        out.extend_from_slice(&self.created_ms.to_be_bytes());
        out.extend_from_slice(&name_len.to_be_bytes());
        out.extend_from_slice(name.as_bytes());
        out.push(mime_len);
        out.extend_from_slice(mime.as_bytes());
        out.extend_from_slice(body);
        Ok(out)
    }

    /// Parses and validates a card; anything malformed, unknown or oversized is refused.
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let short = || card_err("is truncated");
        let (&version, rest) = bytes.split_first().ok_or_else(short)?;
        if version != CARD_VERSION {
            return Err(card_err("has an unknown version"));
        }
        let (&kind, rest) = rest.split_first().ok_or_else(short)?;
        let (created, rest) = rest.split_at_checked(8).ok_or_else(short)?;
        let created_ms = u64::from_be_bytes(created.try_into().map_err(|_| short())?);
        let (name_len, rest) = rest.split_at_checked(2).ok_or_else(short)?;
        let name_len = usize::from(u16::from_be_bytes(
            name_len.try_into().map_err(|_| short())?,
        ));
        let (name, rest) = rest.split_at_checked(name_len).ok_or_else(short)?;
        let (&mime_len, rest) = rest.split_first().ok_or_else(short)?;
        let (mime, body) = rest
            .split_at_checked(usize::from(mime_len))
            .ok_or_else(short)?;
        let utf8 = |b: &[u8]| {
            std::str::from_utf8(b)
                .map(str::to_owned)
                .map_err(|_| card_err("is not UTF-8"))
        };
        let card_body = match kind {
            KIND_TEXT | KIND_LINK | KIND_CLOSED if !name.is_empty() || !mime.is_empty() => {
                return Err(card_err("has a name on a text, link or closing card"));
            }
            KIND_CLOSED if !body.is_empty() => return Err(card_err("closing card has a body")),
            KIND_CLOSED => CardBody::Closed,
            KIND_TEXT => CardBody::Text(utf8(body)?),
            KIND_LINK => CardBody::Link(utf8(body)?),
            KIND_FILE => CardBody::File {
                name: utf8(name)?,
                mime: utf8(mime)?,
                bytes: body.to_vec(),
            },
            _ => return Err(card_err("has an unknown kind")),
        };
        let card = Self {
            created_ms,
            body: card_body,
        };
        card.validate()?;
        Ok(card)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::envelope::{open, seal, seal_with_nonce};
    use crate::keys::MeshSecret;
    use crate::pow;
    use crate::spool_auth::{RequestScope, SpoolMethod, sign_request, verify_request};

    fn hx(b: impl AsRef<[u8]>) -> String {
        hex::encode(b)
    }

    fn seq_key() -> GuestRoomKey {
        let mut bytes = [0u8; 32];
        for (i, b) in bytes.iter_mut().enumerate() {
            *b = u8::try_from(i).unwrap_or(0);
        }
        GuestRoomKey::from_bytes(bytes)
    }

    #[test]
    fn room_keys_are_deterministic_and_internally_consistent() {
        let key = seq_key();
        let (a, b) = (key.keys(), key.keys());
        assert_eq!(a.envelope_key, b.envelope_key);
        assert_eq!(a.mailbox_id, b.mailbox_id);
        assert_eq!(
            MailboxId::from_pubkey(&a.signing_key.verifying_key().to_bytes()),
            a.mailbox_id
        );
        assert_ne!(a.envelope_key.0, a.signing_key.to_bytes());
        assert_ne!(
            a.mailbox_id,
            GuestRoomKey::from_bytes([1; 32]).keys().mailbox_id
        );
    }

    #[test]
    fn room_keys_never_coincide_with_mesh_keys_from_the_same_bytes() {
        // Even if the same 32 bytes were (wrongly) used as both, the derived keys differ, so a
        // guest link can never open a mesh's envelopes or mailbox.
        let bytes = *seq_key().as_bytes();
        let room = GuestRoomKey::from_bytes(bytes).keys();
        let mesh = MeshSecret::from_bytes(bytes);
        assert_ne!(room.envelope_key, mesh.envelope_key());
        assert_ne!(room.mailbox_id, mesh.mailbox_id());
        for epoch in 0..3 {
            let spool = mesh.spool_keys(epoch);
            assert_ne!(room.envelope_key, spool.envelope_key);
            assert_ne!(room.mailbox_id, spool.mailbox_id);
        }
        assert_ne!(room.envelope_key.0, mesh.sync_auth_key());
        assert_ne!(ROOM_ENVELOPE_CONTEXT, ROOM_MAILBOX_AUTH_CONTEXT);
    }

    #[test]
    fn room_key_known_answer() {
        // Pins the derivation for other implementations (guest-web asserts the same values).
        let keys = seq_key().keys();
        assert_eq!(hx(keys.envelope_key.0), ROOM_ENVELOPE_KEY_KAT);
        assert_eq!(keys.mailbox_id.to_hex(), ROOM_MAILBOX_KAT);
    }

    const ROOM_ENVELOPE_KEY_KAT: &str =
        "3a81dff73026c4516a221a9e9c9a1b933d1c6c40650500ef2ae9dc5ee3796daf";
    const ROOM_MAILBOX_KAT: &str =
        "5de9685edd30b42188591d522ae96970e92bf2fe9bf2a1719e6c713024cb5891";

    #[test]
    fn debug_never_prints_the_key() {
        let key = GuestRoomKey::from_bytes([0xAB; 32]);
        assert!(!format!("{key:?}").contains("171"));
        assert!(!format!("{key:?}").to_lowercase().contains("ab"));
        assert!(!format!("{:?}", key.keys()).contains("envelope_key"));
    }

    #[test]
    fn base64url_keys_are_exact_and_canonical() -> Result<()> {
        let key = seq_key();
        let s = key.to_base64url();
        assert_eq!(s.len(), 43);
        assert_eq!(GuestRoomKey::from_base64url(&s)?, key);
        assert!(GuestRoomKey::from_base64url(&s[..42]).is_err());
        assert!(GuestRoomKey::from_base64url(&format!("{s}A")).is_err());
        assert!(GuestRoomKey::from_base64url(&format!("{s}=")).is_err());
        // Same 32 zero bytes, but a stray low bit in the last character.
        let zero = GuestRoomKey::from_bytes([0; 32]).to_base64url();
        assert_eq!(zero, "A".repeat(43));
        assert!(GuestRoomKey::from_base64url(&format!("{}B", "A".repeat(42))).is_err());
        assert!(
            GuestRoomKey::from_base64url("+/+/+/+/+/+/+/+/+/+/+/+/+/+/+/+/+/+/+/+/+/A").is_err()
        );
        Ok(())
    }

    fn link() -> GuestLink {
        GuestLink {
            key: seq_key(),
            spool: "https://spool.example.com:8443/spool".into(),
            expires_at: 1_800_003_600,
        }
    }

    #[test]
    fn link_round_trips_and_keeps_the_key_in_the_fragment_only() -> Result<()> {
        let url = link().to_url("https://guest.example/app/?q=1#old");
        let (before, after) = url.split_once('#').unwrap_or(("", ""));
        assert_eq!(before, "https://guest.example/app/?q=1");
        assert!(!before.contains(&seq_key().to_base64url()));
        assert!(after.contains(&seq_key().to_base64url()));
        assert_eq!(GuestLink::parse(&url)?, link());
        assert_eq!(GuestLink::parse(after)?, link());
        assert_eq!(GuestLink::parse(&format!("#{after}"))?, link());
        assert_eq!(GuestLink::parse(&format!("{after}&x=1&&"))?, link());
        Ok(())
    }

    #[test]
    fn link_parse_refuses_bad_or_ambiguous_links() {
        let good = link().fragment();
        let k = seq_key().to_base64url();
        for bad in [
            String::new(),
            format!("{good}&k={k}"),
            "e=1&s=https%3A%2F%2Fa".to_owned(),
            format!("k={k}&s=https%3A%2F%2Fa"),
            format!("k={k}&e=1"),
            format!("k={k}&e=-1&s=https%3A%2F%2Fa"),
            format!("k={k}&e=1x&s=https%3A%2F%2Fa"),
            format!("k={k}&e=99999999999999999999999&s=https%3A%2F%2Fa"),
            format!("k={k}&e=1&s=ftp%3A%2F%2Fa"),
            format!("k={k}&e=1&s=javascript%3Aalert(1)"),
            format!("k={k}&e=1&s=https%3A%2F%2Fa%23b"),
            format!("k={k}&e=1&s=https%3A%2F%2Fa%20b"),
            format!("k={k}&e=1&s=%ZZ"),
            format!("k={k}&e=1&s=%FF"),
            "k=short&e=1&s=https%3A%2F%2Fa".to_owned(),
        ] {
            assert!(GuestLink::parse(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn link_expiry_is_bounded_like_javascript_numbers() {
        let k = seq_key().to_base64url();
        let parse = |e: &str| GuestLink::parse(&format!("k={k}&e={e}&s=https%3A%2F%2Fa"));
        assert_eq!(
            parse(&MAX_LINK_EXPIRY.to_string()).map(|l| l.expires_at),
            Ok(MAX_LINK_EXPIRY)
        );
        assert!(parse(&(MAX_LINK_EXPIRY + 1).to_string()).is_err());
        assert!(parse(&u64::MAX.to_string()).is_err());
    }

    #[test]
    fn closing_cards_round_trip_and_carry_nothing() -> Result<()> {
        let closed = GuestCard {
            created_ms: 5,
            body: CardBody::Closed,
        };
        let bytes = closed.encode()?;
        assert_eq!(bytes.len(), FIXED_HEADER);
        assert_eq!(GuestCard::decode(&bytes)?, closed);
        let mut with_body = bytes.clone();
        with_body.push(b'x');
        assert!(GuestCard::decode(&with_body).is_err());
        Ok(())
    }

    #[test]
    fn uri_encoding_matches_encode_uri_component() {
        assert_eq!(
            encode_uri_component("https://a.b:8/p q?x=1&y=é#z"),
            "https%3A%2F%2Fa.b%3A8%2Fp%20q%3Fx%3D1%26y%3D%C3%A9%23z"
        );
        assert_eq!(encode_uri_component("-_.!~*'()"), "-_.!~*'()");
    }

    fn file_card() -> GuestCard {
        GuestCard {
            created_ms: 1_800_000_000_123,
            body: CardBody::File {
                name: "re\u{202E}fdp.exe".into(),
                mime: "application/pdf".into(),
                bytes: vec![0, 1, 2, 255],
            },
        }
    }

    #[test]
    fn cards_round_trip() -> Result<()> {
        for card in [
            GuestCard::text("héllo <b>wörld</b>", 7),
            GuestCard {
                created_ms: 0,
                body: CardBody::Link("https://example.com/?a=1".into()),
            },
            file_card(),
            GuestCard {
                created_ms: u64::MAX,
                body: CardBody::File {
                    name: "empty".into(),
                    mime: String::new(),
                    bytes: Vec::new(),
                },
            },
        ] {
            assert_eq!(GuestCard::decode(&card.encode()?)?, card);
        }
        Ok(())
    }

    #[test]
    fn cards_refuse_invalid_fields_on_encode() {
        let file = |name: &str, mime: &str, len: usize| GuestCard {
            created_ms: 0,
            body: CardBody::File {
                name: name.into(),
                mime: mime.into(),
                bytes: vec![0; len],
            },
        };
        for card in [
            GuestCard::text("", 0),
            GuestCard::text("x".repeat(MAX_CARD_TEXT + 1), 0),
            GuestCard {
                created_ms: 0,
                body: CardBody::Link("javascript:alert(1)".into()),
            },
            GuestCard {
                created_ms: 0,
                body: CardBody::Link("https://a b".into()),
            },
            GuestCard {
                created_ms: 0,
                body: CardBody::Link("https://".into()),
            },
            file("", "", 1),
            file(&"n".repeat(MAX_CARD_NAME + 1), "", 1),
            file("a", "Text/Plain", 1),
            file("a", "text/html; charset=utf-8", 1),
            file("a", "text", 1),
            file("a", "", MAX_CARD_FILE + 1),
        ] {
            assert!(card.encode().is_err(), "{card:?}");
        }
        assert!(
            GuestCard::text("x".repeat(MAX_CARD_TEXT), 0)
                .encode()
                .is_ok()
        );
    }

    #[test]
    fn cards_refuse_hostile_bytes_on_decode() -> Result<()> {
        let good = file_card().encode()?;
        assert!(GuestCard::decode(&[]).is_err());
        for cut in 0..(FIXED_HEADER + 10) {
            assert!(GuestCard::decode(&good[..cut]).is_err(), "{cut}");
        }
        let mut version = good.clone();
        version[0] = 2;
        assert!(GuestCard::decode(&version).is_err());
        let mut kind = good.clone();
        kind[1] = 9;
        assert!(GuestCard::decode(&kind).is_err());
        // A name length pointing past the end.
        let mut long_name = good.clone();
        long_name[10..12].copy_from_slice(&u16::MAX.to_be_bytes());
        assert!(GuestCard::decode(&long_name).is_err());
        // A text card carrying a name.
        let mut named_text = GuestCard::text("hi", 0).encode()?;
        named_text[11] = 1;
        named_text.insert(12, b'x');
        assert!(GuestCard::decode(&named_text).is_err());
        // Invalid UTF-8 text.
        let mut bad_utf8 = GuestCard::text("hi", 0).encode()?;
        bad_utf8.push(0xFF);
        assert!(GuestCard::decode(&bad_utf8).is_err());
        Ok(())
    }

    #[test]
    fn largest_file_card_fits_one_envelope() -> Result<()> {
        let card = GuestCard {
            created_ms: 0,
            body: CardBody::File {
                name: "n".repeat(MAX_CARD_NAME),
                mime: format!("a/{}", "b".repeat(MAX_CARD_MIME - 2)),
                bytes: vec![0; MAX_CARD_FILE],
            },
        };
        let encoded = card.encode()?;
        assert!(encoded.len() <= MAX_ENVELOPE_PAYLOAD);
        let keys = seq_key().keys();
        let sealed = seal(&keys.envelope_key, &keys.mailbox_id, &encoded)?;
        assert_eq!(
            GuestCard::decode(&open(&keys.envelope_key, &keys.mailbox_id, &sealed)?)?,
            card
        );
        Ok(())
    }

    #[test]
    fn card_names_use_the_shared_rules() {
        for [input, expected] in crate::names::sanitize_vectors() {
            assert_eq!(sanitize_card_name(&input), expected, "{input:?}");
        }
    }

    #[test]
    fn mime_and_link_rules() {
        for ok in [
            "text/plain",
            "image/svg+xml",
            "application/vnd.ms-excel",
            "a/b",
        ] {
            assert!(is_valid_mime(ok), "{ok}");
        }
        for bad in [
            "",
            "text",
            "/plain",
            "text/",
            "Text/plain",
            "text/plain;x=y",
            "+a/b",
            "a/b/c",
        ] {
            assert!(!is_valid_mime(bad), "{bad}");
        }
        for ok in ["http://a", "HTTPS://example.com/x?y#z"] {
            assert!(is_valid_link(ok), "{ok}");
        }
        for bad in [
            "",
            "http://",
            "https:/x",
            "ftp://a",
            "data:text/html,x",
            "https://a\u{0}b",
        ] {
            assert!(!is_valid_link(bad), "{bad}");
        }
    }

    // ---- cross-language vectors (apps/guest-web asserts the same file) -------------------

    const VECTORS_PATH: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/vectors/guest-v1.json");

    fn vectors() -> serde_json::Value {
        std::fs::read_to_string(VECTORS_PATH)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or(serde_json::Value::Null)
    }

    fn vector_str(path: &[&str]) -> String {
        let mut v = vectors();
        for p in path {
            v = v.get(p).cloned().unwrap_or(serde_json::Value::Null);
        }
        v.as_str().unwrap_or_default().to_owned()
    }

    const NOW: u64 = 1_800_000_000;
    const AUDIENCE: &str = "spool.example.com";

    /// Every value guest-web must reproduce byte for byte, computed by this implementation.
    fn computed_vectors() -> Result<serde_json::Value> {
        use serde_json::json;
        let key = seq_key();
        let keys = key.keys();
        let mesh = MeshSecret::from_bytes(*key.as_bytes());

        let cards = [
            (
                "text",
                GuestCard::text("héllo <b>wörld</b>\n", 1_800_000_000_001),
            ),
            (
                "text_bom",
                GuestCard::text("\u{FEFF}starts with a byte-order mark", 4),
            ),
            (
                "link",
                GuestCard {
                    created_ms: 1_800_000_000_002,
                    body: CardBody::Link("https://example.com/a?b=c#d".into()),
                },
            ),
            ("file", file_card()),
            (
                "closed",
                GuestCard {
                    created_ms: 1_800_000_000_003,
                    body: CardBody::Closed,
                },
            ),
        ];
        let mut card_vectors = Vec::new();
        for (name, card) in &cards {
            let mut v = json!({ "name": name, "created_ms": card.created_ms, "encoded": hx(card.encode()?) });
            match &card.body {
                CardBody::Text(t) => v["text"] = json!(t),
                CardBody::Link(l) => v["link"] = json!(l),
                CardBody::File { name, mime, bytes } => {
                    v["file_name"] = json!(name);
                    v["mime"] = json!(mime);
                    v["bytes"] = json!(hx(bytes));
                }
                CardBody::Closed => v["closed"] = json!(true),
            }
            card_vectors.push(v);
        }

        let nonce: [u8; 24] = std::array::from_fn(|i| 0xA0 + u8::try_from(i).unwrap_or(0));
        let payload = cards[0].1.encode()?;
        let sealed = seal_with_nonce(&keys.envelope_key, &keys.mailbox_id, &payload, nonce)?;

        let mut auth = Vec::new();
        for (method, name, subject, ttl) in [
            (
                SpoolMethod::Put,
                "put",
                *blake3::hash(&sealed).as_bytes(),
                3600,
            ),
            (SpoolMethod::List, "list", [0; 32], 0),
            (
                SpoolMethod::Get,
                "get",
                *blake3::hash(&sealed).as_bytes(),
                0,
            ),
            (
                SpoolMethod::Delete,
                "delete",
                *blake3::hash(&sealed).as_bytes(),
                0,
            ),
        ] {
            let scope = RequestScope {
                audience: AUDIENCE,
                method,
                subject,
                ttl_secs: ttl,
            };
            let signed = sign_request(&keys.signing_key, &scope, NOW)?;
            verify_request(&signed, &scope, &keys.mailbox_id, NOW)?;
            auth.push(json!({
                "method": name,
                "subject": hx(subject),
                "ttl_secs": ttl,
                "timestamp": NOW,
                "pubkey": signed.pubkey_hex(),
                "signature": signed.signature_hex(),
            }));
        }

        let epoch = pow::epoch_of(NOW);
        let mut pow_vectors = Vec::new();
        for bits in [8, 12] {
            let nonce =
                pow::solve(&keys.mailbox_id, epoch, bits).ok_or(ProtoError::InsufficientWork)?;
            pow_vectors.push(json!({ "mailbox_id": keys.mailbox_id.to_hex(), "epoch": epoch, "difficulty": bits, "nonce": nonce }));
        }

        let buckets: Vec<_> = [
            0usize, 4096, 4097, 65536, 65537, 262_144, 262_145, 1_048_576, 1_048_577, 26_214_404,
        ]
        .into_iter()
        .map(|n| json!([n, crate::envelope::bucket_size(n)]))
        .collect();

        let l = link();
        Ok(json!({
            "comment": "Generated by scrip-proto (guest.rs tests; SCRIP_WRITE_VECTORS=1 rewrites). apps/guest-web asserts the same values.",
            "room_key": hx(key.as_bytes()),
            "room_key_base64url": key.to_base64url(),
            "room": {
                "envelope_key": hx(keys.envelope_key.0),
                "mailbox_pubkey": hx(keys.signing_key.verifying_key().to_bytes()),
                "mailbox_id": keys.mailbox_id.to_hex(),
            },
            "mesh_from_same_bytes": {
                "envelope_key": hx(mesh.envelope_key().0),
                "mailbox_id": mesh.mailbox_id().to_hex(),
            },
            "link": {
                "web": "https://guest.example/app/",
                "spool": l.spool,
                "expires_at": l.expires_at,
                "url": l.to_url("https://guest.example/app/"),
                // Expiries around the 2^53 bound: [value, accepted].
                "expiry_bounds": [
                    [MAX_LINK_EXPIRY.to_string(), true],
                    [(MAX_LINK_EXPIRY + 1).to_string(), false],
                    [u64::MAX.to_string(), false],
                    ["0".to_owned(), true],
                ],
            },
            "cards": card_vectors,
            "envelope": {
                "nonce": hx(nonce),
                "payload": hx(&payload),
                "sealed": hx(&sealed),
            },
            "auth": { "audience": AUDIENCE, "mailbox_id": keys.mailbox_id.to_hex(), "requests": auth },
            "pow": pow_vectors,
            "buckets": buckets,
            "sanitize": crate::names::sanitize_vectors(),
        }))
    }

    #[test]
    fn guest_vectors_match_the_shared_file() -> Result<()> {
        let computed = computed_vectors()?;
        if std::env::var_os("SCRIP_WRITE_VECTORS").is_some() {
            let text = serde_json::to_string_pretty(&computed)
                .map_err(|e| ProtoError::Encode(e.to_string()))?;
            std::fs::write(VECTORS_PATH, format!("{text}\n"))
                .map_err(|e| ProtoError::Encode(e.to_string()))?;
        }
        assert_eq!(
            vectors(),
            computed,
            "run with SCRIP_WRITE_VECTORS=1 to regenerate"
        );
        Ok(())
    }

    #[test]
    fn vector_envelope_opens_and_its_card_decodes() -> Result<()> {
        let keys = seq_key().keys();
        let sealed = hex::decode(vector_str(&["envelope", "sealed"]))
            .map_err(|e| ProtoError::Decode(e.to_string()))?;
        let opened = open(&keys.envelope_key, &keys.mailbox_id, &sealed)?;
        assert_eq!(
            GuestCard::decode(&opened)?,
            GuestCard::text("héllo <b>wörld</b>\n", 1_800_000_000_001)
        );
        Ok(())
    }
}
