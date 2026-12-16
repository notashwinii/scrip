//! Guest rooms from the device side: create a room on a Blind Spool, drop items into it, read
//! what guests put back, and close it.
//!
//! A room is a random [`GuestRoomKey`] (never derived from or turned into the mesh secret) whose
//! envelopes live in its own spool mailbox, one [`GuestCard`] per envelope.
//!
//! **Trust model.** The link carries the whole room key, including the key that owns the
//! mailbox on the spool. Anyone holding the link can therefore read every item, add items,
//! **delete or replace** items, and upload envelopes that live up to the spool's maximum (48 h)
//! regardless of the room's lifetime. Nothing marks which items the room's creator wrote. It is
//! a shared drop box, not an authenticated conversation, so everything read from a room is
//! untrusted (cards are validated by [`GuestCard::decode`], names sanitized, sizes capped, and
//! nothing is ever opened automatically). Closing and expiry are honoured by cooperating clients
//! only; this device enforces them on the spool as far as it can by deleting again (below).
//!
//! **Lifetime.** A room lives `ttl` seconds (default 1 h, at most 24 h). This device uploads
//! every envelope with a signed `X-Scrip-TTL` of the room's remaining time (the spool's minimum
//! is 60 s), so its own items vanish with the room. Closing a room deletes everything in its
//! mailbox and leaves a [`CardBody::Closed`] marker that the guest page honours (it stops
//! sending). A closed or expired room is never read again, but its key is kept (in the local
//! database, never synced) so housekeeping can delete whatever a link holder puts in the
//! mailbox afterwards, every [`SWEEP_EVERY_SECS`], until [`RoomRecord::forget_at`]: the room's
//! expiry plus the spool's longest lifetime, after which anything uploaded before expiry is gone
//! anyway. Then the key is forgotten.
//!
//! **Reading replies.** Pulling an open room downloads the envelopes this device did not upload
//! and has not seen, one at a time (bounded per pull), and imports each valid card as an
//! ordinary item in the mesh feed credited to `guest room <ref>`, so it reaches the other
//! devices like any clip. The item's id is derived from the room and the envelope, so a pull
//! interrupted after an import never imports that envelope twice. Undecryptable or malformed
//! envelopes are skipped and remembered.

use std::time::Duration;

use bytes::Bytes;
use serde::{Deserialize, Serialize};
use zeroize::Zeroize;

use scrip_proto::envelope::{open, seal};
use scrip_proto::guest::{
    CardBody, GuestCard, GuestLink, MAX_ROOM_TTL_SECS, MIN_ROOM_TTL_SECS, is_valid_link,
};
use scrip_proto::{GuestRoomKey, GuestRoomKeys, pow};

use crate::error::{CoreError, Result};
use crate::spool::{Fetched, Listed, PutOutcome, Refusal, SpoolHttp, SpoolUrl};

/// Where guest links point unless configured otherwise (`scrip guest --web`, or the
/// `SCRIP_GUEST_WEB` environment variable): the project's hosted copy of `apps/guest-web` at
/// `https://scrip.widgo.dev/r/` (the site root is the project's landing page). Whoever serves the page can read rooms opened with it, so
/// self-host for full control.
pub const DEFAULT_GUEST_WEB: &str = "https://scrip.widgo.dev/r/";
/// Largest file one guest room item holds.
pub const MAX_GUEST_FILE: usize = scrip_proto::guest::MAX_CARD_FILE;
/// The spool's longest envelope lifetime: a link holder can make an envelope live this long.
pub const SPOOL_MAX_TTL_SECS: u64 = 48 * 60 * 60;
/// Margin for clock differences before a closed or expired room's key is forgotten.
pub const SWEEP_SLACK_SECS: u64 = 10 * 60;
/// How often housekeeping deletes stray envelopes from a closed or expired room.
pub const SWEEP_EVERY_SECS: u64 = 10 * 60;
/// Most envelopes one pull downloads per room.
pub const MAX_PULL_ENVELOPES: usize = 64;
/// Most envelope bytes one pull downloads per room.
pub const MAX_PULL_BYTES: u64 = 128 * 1024 * 1024;
const POW_TIMEOUT: Duration = Duration::from_secs(60);

fn now_secs() -> u64 {
    crate::spool::http::now_secs()
}

fn invalid(msg: impl Into<String>) -> CoreError {
    CoreError::Invalid(msg.into())
}

/// Validates the base URL of a guest page: `https` (plain `http` only for loopback), no
/// credentials, query or fragment. Returns it normalized.
pub fn parse_web_url(input: &str) -> Result<String> {
    let bad = |why: &str| invalid(format!("guest page URL {why}"));
    let url = url::Url::parse(input.trim()).map_err(|e| bad(&format!("is invalid: {e}")))?;
    let loopback = match url.host() {
        Some(url::Host::Domain(d)) => d.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => return Err(bad("needs a host")),
    };
    match url.scheme() {
        "https" => {}
        "http" if loopback => {}
        _ => return Err(bad("must use https (plain http only for loopback)")),
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(bad("must not carry credentials"));
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(bad("must not have a query or fragment"));
    }
    if url.as_str().len() > 1024 {
        return Err(bad("is too long"));
    }
    Ok(url.as_str().to_owned())
}

/// Parses a room lifetime: plain seconds or a number with `s`, `m` or `h` (`90s`, `30m`, `1h`,
/// `24h`), between one minute and one day.
pub fn parse_ttl(input: &str) -> Result<u64> {
    let s = input.trim().to_ascii_lowercase();
    let (digits, unit) = match s.char_indices().last() {
        Some((i, 's')) => (&s[..i], 1),
        Some((i, 'm')) => (&s[..i], 60),
        Some((i, 'h')) => (&s[..i], 3600),
        _ => (s.as_str(), 1),
    };
    let secs = digits
        .parse::<u64>()
        .ok()
        .and_then(|n| n.checked_mul(unit))
        .ok_or_else(|| invalid(format!("bad room lifetime {input:?} (try 1h or 30m)")))?;
    check_ttl(secs)?;
    Ok(secs)
}

pub fn check_ttl(secs: u64) -> Result<()> {
    if (MIN_ROOM_TTL_SECS..=MAX_ROOM_TTL_SECS).contains(&secs) {
        Ok(())
    } else {
        Err(invalid("a guest room lives between 1 minute and 24 hours"))
    }
}

/// The card a shared text becomes: a lone `http(s)` URL is a link, anything else text.
pub fn text_card(text: &str, created_ms: u64) -> Result<GuestCard> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(invalid("nothing to share"));
    }
    let body = if is_valid_link(trimmed) && url::Url::parse(trimmed).is_ok() {
        CardBody::Link(trimmed.to_owned())
    } else {
        CardBody::Text(text.to_owned())
    };
    let card = GuestCard { created_ms, body };
    card.validate().map_err(|e| invalid(e.to_string()))?;
    Ok(card)
}

/// One room this device created, as stored locally (the key is zeroized when dropped).
#[derive(Clone, Serialize, Deserialize)]
pub struct RoomRecord {
    /// The room key, base64url.
    key: String,
    pub spool: String,
    pub web: String,
    pub created_at: u64,
    pub expires_at: u64,
    /// Envelopes this device uploaded (hex ids).
    #[serde(default)]
    pub own: Vec<String>,
    /// Envelopes already imported or refused (hex ids).
    #[serde(default)]
    pub seen: Vec<String>,
    /// When this device closed the room (unix seconds).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed_at: Option<u64>,
    /// The closing marker this device left (hex id), spared by sweeps.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub marker: Option<String>,
    /// When housekeeping last deleted stray envelopes (unix seconds).
    #[serde(default)]
    pub swept_at: u64,
}

impl Drop for RoomRecord {
    fn drop(&mut self) {
        self.key.zeroize();
    }
}

impl std::fmt::Debug for RoomRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RoomRecord")
            .field("spool", &self.spool)
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

impl RoomRecord {
    pub fn new(key: &GuestRoomKey, spool: &SpoolUrl, web: &str, now: u64, ttl: u64) -> Self {
        Self {
            key: key.to_base64url(),
            spool: spool.as_str().to_owned(),
            web: web.to_owned(),
            created_at: now,
            expires_at: now.saturating_add(ttl),
            own: Vec::new(),
            seen: Vec::new(),
            closed_at: None,
            marker: None,
            swept_at: 0,
        }
    }

    pub fn key(&self) -> Result<GuestRoomKey> {
        Ok(GuestRoomKey::from_base64url(&self.key)?)
    }

    /// The mailbox id, hex: rooms are referred to by its first characters.
    pub fn mailbox_hex(&self) -> Result<String> {
        Ok(self.key()?.keys().mailbox_id.to_hex())
    }

    pub fn link(&self) -> Result<String> {
        Ok(GuestLink {
            key: self.key()?,
            spool: self.spool.clone(),
            expires_at: self.expires_at,
        }
        .to_url(&self.web))
    }

    pub fn is_expired(&self, now: u64) -> bool {
        now >= self.expires_at
    }

    /// Open: neither closed nor expired. Only open rooms are written to or read.
    pub fn is_open(&self, now: u64) -> bool {
        self.closed_at.is_none() && !self.is_expired(now)
    }

    /// When the key is forgotten: after anything a link holder could have uploaded before the
    /// room's expiry has expired on the spool.
    pub fn forget_at(&self) -> u64 {
        self.expires_at
            .saturating_add(SPOOL_MAX_TTL_SECS)
            .saturating_add(SWEEP_SLACK_SECS)
    }

    /// Whether housekeeping should delete stray envelopes now.
    pub fn sweep_due(&self, now: u64) -> bool {
        !self.is_open(now)
            && now < self.forget_at()
            && now >= self.swept_at.saturating_add(SWEEP_EVERY_SECS)
    }

    pub fn state(&self, now: u64) -> RoomState {
        match (self.closed_at, self.is_expired(now)) {
            (Some(_), _) => RoomState::Closed,
            (None, true) => RoomState::Expired,
            (None, false) => RoomState::Open,
        }
    }

    pub fn view(&self) -> Result<GuestRoomView> {
        Ok(GuestRoomView {
            state: self.state(now_secs()),
            room: self.mailbox_hex()?.chars().take(8).collect(),
            url: self.link()?,
            spool: self.spool.clone(),
            created_at: self.created_at,
            expires_at: self.expires_at,
            sent: self.own.len(),
            received: self.seen.len(),
        })
    }

    /// A client for this room's mailbox.
    pub fn open(&self) -> Result<GuestRoom> {
        GuestRoom::new(self.key()?, &SpoolUrl::parse(&self.spool)?, self.expires_at)
    }
}

/// Where a room is in its life.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoomState {
    Open,
    /// Closed by this device; strays are deleted until the key is forgotten.
    Closed,
    /// Past its lifetime; strays are deleted until the key is forgotten.
    Expired,
}

impl RoomState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Closed => "closed",
            Self::Expired => "expired",
        }
    }
}

/// What a person sees of a room.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuestRoomView {
    /// Short reference (the start of the mailbox id).
    pub room: String,
    pub state: RoomState,
    /// The link to give the guest. It contains the whole room key: anyone holding it can read,
    /// add, delete and replace items.
    pub url: String,
    pub spool: String,
    pub created_at: u64,
    pub expires_at: u64,
    /// Items this device put in the room.
    pub sent: usize,
    /// Envelopes from others already handled (imported or refused).
    pub received: usize,
}

/// Every room this device created and has not forgotten.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct GuestRooms {
    pub rooms: Vec<RoomRecord>,
}

impl GuestRooms {
    pub fn load(bytes: Option<&[u8]>) -> Result<Self> {
        match bytes {
            None | Some([]) => Ok(Self::default()),
            Some(b) => serde_json::from_slice(b)
                .map_err(|e| invalid(format!("stored guest rooms are unreadable: {e}"))),
        }
    }

    pub fn to_bytes(&self) -> Result<Vec<u8>> {
        serde_json::to_vec(self).map_err(|e| invalid(e.to_string()))
    }

    /// Forgets rooms past [`RoomRecord::forget_at`] (their keys with them). Returns how many.
    pub fn prune(&mut self, now: u64) -> usize {
        let before = self.rooms.len();
        self.rooms.retain(|r| now < r.forget_at());
        before - self.rooms.len()
    }

    /// The index of the room whose mailbox id starts with `reference` (4+ hex characters).
    pub fn find(&self, reference: &str) -> Result<usize> {
        let reference = reference.trim().to_ascii_lowercase();
        if reference.len() < 4 || !reference.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(invalid(
                "a room reference is at least 4 hex characters (see `scrip guest list`)",
            ));
        }
        let mut found = None;
        for (i, room) in self.rooms.iter().enumerate() {
            if room.mailbox_hex()?.starts_with(&reference) {
                if found.is_some() {
                    return Err(invalid(format!("room {reference} is ambiguous")));
                }
                found = Some(i);
            }
        }
        found.ok_or_else(|| invalid(format!("no open guest room {reference}")))
    }
}

/// One envelope read from a room.
#[derive(Debug)]
pub enum RoomEntry {
    Card(GuestCard),
    /// Could not be opened or parsed: not from this room's key, or malformed.
    Refused(String),
}

/// A client for one room's mailbox (used by the creating device, and by native guests and
/// tests to play the guest's part).
#[derive(Debug)]
pub struct GuestRoom {
    keys: GuestRoomKeys,
    http: SpoolHttp,
    expires_at: u64,
}

impl GuestRoom {
    pub fn new(key: GuestRoomKey, spool: &SpoolUrl, expires_at: u64) -> Result<Self> {
        Ok(Self {
            keys: key.keys(),
            http: SpoolHttp::new(spool.clone())?,
            expires_at,
        })
    }

    /// Joins a room from its link, as a guest would.
    pub fn from_link(link: &str) -> Result<Self> {
        let link = GuestLink::parse(link)?;
        Self::new(
            link.key.clone(),
            &SpoolUrl::parse(&link.spool)?,
            link.expires_at,
        )
    }

    pub fn keys(&self) -> &GuestRoomKeys {
        &self.keys
    }

    pub fn expires_at(&self) -> u64 {
        self.expires_at
    }

    /// Seals and uploads one card with the room's remaining lifetime, solving the spool's
    /// proof of work when it asks (a room's first upload). Returns the envelope id.
    pub async fn post(&self, card: &GuestCard) -> Result<[u8; 32]> {
        let payload = card.encode()?;
        let sealed = seal(&self.keys.envelope_key, &self.keys.mailbox_id, &payload)?;
        let id = *blake3::hash(&sealed).as_bytes();
        let sealed = Bytes::from(sealed);
        let mut nonce: Option<(u64, u64)> = None;
        for _ in 0..3 {
            let now = now_secs();
            if now >= self.expires_at {
                return Err(invalid("this guest room has expired"));
            }
            let ttl = (self.expires_at - now).max(MIN_ROOM_TTL_SECS);
            let epoch = pow::epoch_of(now);
            let pow_nonce = nonce.filter(|(e, _)| *e == epoch).map(|(_, n)| n);
            match self
                .http
                .put_with_ttl(&self.keys, sealed.clone(), now, pow_nonce, ttl)
                .await?
            {
                PutOutcome::Stored { .. } => return Ok(id),
                PutOutcome::AlreadyDelivered => {
                    return Err(CoreError::Spool(
                        "this item was already put in the room and deleted".into(),
                    ));
                }
                PutOutcome::Refused(Refusal::Full(m) | Refusal::Busy(m) | Refusal::Rejected(m)) => {
                    return Err(CoreError::Spool(m));
                }
                PutOutcome::PowRequired(bits) if bits > pow::MAX_CLIENT_DIFFICULTY => {
                    return Err(CoreError::Spool(format!(
                        "proof of work too hard: the spool demands {bits} bits"
                    )));
                }
                PutOutcome::PowRequired(bits) => {
                    let mailbox = self.keys.mailbox_id;
                    let epoch = pow::epoch_of(now_secs());
                    let search =
                        tokio::task::spawn_blocking(move || pow::solve(&mailbox, epoch, bits));
                    let found = tokio::time::timeout(POW_TIMEOUT, search)
                        .await
                        .map_err(|_| CoreError::Spool("proof of work took too long".into()))?
                        .map_err(|e| CoreError::Spool(e.to_string()))?
                        .ok_or_else(|| CoreError::Spool("proof of work too hard".into()))?;
                    nonce = Some((epoch, found));
                }
            }
        }
        Err(CoreError::Spool(
            "the spool keeps refusing the proof of work".into(),
        ))
    }

    /// The room's live envelopes, soonest to expire first.
    pub async fn list(&self) -> Result<Vec<Listed>> {
        let mut listed = self.http.list(&self.keys).await?;
        listed.sort_by_key(|l| (l.expires_at, l.id));
        Ok(listed)
    }

    /// Downloads and opens one envelope. `Ok(None)` when it is gone; a download problem is an
    /// error (worth retrying), an unreadable envelope is [`RoomEntry::Refused`].
    pub async fn read(&self, listed: &Listed) -> Result<Option<RoomEntry>> {
        let bytes = match self.http.get(&self.keys, listed).await? {
            Fetched::Bytes(b) => b,
            Fetched::Gone => return Ok(None),
            Fetched::Bad(why) => return Err(CoreError::Spool(why)),
        };
        let entry = match open(&self.keys.envelope_key, &self.keys.mailbox_id, &bytes)
            .and_then(|plain| GuestCard::decode(&plain))
        {
            Ok(card) => RoomEntry::Card(card),
            Err(e) => RoomEntry::Refused(e.to_string()),
        };
        Ok(Some(entry))
    }

    /// Deletes every envelope in the room except `keep`. Returns how many were deleted.
    pub async fn delete_all(&self, keep: Option<&str>) -> Result<usize> {
        let mut deleted = 0;
        for listed in self.http.list(&self.keys).await? {
            if keep == Some(hex::encode(listed.id).as_str()) {
                continue;
            }
            if self.http.delete(&self.keys, &listed.id).await? {
                deleted += 1;
            }
        }
        Ok(deleted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ttl_parsing() -> Result<()> {
        assert_eq!(parse_ttl("1h")?, 3600);
        assert_eq!(parse_ttl("24H")?, 86_400);
        assert_eq!(parse_ttl(" 30m ")?, 1800);
        assert_eq!(parse_ttl("90s")?, 90);
        assert_eq!(parse_ttl("600")?, 600);
        for bad in [
            "",
            "h",
            "59s",
            "25h",
            "1d",
            "-1h",
            "1.5h",
            "99999999999999999999h",
        ] {
            assert!(parse_ttl(bad).is_err(), "{bad}");
        }
        Ok(())
    }

    #[test]
    fn closed_rooms_are_swept_on_a_schedule_until_forgotten() -> Result<()> {
        let spool = SpoolUrl::parse("https://spool.example.com")?;
        let mut room = RoomRecord::new(
            &GuestRoomKey::from_bytes([3; 32]),
            &spool,
            "https://g/",
            1000,
            3600,
        );
        assert!(room.is_open(1000) && !room.sweep_due(1000));
        room.closed_at = Some(1100);
        room.swept_at = 1100;
        assert_eq!(room.state(1100), RoomState::Closed);
        assert!(!room.sweep_due(1100 + SWEEP_EVERY_SECS - 1));
        assert!(room.sweep_due(1100 + SWEEP_EVERY_SECS));
        assert_eq!(
            room.forget_at(),
            4600 + SPOOL_MAX_TTL_SECS + SWEEP_SLACK_SECS
        );
        assert!(!room.sweep_due(room.forget_at()));
        Ok(())
    }

    #[test]
    fn web_urls_are_validated() -> Result<()> {
        assert_eq!(parse_web_url("https://g.example")?, "https://g.example/");
        assert_eq!(
            parse_web_url("https://g.example/app/")?,
            "https://g.example/app/"
        );
        assert_eq!(
            parse_web_url("http://localhost:5173/")?,
            "http://localhost:5173/"
        );
        parse_web_url(DEFAULT_GUEST_WEB)?;
        for bad in [
            "http://g.example/",
            "ftp://g.example/",
            "https://u:p@g.example/",
            "https://g.example/?x=1",
            "https://g.example/#k=1",
            "javascript:alert(1)",
            "not a url",
        ] {
            assert!(parse_web_url(bad).is_err(), "{bad}");
        }
        Ok(())
    }

    #[test]
    fn default_guest_page_is_the_dedicated_origin() {
        assert_eq!(DEFAULT_GUEST_WEB, "https://scrip.widgo.dev/r/");
        assert!(parse_web_url(DEFAULT_GUEST_WEB).is_ok());
        assert!(!DEFAULT_GUEST_WEB.contains("github.io"));
    }

    #[test]
    fn texts_become_links_only_when_they_are_lone_urls() -> Result<()> {
        assert!(matches!(
            text_card(" https://example.com/x ", 1)?.body,
            CardBody::Link(ref l) if l == "https://example.com/x"
        ));
        assert!(matches!(
            text_card("see https://example.com", 1)?.body,
            CardBody::Text(_)
        ));
        assert!(text_card("   ", 1).is_err());
        assert!(text_card(&"x".repeat(40 * 1024), 1).is_err());
        Ok(())
    }

    #[test]
    fn rooms_store_prune_and_resolve() -> Result<()> {
        let spool = SpoolUrl::parse("https://spool.example.com")?;
        let a = GuestRoomKey::from_bytes([1; 32]);
        let b = GuestRoomKey::from_bytes([2; 32]);
        let mut rooms = GuestRooms {
            rooms: vec![
                RoomRecord::new(&a, &spool, DEFAULT_GUEST_WEB, 100, 3600),
                RoomRecord::new(&b, &spool, DEFAULT_GUEST_WEB, 100, 60),
            ],
        };
        let loaded = GuestRooms::load(Some(&rooms.to_bytes()?))?;
        assert_eq!(loaded.rooms.len(), 2);
        assert_eq!(loaded.rooms[0].key()?, a);
        let a_hex = a.keys().mailbox_id.to_hex();
        assert_eq!(rooms.find(&a_hex[..8])?, 0);
        assert_eq!(rooms.find(&a_hex[..4].to_ascii_uppercase())?, 0);
        assert!(rooms.find("abc").is_err());
        assert!(rooms.find("zzzz").is_err());
        // Expired rooms are kept (to sweep strays) until expiry plus the spool's longest life.
        let b_forget = 160 + SPOOL_MAX_TTL_SECS + SWEEP_SLACK_SECS;
        assert!(rooms.rooms[1].sweep_due(SWEEP_EVERY_SECS));
        assert!(!rooms.rooms[1].is_open(160) && rooms.rooms[0].is_open(160));
        assert_eq!(rooms.rooms[1].state(160), RoomState::Expired);
        assert_eq!(rooms.prune(b_forget - 1), 0);
        assert_eq!(rooms.prune(b_forget), 1);
        assert_eq!(rooms.rooms.len(), 1);
        assert!(rooms.find(&b.keys().mailbox_id.to_hex()[..8]).is_err());

        let view = rooms.rooms[0].view()?;
        assert_eq!(view.room, &a_hex[..8]);
        let (page, fragment) = view.url.split_once('#').unwrap_or_default();
        assert_eq!(page, DEFAULT_GUEST_WEB);
        assert!(!page.contains(&a.to_base64url()));
        assert_eq!(GuestLink::parse(fragment)?.key, a);
        assert!(!format!("{:?}", rooms.rooms[0]).contains(&a.to_base64url()));
        assert!(GuestRooms::load(Some(b"{not json")).is_err());
        assert!(GuestRooms::load(None)?.rooms.is_empty());
        Ok(())
    }
}
