//! Everything the frontend can ask for, as plain async methods on [`Scrip`]. The Tauri command
//! handlers in [`crate::handlers`] only unwrap their arguments and call these, so the same
//! layer serves the desktop app, the mobile app (with an in-process backend), and the tests
//! (which drive it with no window at all).

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use scrip_core::service::{Request, Response};

use crate::backend::{Backend, FileSource};
use crate::error::{CommandError, CommandResult};
use crate::pairing::{NativeConfirm, PairingSession, PairingSink, Role, check_session_id};
use crate::view::{
    DeviceInfo, InviteResult, ItemView, JoinResult, PeerSync, SpoolView, StatusView, SyncView,
};

/// Feed entries shown when the frontend does not say how many.
pub const DEFAULT_FEED_LIMIT: u32 = 200;
/// Most feed entries one request returns.
pub const MAX_FEED_LIMIT: u32 = 1000;
/// Cancellations remembered for sessions that had not started yet.
const EARLY_CANCELS: usize = 16;

pub struct Scrip {
    backend: Backend,
    /// The app's own data directories (its keys and database): a file under one of them is
    /// never added, so nothing in the window's power can put them on other devices.
    own_data_dirs: Vec<PathBuf>,
    /// Directories inside an own data directory that other software fills: the outbox an App
    /// Intent leaves a payload in. A file there was written from outside the app, so it is the
    /// person's to add; the rest of the data directory stays refused.
    handed_in_dirs: Vec<PathBuf>,
    /// The pairing in progress, if any (one at a time).
    pairing: Mutex<Option<Arc<PairingSession>>>,
    /// Sessions cancelled before their request registered them (the window may cancel while
    /// its invite or join call is still on its way).
    early_cancels: Mutex<VecDeque<String>>,
    /// Asks for the pairing code in a system dialog, where one exists.
    native_confirm: Option<NativeConfirm>,
}

impl Scrip {
    pub fn new(backend: Backend) -> Self {
        Self {
            backend,
            own_data_dirs: Vec::new(),
            handed_in_dirs: Vec::new(),
            pairing: Mutex::new(None),
            early_cancels: Mutex::new(VecDeque::new()),
            native_confirm: None,
        }
    }

    /// Refuses files under these directories (the app's own data). On a phone the service keeps
    /// its keys and database there, so a path pointing into them must never be read.
    #[must_use]
    pub fn with_own_data_dirs(mut self, dirs: impl IntoIterator<Item = PathBuf>) -> Self {
        self.own_data_dirs = dirs.into_iter().collect();
        self
    }

    /// Allows files under these directories even though they sit inside an own data directory.
    /// Only the outbox an App Intent fills should be named here: everything else in the app's
    /// data (its keys, its database) must stay unreadable as a clip.
    #[must_use]
    pub fn with_handed_in_dirs(mut self, dirs: impl IntoIterator<Item = PathBuf>) -> Self {
        self.handed_in_dirs = dirs.into_iter().collect();
        self
    }

    /// Confirms pairing codes with `confirm` (a system dialog) instead of the window.
    #[must_use]
    pub fn with_native_confirm(mut self, confirm: NativeConfirm) -> Self {
        self.native_confirm = Some(confirm);
        self
    }

    /// Makes sure `scripd` answers (starting it if needed), then returns the status.
    pub async fn connect(&self) -> CommandResult<StatusView> {
        self.backend.connect().await?;
        self.status().await
    }

    pub async fn status(&self) -> CommandResult<StatusView> {
        match self.backend.call(Request::Status).await? {
            Response::Status(s) => Ok(s.into()),
            other => Err(unexpected(&other)),
        }
    }

    pub async fn devices(&self) -> CommandResult<Vec<DeviceInfo>> {
        match self.backend.call(Request::Devices).await? {
            Response::Devices { devices } => Ok(devices.into_iter().map(Into::into).collect()),
            other => Err(unexpected(&other)),
        }
    }

    /// The feed, newest first (pinned order is the frontend's), optionally searched.
    pub async fn feed(
        &self,
        query: Option<String>,
        limit: Option<u32>,
    ) -> CommandResult<Vec<ItemView>> {
        match self.backend.call(list_request(query, limit)).await? {
            Response::Items { items, not_here } => Ok(items
                .iter()
                .map(|item| ItemView::from_item(item, !not_here.contains(&item.id)))
                .collect()),
            other => Err(unexpected(&other)),
        }
    }

    /// One item by id (or unique suffix).
    pub async fn item(&self, id: &str) -> CommandResult<ItemView> {
        match self
            .backend
            .call(Request::Get { id: id.to_owned() })
            .await?
        {
            Response::Item { item } => Ok(ItemView::from_item(&item, false)),
            other => Err(unexpected(&other)),
        }
    }

    /// Adds a clip: a lone http(s) URL becomes a link, anything else text.
    pub async fn add_text(&self, text: String) -> CommandResult<ItemView> {
        match self.backend.call(add_request(text)?).await? {
            Response::Item { item } => Ok(ItemView::from_item(&item, true)),
            other => Err(unexpected(&other)),
        }
    }

    pub async fn add_file(&self, path: &Path) -> CommandResult<ItemView> {
        refuse_own_data(path, &self.own_data_dirs, &self.handed_in_dirs)?;
        let item = self.backend.add_file(path).await?;
        Ok(ItemView::from_item(&item, true))
    }

    /// Adds the regular file at `path` under `name`, still refusing Scrip's own data.
    pub async fn add_file_as(&self, path: &Path, name: &str) -> CommandResult<ItemView> {
        refuse_own_data(path, &self.own_data_dirs, &self.handed_in_dirs)?;
        let item = self.backend.add_file_as(path, name).await?;
        Ok(ItemView::from_item(&item, true))
    }

    /// Adds a file item named `name` from an open source (e.g. a file shared from another app).
    pub async fn add_stream(&self, name: &str, source: FileSource) -> CommandResult<ItemView> {
        let item = self.backend.add_stream(name, source).await?;
        Ok(ItemView::from_item(&item, true))
    }

    pub async fn pin(&self, id: String, pinned: bool) -> CommandResult<()> {
        self.done(Request::Pin { id, pinned }).await
    }

    pub async fn burn(&self, id: String) -> CommandResult<()> {
        self.done(Request::Burn { id }).await
    }

    pub async fn pad(&self) -> CommandResult<String> {
        match self.backend.call(Request::Pad).await? {
            Response::Pad { text } => Ok(text),
            other => Err(unexpected(&other)),
        }
    }

    /// Replaces the scratchpad with `text`. With `base` (the text the editor started from) it
    /// fails with [`crate::error::ErrorKind::Conflict`] if another device changed the
    /// scratchpad since, changing nothing.
    pub async fn set_pad(&self, text: String, base: Option<String>) -> CommandResult<()> {
        self.done(Request::SetPad { text, base }).await
    }

    pub async fn sync(&self) -> CommandResult<SyncView> {
        match self.backend.call(Request::Sync).await? {
            Response::Synced { results, spool } => Ok(SyncView {
                peers: results.into_iter().map(PeerSync::from).collect(),
                spool: spool.map(SpoolView::from),
            }),
            other => Err(unexpected(&other)),
        }
    }

    /// Sets the mesh's spool URL for every device; `None` or blank turns it off.
    pub async fn set_spool(&self, url: Option<String>) -> CommandResult<()> {
        self.done(spool_request(url)).await
    }

    /// Removes another device from the mesh and rotates the secret. The removed device keeps
    /// what it already has; it just cannot sync or open new spool drops.
    pub async fn remove_device(&self, node_id: String) -> CommandResult<()> {
        match self
            .backend
            .call(Request::RemoveDevice { device: node_id })
            .await?
        {
            Response::Removed { .. } => Ok(()),
            other => Err(unexpected(&other)),
        }
    }

    /// Dismisses the warning about a contested removal.
    pub async fn dismiss_removal_conflict(&self) -> CommandResult<()> {
        self.done(Request::DismissRemovalConflict).await
    }

    /// Leaves the mesh: another device removes this one, then this device is wiped and starts
    /// again unpaired.
    pub async fn leave_mesh(&self) -> CommandResult<()> {
        match self.backend.call(Request::Leave).await? {
            Response::Left { .. } => Ok(()),
            other => Err(unexpected(&other)),
        }
    }

    /// Saves file item `id` to `target`, downloading it from another device first if needed.
    pub async fn save_file(&self, id: &str, target: &Path) -> CommandResult<PathBuf> {
        let (_, path) = self.backend.save_file(id, target).await?;
        Ok(path)
    }

    /// An image clip's bytes for the clipboard; see [`Backend::read_image_bytes`].
    pub async fn read_image_bytes(&self, id: &str) -> CommandResult<Vec<u8>> {
        self.backend.read_image_bytes(id).await
    }

    /// Writes file item `id` into `out`, a destination already open for writing (a document the
    /// person created in the system's file picker). Returns the bytes written.
    pub async fn write_file_into(&self, id: &str, out: std::fs::File) -> CommandResult<u64> {
        self.backend.write_file_into(id, out).await
    }

    /// Invites another device as pairing session `session` (an id the window chose): `sink`
    /// receives the session id, the invite, then the code to compare.
    pub async fn invite(
        &self,
        session: &str,
        sink: Arc<dyn PairingSink>,
    ) -> CommandResult<InviteResult> {
        let session = self.begin_pairing(session, Role::Inviter, sink)?;
        let result = self
            .backend
            .call_pairing(Request::Invite, session.clone())
            .await;
        self.end_pairing(&session);
        match result? {
            Response::Approved { peer_name, .. } => Ok(InviteResult { peer_name }),
            other => Err(unexpected(&other)),
        }
    }

    /// Joins the mesh behind `ticket` as pairing session `session`: `sink` receives the
    /// session id, then the code to compare.
    pub async fn join(
        &self,
        ticket: &str,
        session: &str,
        sink: Arc<dyn PairingSink>,
    ) -> CommandResult<JoinResult> {
        let request = join_request(ticket)?;
        let session = self.begin_pairing(session, Role::Joiner, sink)?;
        let result = self.backend.call_pairing(request, session.clone()).await;
        self.end_pairing(&session);
        match result? {
            Response::Joined { synced, .. } => Ok(JoinResult { synced }),
            other => Err(unexpected(&other)),
        }
    }

    /// Answers pairing session `session`'s question; `false` if that session is not running
    /// or nothing is waiting for an answer.
    pub fn answer_pairing(&self, session: &str, approve: bool) -> bool {
        self.current_pairing()
            .filter(|s| s.id() == session)
            .is_some_and(|s| s.answer(approve))
    }

    /// Abandons pairing session `session`, declining any open question. A session that has
    /// not started yet is cancelled as soon as it starts; another session is left alone.
    pub fn cancel_pairing(&self, session: &str) {
        let mut current = self.lock_pairing();
        if current.as_ref().is_some_and(|s| s.id() == session) {
            if let Some(s) = current.take() {
                s.cancel();
            }
            return;
        }
        drop(current);
        let mut early = self.early_cancels.lock().unwrap_or_else(|e| e.into_inner());
        if early.len() >= EARLY_CANCELS {
            early.pop_front();
        }
        early.push_back(session.to_owned());
    }

    /// Abandons whatever pairing is running (the window was hidden).
    pub fn cancel_current_pairing(&self) {
        if let Some(session) = self.lock_pairing().take() {
            session.cancel();
        }
    }

    fn begin_pairing(
        &self,
        id: &str,
        role: Role,
        sink: Arc<dyn PairingSink>,
    ) -> CommandResult<Arc<PairingSession>> {
        check_session_id(id)?;
        let session = PairingSession::new(id, role, sink, self.native_confirm.clone());
        if let Some(older) = self.lock_pairing().replace(session.clone()) {
            older.cancel();
        }
        // A cancel that arrived before this session was registered still counts.
        let mut early = self.early_cancels.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(at) = early.iter().position(|c| c == id) {
            early.remove(at);
            drop(early);
            session.cancel();
            self.end_pairing(&session);
            return Err(CommandError::cancelled());
        }
        Ok(session)
    }

    fn end_pairing(&self, session: &Arc<PairingSession>) {
        let mut current = self.lock_pairing();
        if current.as_ref().is_some_and(|c| Arc::ptr_eq(c, session)) {
            *current = None;
        }
    }

    fn current_pairing(&self) -> Option<Arc<PairingSession>> {
        self.lock_pairing().clone()
    }

    fn lock_pairing(&self) -> std::sync::MutexGuard<'_, Option<Arc<PairingSession>>> {
        self.pairing.lock().unwrap_or_else(|e| e.into_inner())
    }

    async fn done(&self, request: Request) -> CommandResult<()> {
        match self.backend.call(request).await? {
            Response::Done => Ok(()),
            other => Err(unexpected(&other)),
        }
    }
}

fn unexpected(response: &Response) -> CommandError {
    tracing::warn!(?response, "unexpected reply from scripd");
    CommandError::failed("unexpected reply from scripd")
}

/// Refuses a file under one of `own` unless it is under one of `handed_in` too. The path is
/// canonicalized first, so a symlink on the way cannot make the app's keys or database look like
/// somebody else's file, or the outbox (which sits inside the app's data) look like the rest of
/// it. A path that cannot be canonicalized is left to the open that follows, which says why.
fn refuse_own_data(path: &Path, own: &[PathBuf], handed_in: &[PathBuf]) -> CommandResult<()> {
    if own.is_empty() {
        return Ok(());
    }
    let Ok(real) = path.canonicalize() else {
        return Ok(());
    };
    let canonical_own: Vec<PathBuf> = own
        .iter()
        .filter_map(|dir| dir.canonicalize().ok())
        .collect();
    if !canonical_own
        .iter()
        .any(|own_dir| real.starts_with(own_dir))
        || inside_strict_handed_in(&real, handed_in, &canonical_own)
    {
        return Ok(());
    }
    Err(CommandError::failed(format!(
        "{} is one of Scrip's own files and cannot be added",
        path.display()
    )))
}

/// Whether `real` sits inside a non-symlinked `handed_in` directory strictly beneath `own`.
fn inside_strict_handed_in(real: &Path, handed_in: &[PathBuf], canonical_own: &[PathBuf]) -> bool {
    handed_in.iter().any(|dir| {
        dir.symlink_metadata().is_ok_and(|meta| meta.is_dir())
            && dir.canonicalize().is_ok_and(|canon| {
                real.starts_with(&canon)
                    && !canonical_own
                        .iter()
                        .any(|own_dir| own_dir.starts_with(&canon))
            })
    })
}

/// A feed request: a blank query searches nothing, and the limit is kept sensible.
pub fn list_request(query: Option<String>, limit: Option<u32>) -> Request {
    Request::List {
        limit: limit.unwrap_or(DEFAULT_FEED_LIMIT).clamp(1, MAX_FEED_LIMIT),
        query: query.map(|q| q.trim().to_owned()).filter(|q| !q.is_empty()),
        kinds: None,
    }
}

/// A new clip; blank text is refused before it reaches the daemon.
pub fn add_request(text: String) -> CommandResult<Request> {
    if text.trim().is_empty() {
        return Err(CommandError::failed("nothing to add"));
    }
    Ok(Request::Add { text })
}

/// A spool URL as it will be stored, ready to show for confirmation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpoolChoice {
    /// The canonical URL (host in punycode): exactly what is stored.
    pub url: String,
    /// The host alone, so the person can check it on a line of its own.
    pub host: String,
}

/// Whether `c` could hide or reorder what a confirmation shows: control characters (which URL
/// parsing silently drops), direction marks and overrides, and invisible format characters.
pub(crate) fn is_deceptive(c: char) -> bool {
    c.is_control() || scrip_core::files::is_format_char(c)
}

/// The spool URL the person typed, checked and made canonical before they are asked to
/// confirm it; `None` (blank) turns the spool off. Input carrying control, direction or
/// invisible characters is refused, so the confirmation always shows what will be stored.
pub fn spool_choice(input: Option<&str>) -> CommandResult<Option<SpoolChoice>> {
    let Some(input) = input.map(str::trim).filter(|u| !u.is_empty()) else {
        return Ok(None);
    };
    if input.chars().any(is_deceptive) {
        return Err(CommandError::failed(
            "the spool URL contains hidden or control characters; type it again",
        ));
    }
    let url = scrip_core::spool::SpoolUrl::parse(input)?;
    Ok(Some(SpoolChoice {
        url: url.as_str().to_owned(),
        host: url.audience().to_owned(),
    }))
}

/// A spool setting: blank means off.
pub fn spool_request(url: Option<String>) -> Request {
    Request::SetSpool {
        url: url.map(|u| u.trim().to_owned()).filter(|u| !u.is_empty()),
    }
}

/// A link the person asked to open: only http(s), so a clip can never launch a local
/// program or file through the system's URL handlers.
pub fn web_link(url: &str) -> CommandResult<url::Url> {
    let parsed = url::Url::parse(url.trim()).map_err(|_| CommandError::failed("not a web link"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(CommandError::failed("only http and https links open"));
    }
    Ok(parsed)
}

/// A join; the invite is trimmed of the whitespace pasting tends to add.
pub fn join_request(ticket: &str) -> CommandResult<Request> {
    let ticket = ticket.trim();
    if ticket.is_empty() {
        return Err(CommandError::failed(
            "paste the invite from the other device",
        ));
    }
    Ok(Request::Join {
        ticket: ticket.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_handed_in_outbox_inside_the_apps_data_can_be_added() -> std::io::Result<()> {
        let data = tempfile::tempdir()?;
        let outbox = data.path().join("outbox");
        std::fs::create_dir_all(&outbox)?;
        let note = outbox.join("note.txt");
        std::fs::write(&note, b"from a shortcut")?;
        let key = data.path().join("keys.db");
        std::fs::write(&key, b"the mesh's keys")?;
        let settings = data.path().join("settings.json");
        std::fs::write(&settings, b"{}")?;
        let own = vec![data.path().to_path_buf()];
        let handed_in = vec![outbox.clone()];

        assert!(refuse_own_data(&note, &own, &handed_in).is_ok());
        assert!(refuse_own_data(&key, &own, &handed_in).is_err());
        assert!(refuse_own_data(&settings, &own, &handed_in).is_err());
        // A file outside the app's data is somebody else's as usual.
        let elsewhere = tempfile::tempdir()?;
        let shared = elsewhere.path().join("shared.txt");
        std::fs::write(&shared, b"shared")?;
        assert!(refuse_own_data(&shared, &own, &handed_in).is_ok());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_link_out_of_the_outbox_does_not_smuggle_the_apps_data() -> std::io::Result<()> {
        let data = tempfile::tempdir()?;
        let outbox = data.path().join("outbox");
        std::fs::create_dir_all(&outbox)?;
        let key = data.path().join("keys.db");
        std::fs::write(&key, b"keys")?;
        let link = outbox.join("innocent.txt");
        std::os::unix::fs::symlink(&key, &link)?;
        let own = vec![data.path().to_path_buf()];
        assert!(refuse_own_data(&link, &own, &[outbox]).is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_handed_in_dir_does_not_open_own_data() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let data = dir.path().join("app");
        std::fs::create_dir_all(&data)?;
        let key = data.join("keys.db");
        std::fs::write(&key, b"keys")?;
        let outbox = dir.path().join("outbox-link");
        std::os::unix::fs::symlink(&data, &outbox)?;
        let own = vec![data.clone()];
        assert!(refuse_own_data(&key, &own, &[outbox]).is_err());
        assert!(refuse_own_data(&key, &own, &[data]).is_err());
        Ok(())
    }

    #[test]
    fn feed_requests_trim_the_query_and_bound_the_limit() {
        assert_eq!(
            list_request(Some("  wifi ".into()), Some(5)),
            Request::List {
                limit: 5,
                query: Some("wifi".into()),
                kinds: None
            }
        );
        assert_eq!(
            list_request(Some("   ".into()), None),
            Request::List {
                limit: DEFAULT_FEED_LIMIT,
                query: None,
                kinds: None
            }
        );
        assert!(matches!(
            list_request(None, Some(0)),
            Request::List { limit: 1, .. }
        ));
        assert!(matches!(
            list_request(None, Some(u32::MAX)),
            Request::List {
                limit: MAX_FEED_LIMIT,
                ..
            }
        ));
    }

    #[test]
    fn blank_clips_and_invites_are_refused_locally() {
        assert!(add_request(" \n\t".into()).is_err());
        assert_eq!(
            add_request(" keep my spacing ".into()).ok(),
            Some(Request::Add {
                text: " keep my spacing ".into()
            })
        );
        assert!(join_request("  ").is_err());
        assert_eq!(
            join_request(" scrip://pair/abc\n").ok(),
            Some(Request::Join {
                ticket: "scrip://pair/abc".into()
            })
        );
    }

    #[test]
    fn only_web_links_open() {
        assert!(web_link("https://example.com/a?b=c").is_ok());
        assert!(web_link(" http://example.com ").is_ok());
        for bad in [
            "file:///etc/passwd",
            "javascript:alert(1)",
            "ssh://host",
            "/usr/bin/xterm",
            "smb://share/x",
            "",
        ] {
            assert!(web_link(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn spool_urls_are_confirmed_in_canonical_form() -> CommandResult<()> {
        assert_eq!(spool_choice(None)?, None);
        assert_eq!(spool_choice(Some("   "))?, None);
        let plain = spool_choice(Some(" https://Spool.Example.com/base/ "))?;
        assert_eq!(
            plain,
            Some(SpoolChoice {
                url: "https://spool.example.com/base".into(),
                host: "spool.example.com".into(),
            })
        );
        // A look-alike host is shown, and stored, as the punycode it really is.
        let homoglyph = spool_choice(Some("https://sp\u{043e}ol.example.com"))?;
        let homoglyph = homoglyph.ok_or_else(|| CommandError::failed("expected a URL"))?;
        assert!(homoglyph.host.starts_with("xn--"), "{}", homoglyph.host);
        assert!(homoglyph.url.is_ascii(), "{}", homoglyph.url);
        assert!(homoglyph.url.contains(&homoglyph.host));
        // Invalid URLs are still refused by the core rules.
        assert!(spool_choice(Some("http://spool.example.com")).is_err());
        assert!(spool_choice(Some("https://user:pw@spool.example.com")).is_err());
        Ok(())
    }

    #[test]
    fn spool_urls_with_hidden_characters_are_refused() {
        for sneaky in [
            "https://spool.example.com\u{202E}moc.live",
            "https://spool.\u{200B}example.com",
            "https://spool.example.com\u{2066}",
            "https://spool.exa\tmple.com",
            "https://spool.exa\nmple.com",
            "https://spool.example.com/\u{0}",
            "https://spool.example.com/\u{1b}[2J",
            "\u{FEFF}https://spool.example.com",
            "https://spool.example.com\u{061C}",
            "https://spool.\u{00AD}example.com",
            "https://spool.\u{180E}example.com",
            "https://spool.example.com/\u{FFF9}live",
            "https://spool.example.com/\u{E0041}live",
        ] {
            let refused = spool_choice(Some(sneaky));
            assert!(refused.is_err(), "{sneaky:?}");
        }
    }

    #[test]
    fn a_blank_spool_url_turns_the_spool_off() {
        assert_eq!(
            spool_request(Some("  ".into())),
            Request::SetSpool { url: None }
        );
        assert_eq!(spool_request(None), Request::SetSpool { url: None });
        assert_eq!(
            spool_request(Some(" https://spool.example ".into())),
            Request::SetSpool {
                url: Some("https://spool.example".into())
            }
        );
    }

    #[cfg(all(unix, desktop))]
    #[tokio::test]
    async fn a_missing_daemon_is_reported_as_unreachable() -> Result<(), Box<dyn std::error::Error>>
    {
        let dir = tempfile::tempdir()?;
        let scrip = Scrip::new(Backend::socket(
            dir.path().join("scrip.sock"),
            crate::daemon::Launcher::with_program(dir.path().join("no-scripd")),
        ));
        let err = scrip.status().await.err().ok_or("expected an error")?;
        assert_eq!(err.kind, crate::error::ErrorKind::Unreachable);
        let err = scrip.connect().await.err().ok_or("expected an error")?;
        assert_eq!(err.kind, crate::error::ErrorKind::Unreachable);
        Ok(())
    }

    #[test]
    fn answering_without_a_pairing_does_nothing() {
        let (handle, _starter) = crate::backend::ServiceHandle::starting();
        let scrip = Scrip::new(Backend::InProcess(handle));
        assert!(!scrip.answer_pairing("s", true));
        scrip.cancel_pairing("s");
        scrip.cancel_current_pairing();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn scrips_own_files_are_refused_even_through_a_symlink()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let app_data = dir.path().join("app");
        let data = app_data.join("scrip");
        std::fs::create_dir_all(&data)?;
        let key = data.join("scrip.db");
        std::fs::write(&key, b"device keys")?;
        // Never started: a refused path must fail before anything waits for the service.
        let (handle, _starter) = crate::backend::ServiceHandle::starting();
        let scrip = Scrip::new(Backend::InProcess(handle)).with_own_data_dirs([app_data.clone()]);

        let err = scrip
            .add_file(&key)
            .await
            .err()
            .ok_or("own file accepted")?;
        assert!(err.message.contains("own files"), "{}", err.message);

        // A link that points into the data directory is the same file.
        let link = dir.path().join("innocent.txt");
        std::os::unix::fs::symlink(&key, &link)?;
        let err = scrip
            .add_file(&link)
            .await
            .err()
            .ok_or("own file accepted")?;
        assert!(err.message.contains("own files"), "{}", err.message);

        // A link pointing elsewhere is not the app's data, but it is still not a plain file.
        let plain = dir.path().join("notes.txt");
        std::fs::write(&plain, b"hi")?;
        let outside = dir.path().join("link.txt");
        std::os::unix::fs::symlink(&plain, &outside)?;
        let err = scrip
            .add_file(&outside)
            .await
            .err()
            .ok_or("link accepted")?;
        assert!(err.message.contains("cannot open"), "{}", err.message);
        Ok(())
    }
}
