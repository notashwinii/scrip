//! Service-level pairing: the invite request reports what really happened.
//!
//! The net-level tests drive [`scrip_core::net::MeshNode`] directly. These run the same exchange
//! through [`Service::handle`], where the invite request shows the person the code and must not
//! report success until the joining device has actually been admitted.

use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use scrip_core::net::PairingPrompt;
use scrip_core::service::{NoPrompts, Prompter, Request, Response, Service, ServiceConfig};
use scrip_core::{CoreError, Result};
use tokio::sync::mpsc;

fn config(dir: &Path, name: &str) -> ServiceConfig {
    ServiceConfig {
        data_dir: dir.to_path_buf(),
        device_name: name.to_owned(),
        offline: true,
        bind: SocketAddr::from(([127, 0, 0, 1], 0)),
    }
}

/// A prompter that shows the invite, answers the code question, and counts what it saw.
struct TestPrompter {
    tickets: Option<mpsc::UnboundedSender<String>>,
    answer: bool,
    /// How long the person takes before answering.
    delay: Duration,
    asked: Arc<AtomicUsize>,
    waiting: Arc<AtomicUsize>,
}

impl Prompter for TestPrompter {
    async fn ticket(&mut self, ticket: &str) -> Result<()> {
        if let Some(tx) = &self.tickets {
            let _ = tx.send(ticket.to_owned());
        }
        Ok(())
    }

    async fn confirm(&mut self, _prompt: &PairingPrompt) -> bool {
        self.asked.fetch_add(1, Ordering::SeqCst);
        tokio::time::sleep(self.delay).await;
        self.answer
    }

    async fn waiting(&mut self, _peer_name: &str) {
        self.waiting.fetch_add(1, Ordering::SeqCst);
    }

    async fn closed(&mut self) {
        std::future::pending::<()>().await;
    }
}

/// A joiner declining must end the inviting request with a refusal (never "joined"), tell the
/// inviter it is waiting while the decision is pending, and withdraw the invite: a retry with the
/// same ticket is refused promptly instead of hanging on a question nobody reads.
#[tokio::test(flavor = "multi_thread")]
async fn a_declined_join_ends_the_invite_and_a_retry_is_refused() -> Result<()> {
    let inviter_dir = tempfile::tempdir()?;
    let joiner_dir = tempfile::tempdir()?;
    let inviter = Arc::new(Service::start(config(inviter_dir.path(), "laptop")).await?);
    let joiner = Arc::new(Service::start(config(joiner_dir.path(), "phone")).await?);

    let (tickets, mut invites) = mpsc::unbounded_channel();
    let inviter_asked = Arc::new(AtomicUsize::new(0));
    let inviter_waiting = Arc::new(AtomicUsize::new(0));
    let invite = tokio::spawn({
        let inviter = inviter.clone();
        let asked = inviter_asked.clone();
        let waiting = inviter_waiting.clone();
        async move {
            let mut prompts = TestPrompter {
                tickets: Some(tickets),
                answer: true,
                delay: Duration::ZERO,
                asked,
                waiting,
            };
            inviter.handle(Request::Invite, &mut prompts).await
        }
    });
    let ticket = tokio::time::timeout(Duration::from_secs(10), invites.recv())
        .await
        .map_err(|_| CoreError::Invalid("no invite was shown".into()))?
        .ok_or_else(|| CoreError::Invalid("no invite was shown".into()))?;

    // The joining person looks at the code a moment, then declines it.
    let asked = Arc::new(AtomicUsize::new(0));
    let waiting = Arc::new(AtomicUsize::new(0));
    let mut declines = TestPrompter {
        tickets: None,
        answer: false,
        delay: Duration::from_millis(250),
        asked: asked.clone(),
        waiting: waiting.clone(),
    };
    let declined = joiner
        .handle(
            Request::Join {
                ticket: ticket.clone(),
            },
            &mut declines,
        )
        .await;
    assert!(declined.is_err(), "a declined code must not join");

    let invited = invite
        .await
        .map_err(|e| CoreError::Invalid(e.to_string()))?;
    let err = match invited {
        Ok(response) => {
            return Err(CoreError::Invalid(format!(
                "the inviter must not report success: {response:?}"
            )));
        }
        Err(e) => e,
    };
    assert!(err.to_string().contains("declined"), "{err}");
    assert_eq!(
        inviter_asked.load(Ordering::SeqCst),
        1,
        "the inviter was asked once"
    );
    assert_eq!(
        inviter_waiting.load(Ordering::SeqCst),
        1,
        "the inviter was told it is waiting for the other device"
    );

    // The invitation was withdrawn: the same ticket no longer reaches a question, so the retry
    // fails promptly instead of parking on a channel the ended invite no longer reads.
    let started = Instant::now();
    let mut retries = TestPrompter {
        tickets: None,
        answer: true,
        delay: Duration::ZERO,
        asked,
        waiting,
    };
    let retry = joiner.handle(Request::Join { ticket }, &mut retries).await;
    assert!(retry.is_err(), "a withdrawn invite must admit nobody");
    assert!(
        started.elapsed() < Duration::from_secs(8),
        "the refused retry must not hang (took {:?})",
        started.elapsed()
    );

    let status = inviter.handle(Request::Status, &mut NoPrompts).await?;
    let Response::Status(status) = status else {
        return Err(CoreError::Invalid("expected a status reply".into()));
    };
    assert_eq!(status.devices, 1, "only the laptop is in the mesh");
    Ok(())
}
