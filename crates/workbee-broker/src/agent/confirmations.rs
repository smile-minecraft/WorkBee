//! Pending `tools.publishPr` confirmation asks (ACP `session/request_permission`).
//!
//! When `[acp] confirm_publish_pr` is on, an ACP `editor` bee that finished every local
//! precheck broadcasts [`crate::protocol::Event::PublishPrConfirmationRequested`] and waits
//! here until the owning ACP client answers. The broker routes the answer
//! (`respond_publish_pr_confirmation`) by correlation id; a late, unknown, or disconnected
//! answer resolves to `false` (fail-closed: nothing is pushed).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::oneshot;

/// Spawn-task tag the ACP agent sets (`"1"`) when `[acp] confirm_publish_pr` is on, so the
/// runner knows to ask before `tools.publishPr` pushes. The broker strips it for every other
/// caller kind, so MCP `bee_spawn` bees can never trigger a popup.
pub const CONFIRM_PUBLISH_PR_TAG: &str = "acpConfirmPublishPr";

/// Longer than the ACP default; the request itself expires after this many seconds.
pub(super) const CONFIRM_TIMEOUT_SECS: u64 = 300;

/// Creates the registry the composition root shares between `Broker` and its runner.
///
/// The broker and the Agent Loop are assembled together (daemon, in-process broker, tests),
/// so the root creates one registry and injects the same `Arc` into both sides explicitly;
/// nothing here is process-global state.
pub fn shared() -> Arc<PublishConfirmations> {
    PublishConfirmations::new()
}

/// Shared broker-side registry of in-flight confirmation asks.
#[derive(Debug, Default)]
pub struct PublishConfirmations {
    pending: Mutex<HashMap<String, (String, oneshot::Sender<bool>)>>,
}

impl PublishConfirmations {
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Registers one ask and returns a guard that resolves when the client answers.
    ///
    /// Dropping the guard (answered, timed out, or the waiting bee cancelled) removes the
    /// entry, so a long-lived broker never accumulates stale asks.
    pub fn ask(self: &Arc<Self>, session_id: &str, confirmation_id: &str) -> PendingConfirmation {
        let (tx, rx) = oneshot::channel();
        self.lock()
            .insert(confirmation_id.to_string(), (session_id.to_string(), tx));
        PendingConfirmation {
            registry: Arc::clone(self),
            confirmation_id: confirmation_id.to_string(),
            receiver: rx,
        }
    }

    /// Delivers the client's answer; unknown ids (already timed out or disconnected) are
    /// silently dropped so a stray response can never resurrect a finished ask.
    pub(crate) fn respond(&self, confirmation_id: &str, approved: bool) -> bool {
        let sender = self.lock().remove(confirmation_id);
        match sender {
            Some((_, tx)) => tx.send(approved).is_ok(),
            None => false,
        }
    }

    /// Drops every pending ask owned by `session_id` (connection lost / session ended),
    /// resolving their waiters through the dropped senders (fail-closed).
    pub(crate) fn drop_session(&self, session_id: &str) {
        self.lock().retain(|_, (owner, _)| owner != session_id);
    }

    /// Number of asks still waiting for an answer.
    pub fn pending_count(&self) -> usize {
        self.lock().len()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, (String, oneshot::Sender<bool>)>> {
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// One in-flight ask; removes itself from the registry when dropped.
#[derive(Debug)]
pub struct PendingConfirmation {
    registry: Arc<PublishConfirmations>,
    confirmation_id: String,
    receiver: oneshot::Receiver<bool>,
}

impl PendingConfirmation {
    /// The raw answer channel, for callers that poll with their own deadline.
    pub fn receiver(&mut self) -> &mut oneshot::Receiver<bool> {
        &mut self.receiver
    }

    /// Waits for one answer, failing closed on timeout, disconnect, or a dropped ask.
    ///
    /// The timeout is broker-side: the ACP client enforces the same bound, but the broker
    /// must never trust the client to hang up in time.
    pub async fn wait(mut self, timeout: Duration) -> bool {
        match tokio::time::timeout(timeout, &mut self.receiver).await {
            Ok(Ok(approved)) => approved,
            Ok(Err(_)) | Err(_) => false,
        }
    }
}

impl Drop for PendingConfirmation {
    fn drop(&mut self) {
        self.registry.lock().remove(&self.confirmation_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn answer_resolves_the_waiter() {
        let registry = PublishConfirmations::new();
        let pending = registry.ask("sess-1", "conf-1");
        assert!(registry.respond("conf-1", true));
        assert!(pending.wait(Duration::from_secs(5)).await);
        assert_eq!(registry.pending_count(), 0);
    }

    #[tokio::test]
    async fn timeout_fails_closed() {
        let registry = PublishConfirmations::new();
        let pending = registry.ask("sess-1", "conf-1");
        assert!(!pending.wait(Duration::from_millis(10)).await);
        assert_eq!(
            registry.pending_count(),
            0,
            "a timed-out ask must not linger"
        );
        assert!(
            !registry.respond("conf-1", true),
            "late answers are dropped"
        );
    }

    #[tokio::test]
    async fn disconnect_fails_closed_and_late_answers_are_dropped() {
        let registry = PublishConfirmations::new();
        let pending = registry.ask("sess-1", "conf-1");
        registry.drop_session("sess-1");
        assert!(!pending.wait(Duration::from_secs(5)).await);
        assert!(!registry.respond("conf-1", true));
    }

    #[tokio::test]
    async fn cancelled_waiter_removes_its_ask() {
        let registry = PublishConfirmations::new();
        let pending = registry.ask("sess-1", "conf-1");
        let waiter = tokio::spawn(pending.wait(Duration::from_secs(60)));
        tokio::task::yield_now().await;
        waiter.abort();
        let _ = waiter.await;
        assert_eq!(
            registry.pending_count(),
            0,
            "a cancelled bee must not leak its ask"
        );
        assert!(!registry.respond("conf-1", true));
    }
}
