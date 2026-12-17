//! Pairing needs the person twice: to see the invite, and to compare the six-digit code. A
//! [`PairingSession`] carries both out to the frontend as [`PairingEvent`]s.
//!
//! The code is confirmed in a system dialog when the app provides one ([`NativeConfirm`], on the
//! desktop and on phones), so a compromised web view cannot approve a stranger by itself; the
//! window then only tells the person to compare the dialog with the other device, and does not
//! repeat the code. Without one (tests), the window answers through [`PairingSession::answer`].
//! After an approval the session sends [`PairingEvent::Waiting`] while the other device decides,
//! and [`PairingEvent::Cancelled`] if the question is dropped before it is answered, so the
//! window never keeps showing a code nobody waits for (a system dialog's late answer is ignored).
//!
//! Each session has an id chosen by the window before it starts the request; answers and
//! cancellations name it, so a late click can never reach a newer session. Only one session
//! runs at a time (see [`crate::commands::Scrip`]); starting another, or cancelling, declines
//! any open question and abandons the request.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use scrip_core::net::{APPROVAL_TIMEOUT, PairingPrompt};
use scrip_core::service::Prompter;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use crate::error::{CommandError, CommandResult};
use crate::view::PairingEvent;

/// Where a session's events go (a Tauri channel in the app, a recorder in tests).
pub trait PairingSink: Send + Sync {
    fn send(&self, event: PairingEvent);
}

impl<F: Fn(PairingEvent) + Send + Sync> PairingSink for F {
    fn send(&self, event: PairingEvent) {
        self(event);
    }
}

/// Which side of a pairing this device is on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Inviter,
    Joiner,
}

pub type ConfirmFuture = Pin<Box<dyn Future<Output = bool> + Send>>;

/// Asks the person, outside the web view, whether the other device shows `code`
/// (arguments: role, other device's name, code). `true` only on explicit approval.
pub type NativeConfirm = Arc<dyn Fn(Role, &str, &str) -> ConfirmFuture + Send + Sync>;

/// Checks a session id chosen by the window: 1 to 64 letters, digits or dashes.
pub fn check_session_id(id: &str) -> CommandResult<()> {
    if id.is_empty() || id.len() > 64 || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return Err(CommandError::failed("bad pairing session id"));
    }
    Ok(())
}

pub struct PairingSession {
    id: String,
    role: Role,
    sink: Arc<dyn PairingSink>,
    native: Option<NativeConfirm>,
    /// The open question the window may answer, if any.
    answer: Mutex<Option<oneshot::Sender<bool>>>,
    cancelled: CancellationToken,
    #[cfg(unix)]
    socket: scrip_core::service::ipc::Cancel,
    /// How long a question waits for the person (the daemon gives up at the same time).
    wait: Duration,
}

impl PairingSession {
    /// A session; its first event, [`PairingEvent::Started`], names it.
    pub fn new(
        id: &str,
        role: Role,
        sink: Arc<dyn PairingSink>,
        native: Option<NativeConfirm>,
    ) -> Arc<Self> {
        sink.send(PairingEvent::Started {
            session: id.to_owned(),
        });
        Arc::new(Self {
            id: id.to_owned(),
            role,
            sink,
            native,
            answer: Mutex::new(None),
            cancelled: CancellationToken::new(),
            #[cfg(unix)]
            socket: scrip_core::service::ipc::Cancel::default(),
            wait: APPROVAL_TIMEOUT,
        })
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    /// Answers the open question from the window; `false` if none is open, or if this session
    /// asks in a system dialog instead.
    pub fn answer(&self, approve: bool) -> bool {
        let open = self.answer.lock().unwrap_or_else(|e| e.into_inner()).take();
        open.is_some_and(|tx| tx.send(approve).is_ok())
    }

    /// Declines any open question and abandons the request.
    pub fn cancel(&self) {
        self.cancelled.cancel();
        #[cfg(unix)]
        self.socket.cancel();
        // Dropping the sender reads as "declined" on the waiting side.
        drop(self.answer.lock().unwrap_or_else(|e| e.into_inner()).take());
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.is_cancelled()
    }

    pub fn cancelled(&self) -> &CancellationToken {
        &self.cancelled
    }

    #[cfg(unix)]
    pub fn socket_cancel(&self) -> &scrip_core::service::ipc::Cancel {
        &self.socket
    }

    pub fn show_ticket(&self, ticket: &str) {
        self.sink.send(PairingEvent::Ticket {
            ticket: ticket.to_owned(),
        });
    }

    /// Asks the person and waits for the answer; anything but an explicit approval in time
    /// (or after cancelling) declines.
    pub async fn confirm(&self, peer_id: &str, peer_name: &str, code: &str) -> bool {
        if self.is_cancelled() {
            return false;
        }
        let native = self.native.is_some();
        let asking: ConfirmFuture = match &self.native {
            Some(native) => native(self.role, peer_name, code),
            None => {
                let (tx, rx) = oneshot::channel();
                *self.answer.lock().unwrap_or_else(|e| e.into_inner()) = Some(tx);
                Box::pin(async move { matches!(rx.await, Ok(true)) })
            }
        };
        self.sink.send(PairingEvent::Confirm {
            peer_id: peer_id.to_owned(),
            peer_name: peer_name.to_owned(),
            // The system dialog shows the code itself; repeating it in the window would put it
            // on screen twice.
            code: if native {
                String::new()
            } else {
                code.to_owned()
            },
            native,
        });
        let mut question = PendingQuestion {
            session: self,
            answered: false,
        };
        let approved = tokio::select! {
            answered = tokio::time::timeout(self.wait, asking) => matches!(answered, Ok(true)),
            () = self.cancelled.cancelled() => false,
        };
        question.answered = true;
        self.answer.lock().unwrap_or_else(|e| e.into_inner()).take();
        approved && !self.is_cancelled()
    }

    /// The person approved here; the other device has not answered yet.
    pub fn waiting(&self, peer_name: &str) {
        self.sink.send(PairingEvent::Waiting {
            peer_name: peer_name.to_owned(),
        });
    }
}

/// Clears a question and tells the window when the exchange stops waiting for it, so a system
/// dialog the person has not answered cannot feed an answer into a pairing that is already over.
struct PendingQuestion<'a> {
    session: &'a PairingSession,
    answered: bool,
}

impl Drop for PendingQuestion<'_> {
    fn drop(&mut self) {
        if !self.answered {
            self.session
                .answer
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            self.session.sink.send(PairingEvent::Cancelled);
        }
    }
}

/// The in-process form: a [`Prompter`] for [`scrip_core::service::Service::handle`].
pub struct SessionPrompter(pub Arc<PairingSession>);

impl Prompter for SessionPrompter {
    async fn ticket(&mut self, ticket: &str) -> scrip_core::Result<()> {
        self.0.show_ticket(ticket);
        Ok(())
    }

    async fn confirm(&mut self, prompt: &PairingPrompt) -> bool {
        self.0
            .confirm(&prompt.peer_id, &prompt.peer_name, &prompt.code)
            .await
    }

    async fn waiting(&mut self, peer_name: &str) {
        self.0.waiting(peer_name);
    }

    async fn closed(&mut self) {
        self.0.cancelled.cancelled().await;
    }
}

/// The socket form: blocking [`scrip_core::service::ipc::ClientPrompts`], run on a blocking
/// thread, waiting on the runtime for the answer.
#[cfg(unix)]
pub struct BlockingPrompts {
    pub session: Arc<PairingSession>,
    pub runtime: tokio::runtime::Handle,
}

#[cfg(unix)]
impl scrip_core::service::ipc::ClientPrompts for BlockingPrompts {
    fn ticket(&mut self, ticket: &str) {
        self.session.show_ticket(ticket);
    }

    fn confirm(&mut self, peer_id: &str, peer_name: &str, code: &str) -> bool {
        self.runtime
            .block_on(self.session.confirm(peer_id, peer_name, code))
    }

    fn waiting(&mut self, peer_name: &str) {
        self.session.waiting(peer_name);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type Seen = Arc<Mutex<Vec<PairingEvent>>>;

    fn recorder() -> (Arc<dyn PairingSink>, Seen) {
        let seen: Seen = Arc::default();
        let sink = {
            let seen = seen.clone();
            move |e: PairingEvent| seen.lock().unwrap_or_else(|e| e.into_inner()).push(e)
        };
        (Arc::new(sink), seen)
    }

    async fn until_asked(seen: &Seen) {
        while !seen
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|e| matches!(e, PairingEvent::Confirm { .. }))
        {
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test]
    async fn the_session_is_named_first_and_an_approval_reaches_the_question() {
        let (sink, seen) = recorder();
        let session = PairingSession::new("s-1", Role::Inviter, sink, None);
        assert!(!session.answer(true), "no question open yet");
        let asking = tokio::spawn({
            let session = session.clone();
            async move { session.confirm("ab", "phone", "123-456").await }
        });
        until_asked(&seen).await;
        assert!(session.answer(true));
        assert!(matches!(asking.await, Ok(true)));
        let events = seen.lock().unwrap_or_else(|e| e.into_inner()).clone();
        assert_eq!(
            events,
            vec![
                PairingEvent::Started {
                    session: "s-1".into()
                },
                PairingEvent::Confirm {
                    peer_id: "ab".into(),
                    peer_name: "phone".into(),
                    code: "123-456".into(),
                    native: false,
                }
            ]
        );
    }

    #[tokio::test]
    async fn cancelling_declines_and_later_questions_are_declined_unasked() {
        let (sink, seen) = recorder();
        let session = PairingSession::new("s-2", Role::Joiner, sink, None);
        let asking = tokio::spawn({
            let session = session.clone();
            async move { session.confirm("ab", "phone", "123-456").await }
        });
        until_asked(&seen).await;
        session.cancel();
        assert!(matches!(asking.await, Ok(false)));
        assert!(!session.confirm("cd", "tablet", "000-000").await);
        assert_eq!(seen.lock().unwrap_or_else(|e| e.into_inner()).len(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn an_unanswered_question_declines_in_time() {
        let (sink, _seen) = recorder();
        let session = PairingSession::new("s-3", Role::Inviter, sink, None);
        assert!(!session.confirm("ab", "phone", "123-456").await);
    }

    #[tokio::test]
    async fn with_a_system_dialog_only_the_dialog_can_approve() {
        let (sink, seen) = recorder();
        let (tx, rx) = oneshot::channel::<bool>();
        let rx = Arc::new(Mutex::new(Some(rx)));
        let asked = Arc::new(Mutex::new(Vec::new()));
        let native: NativeConfirm = {
            let asked = asked.clone();
            Arc::new(move |role, name: &str, code: &str| {
                asked.lock().unwrap_or_else(|e| e.into_inner()).push((
                    role,
                    name.to_owned(),
                    code.to_owned(),
                ));
                let rx = rx.lock().unwrap_or_else(|e| e.into_inner()).take();
                Box::pin(async move {
                    match rx {
                        Some(rx) => rx.await.unwrap_or(false),
                        None => false,
                    }
                })
            })
        };
        let session = PairingSession::new("s-4", Role::Joiner, sink, Some(native));
        let asking = tokio::spawn({
            let session = session.clone();
            async move { session.confirm("ab", "phone", "123-456").await }
        });
        until_asked(&seen).await;
        // The window cannot answer for the person, and it does not receive the code the system
        // dialog already shows.
        assert!(!session.answer(true));
        assert_eq!(
            seen.lock().unwrap_or_else(|e| e.into_inner()).clone(),
            vec![
                PairingEvent::Started {
                    session: "s-4".into()
                },
                PairingEvent::Confirm {
                    peer_id: "ab".into(),
                    peer_name: "phone".into(),
                    code: String::new(),
                    native: true,
                }
            ]
        );
        assert!(tx.send(true).is_ok());
        assert!(matches!(asking.await, Ok(true)));
        assert_eq!(
            asked.lock().unwrap_or_else(|e| e.into_inner()).clone(),
            vec![(Role::Joiner, "phone".to_owned(), "123-456".to_owned())]
        );
    }

    #[tokio::test]
    async fn a_question_dropped_by_the_exchange_is_cancelled_and_ignores_late_answers() {
        let (sink, seen) = recorder();
        let session = PairingSession::new("s-6", Role::Inviter, sink, None);
        let asking = tokio::spawn({
            let session = session.clone();
            async move { session.confirm("ab", "phone", "123-456").await }
        });
        until_asked(&seen).await;
        // The pairing ended first: dropping the question (as the service does now) tells the
        // window, and a late click on a system dialog finds nothing to answer.
        asking.abort();
        assert!(matches!(asking.await, Err(e) if e.is_cancelled()));
        assert!(
            seen.lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .any(|e| matches!(e, PairingEvent::Cancelled))
        );
        assert!(!session.answer(true));
    }

    #[tokio::test]
    async fn cancelling_overrides_a_pending_system_dialog() {
        let (sink, seen) = recorder();
        let native: NativeConfirm = Arc::new(|_, _: &str, _: &str| {
            Box::pin(std::future::pending::<bool>()) as ConfirmFuture
        });
        let session = PairingSession::new("s-5", Role::Inviter, sink, Some(native));
        let asking = tokio::spawn({
            let session = session.clone();
            async move { session.confirm("ab", "phone", "123-456").await }
        });
        until_asked(&seen).await;
        session.cancel();
        assert!(matches!(asking.await, Ok(false)));
    }

    #[test]
    fn session_ids_are_short_and_plain() {
        assert!(check_session_id("2f1c9a4e-0b7d-4e1a-9c33-5f2a8e7d6b10").is_ok());
        assert!(check_session_id("").is_err());
        assert!(check_session_id(&"a".repeat(65)).is_err());
        assert!(check_session_id("a b").is_err());
        assert!(check_session_id("<script>").is_err());
    }
}
