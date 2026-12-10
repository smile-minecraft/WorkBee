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

/// Process-wide registry shared by the broker and the Agent Loop runner.
///
/// The broker is an opaque `Arc<dyn DynSessionRunner>` to the builder, so the two sides
/// cannot be handed the same instance explicitly; a static keeps exactly one registry per
/// process, which is also how the daemon (broker + runner in one process) behaves.
pub fn shared_publish_confirmations() -> Arc<PublishConfirmations> {
    static REGISTRY: std::sync::OnceLock<Arc<PublishConfirmations>> = std::sync::OnceLock::new();
    Arc::clone(REGISTRY.get_or_init(PublishConfirmations::new))
}

/// Shared broker-side registry of in-flight confirmation asks.
#[derive(Debug, Default)]
pub struct PublishConfirmations {
    pending: Mutex<HashMap<String, (String, oneshot::Sender<bool>)>>,
}

impl PublishConfirmations {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Registers one ask and returns its correlation id plus the future that resolves when the
    /// client answers (or the ask is dropped on disconnect/timeout).
    pub fn ask(&self, session_id: &str, confirmation_id: &str) -> oneshot::Receiver<bool> {
        let (tx, rx) = oneshot::channel();
        self.pending
            .lock()
            .expect("publish confirmations lock poisoned")
            .insert(confirmation_id.to_string(), (session_id.to_string(), tx));
        rx
    }

    /// Delivers the client's answer; unknown ids (already timed out or disconnected) are
    /// silently dropped so a stray response can never resurrect a finished ask.
    pub(crate) fn respond(&self, confirmation_id: &str, approved: bool) -> bool {
        let sender = self
            .pending
            .lock()
            .expect("publish confirmations lock poisoned")
            .remove(confirmation_id);
        match sender {
            Some((_, tx)) => tx.send(approved).is_ok(),
            None => false,
        }
    }

    /// Drops every pending ask owned by `session_id` (connection lost / session ended),
    /// resolving their waiters through the dropped senders (fail-closed).
    pub(crate) fn drop_session(&self, session_id: &str) {
        let mut pending = self
            .pending
            .lock()
            .expect("publish confirmations lock poisoned");
        pending.retain(|_, (owner, _)| owner != session_id);
    }
}

/// Waits for one confirmation answer, failing closed on timeout, disconnect, or a dropped ask.
///
/// The timeout is broker-side: the ACP client enforces the same bound, but the broker must
/// never trust the client to hang up in time.
pub(super) async fn await_confirmation(rx: oneshot::Receiver<bool>, timeout: Duration) -> bool {
    match tokio::time::timeout(timeout, rx).await {
        Ok(Ok(approved)) => approved,
        Ok(Err(_)) | Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn answer_resolves_the_waiter() {
        let registry = PublishConfirmations::new();
        let rx = registry.ask("sess-1", "conf-1");
        assert!(registry.respond("conf-1", true));
        assert!(await_confirmation(rx, Duration::from_secs(5)).await);
    }

    #[tokio::test]
    async fn timeout_fails_closed() {
        let registry = PublishConfirmations::new();
        let rx = registry.ask("sess-1", "conf-1");
        assert!(!await_confirmation(rx, Duration::from_millis(10)).await);
    }

    #[tokio::test]
    async fn disconnect_fails_closed_and_late_answers_are_dropped() {
        let registry = PublishConfirmations::new();
        let rx = registry.ask("sess-1", "conf-1");
        registry.drop_session("sess-1");
        assert!(!await_confirmation(rx, Duration::from_secs(5)).await);
        assert!(!registry.respond("conf-1", true));
    }
}
