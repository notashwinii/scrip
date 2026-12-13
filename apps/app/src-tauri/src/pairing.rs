//! Pairing needs the person twice: to see the invite, and to compare the six-digit code. A
//! [`PairingSession`] carries both out to the frontend as [`PairingEvent`]s and waits for the
//! answer the frontend sends back through [`PairingSession::answer`].
//!
//! Only one session runs at a time (see [`crate::commands::Scrip`]); starting another, or
//! cancelling, declines any open question and abandons the request.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use scrip_core::net::{APPROVAL_TIMEOUT, PairingPrompt};
use scrip_core::service::Prompter;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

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

pub struct PairingSession {
    sink: Arc<dyn PairingSink>,
    /// The open question, if any.
    answer: Mutex<Option<oneshot::Sender<bool>>>,
    cancelled: CancellationToken,
    #[cfg(unix)]
    socket: scrip_core::service::ipc::Cancel,
    /// How long a question waits for the person (the daemon gives up at the same time).
    wait: Duration,
}

impl PairingSession {
    pub fn new(sink: Arc<dyn PairingSink>) -> Arc<Self> {
        Arc::new(Self {
            sink,
            answer: Mutex::new(None),
            cancelled: CancellationToken::new(),
            #[cfg(unix)]
            socket: scrip_core::service::ipc::Cancel::default(),
            wait: APPROVAL_TIMEOUT,
        })
    }

    /// Answers the open question; `false` if none is open.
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

    /// Opens a question and returns where its answer arrives.
    fn ask(&self, peer_id: &str, peer_name: &str, code: &str) -> Option<oneshot::Receiver<bool>> {
        if self.is_cancelled() {
            return None;
        }
        let (tx, rx) = oneshot::channel();
        *self.answer.lock().unwrap_or_else(|e| e.into_inner()) = Some(tx);
        self.sink.send(PairingEvent::Confirm {
            peer_id: peer_id.to_owned(),
            peer_name: peer_name.to_owned(),
            code: code.to_owned(),
        });
        Some(rx)
    }

    /// Asks the person and waits for the answer; anything but an explicit approval in time
    /// declines.
    pub async fn confirm(&self, peer_id: &str, peer_name: &str, code: &str) -> bool {
        let Some(rx) = self.ask(peer_id, peer_name, code) else {
            return false;
        };
        let approved = matches!(tokio::time::timeout(self.wait, rx).await, Ok(Ok(true)));
        self.answer.lock().unwrap_or_else(|e| e.into_inner()).take();
        approved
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
}

#[cfg(test)]
mod tests {
    use super::*;

    fn recorder() -> (Arc<dyn PairingSink>, Arc<Mutex<Vec<PairingEvent>>>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = {
            let seen = seen.clone();
            move |e: PairingEvent| seen.lock().unwrap_or_else(|e| e.into_inner()).push(e)
        };
        (Arc::new(sink), seen)
    }

    #[tokio::test]
    async fn an_approval_reaches_the_waiting_question() {
        let (sink, seen) = recorder();
        let session = PairingSession::new(sink);
        assert!(!session.answer(true), "no question open yet");
        let asking = tokio::spawn({
            let session = session.clone();
            async move { session.confirm("ab", "phone", "123-456").await }
        });
        while seen.lock().unwrap_or_else(|e| e.into_inner()).is_empty() {
            tokio::task::yield_now().await;
        }
        assert!(session.answer(true));
        assert!(matches!(asking.await, Ok(true)));
        let events = seen.lock().unwrap_or_else(|e| e.into_inner()).clone();
        assert_eq!(
            events,
            vec![PairingEvent::Confirm {
                peer_id: "ab".into(),
                peer_name: "phone".into(),
                code: "123-456".into(),
            }]
        );
    }

    #[tokio::test]
    async fn cancelling_declines_and_later_questions_are_declined_unasked() {
        let (sink, seen) = recorder();
        let session = PairingSession::new(sink);
        let asking = tokio::spawn({
            let session = session.clone();
            async move { session.confirm("ab", "phone", "123-456").await }
        });
        while seen.lock().unwrap_or_else(|e| e.into_inner()).is_empty() {
            tokio::task::yield_now().await;
        }
        session.cancel();
        assert!(matches!(asking.await, Ok(false)));
        assert!(!session.confirm("cd", "tablet", "000-000").await);
        assert_eq!(seen.lock().unwrap_or_else(|e| e.into_inner()).len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn an_unanswered_question_declines_in_time() {
        let (sink, _seen) = recorder();
        let session = PairingSession::new(sink);
        assert!(!session.confirm("ab", "phone", "123-456").await);
    }
}
