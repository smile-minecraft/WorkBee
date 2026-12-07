//! Broker-side side-channel emitter for sandbox actions.
//!
//! Every action is broadcast as a broker IPC event. The event never enters the LLM request and is
//! only forwarded to subscribers that explicitly opted in with `includeSandboxActions`.

use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use tokio::sync::broadcast;
use workbee_codemode::{
    MAX_OBSERVED_ACTIONS, SandboxActionEvent, SandboxActionKind, SandboxActionObserver,
    SandboxActionPhase,
};

use crate::protocol::{BrokerSandboxAction, Event, EventFrame};

/// Approaching the one-MiB IPC frame ceiling: drop file content before encoding.
const MAX_SAFE_EVENT_BYTES: usize = 900 * 1024;
const MAX_SUMMARY_TITLE_CHARS: usize = 120;

/// Emits one `execute_code` call's actions as child-card events.
#[derive(Debug)]
pub struct SandboxActionEmitter {
    events: broadcast::Sender<EventFrame>,
    session_id: String,
    run_id: String,
    parent_call_id: String,
    workspace_root: PathBuf,
    action_count: AtomicU32,
    summary_emitted: AtomicU32,
    read_only_calls: AtomicU32,
}

impl SandboxActionEmitter {
    pub fn new(
        events: broadcast::Sender<EventFrame>,
        session_id: String,
        run_id: String,
        parent_call_id: String,
        workspace_root: PathBuf,
    ) -> Self {
        Self {
            events,
            session_id,
            run_id,
            parent_call_id,
            workspace_root,
            action_count: AtomicU32::new(0),
            summary_emitted: AtomicU32::new(0),
            read_only_calls: AtomicU32::new(0),
        }
    }

    /// Read-only host calls counted for the outer card's `_meta.workbee`.
    pub fn read_only_calls(&self) -> u32 {
        self.read_only_calls.load(Ordering::Acquire)
    }

    fn send(&self, mut action: SandboxActionEvent) {
        action.paths = action
            .paths
            .into_iter()
            .map(|path| absolute_path(&self.workspace_root, &path))
            .collect();

        if action
            .paths
            .iter()
            .any(|path| workbee_core::is_sensitive_path(path))
        {
            action.old_text = None;
            action.new_text = None;
            action.output_preview = None;
            action.title = match action.kind {
                SandboxActionKind::Edit => "Edit sensitive path".to_string(),
                SandboxActionKind::Delete => "Delete sensitive path".to_string(),
                SandboxActionKind::Move => "Move sensitive path".to_string(),
                _ => "Sensitive sandbox action".to_string(),
            };
        }

        if serialized_size(&action) > MAX_SAFE_EVENT_BYTES {
            action = downgrade_to_locations(action);
        }

        let _ = self
            .events
            .send(EventFrame::new(Event::SandboxAction(Box::new(
                BrokerSandboxAction {
                    session_id: self.session_id.clone(),
                    run_id: self.run_id.clone(),
                    parent_call_id: self.parent_call_id.clone(),
                    workspace_root: self.workspace_root.clone(),
                    action,
                },
            ))));
    }

    fn emit_summary(&self, action: &SandboxActionEvent) {
        if self.summary_emitted.swap(1, Ordering::AcqRel) != 0 {
            return;
        }
        let count = self.action_count.load(Ordering::Acquire);
        let title = format!(
            "{} sandbox actions ({} more collapsed)",
            action.tool_name, count
        );
        let title: String = title.chars().take(MAX_SUMMARY_TITLE_CHARS).collect();
        for phase in [SandboxActionPhase::Started, SandboxActionPhase::Finished] {
            self.send(SandboxActionEvent {
                action_id: format!("{}-summary", self.parent_call_id),
                step: action.step,
                tool_name: action.tool_name.clone(),
                kind: SandboxActionKind::Summary,
                phase,
                success: true,
                title: title.clone(),
                paths: Vec::new(),
                lines: Vec::new(),
                old_text: None,
                new_text: None,
                output_preview: None,
                error: None,
                url: None,
                truncated: true,
                summary: true,
            });
        }
    }
}

impl SandboxActionObserver for SandboxActionEmitter {
    fn on_action(&self, event: SandboxActionEvent) {
        let index = self.action_count.fetch_add(1, Ordering::AcqRel);
        if index >= MAX_OBSERVED_ACTIONS as u32 {
            self.emit_summary(&event);
            return;
        }
        self.send(event);
    }

    fn on_read_only_call(&self) {
        self.read_only_calls.fetch_add(1, Ordering::Relaxed);
    }
}

fn absolute_path(root: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        return normalize(path);
    }
    normalize(&root.join(path))
}

fn normalize(path: &Path) -> PathBuf {
    let mut result = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                result.pop();
            }
            other => result.push(other.as_os_str()),
        }
    }
    result
}

/// Serialized size check used before broadcasting an action event.
pub fn serialized_size(action: &SandboxActionEvent) -> usize {
    serde_json::to_vec(action).map_or(usize::MAX, |bytes| bytes.len())
}

/// Strips content when the serialized event approaches the IPC frame ceiling.
pub fn downgrade_to_locations(mut action: SandboxActionEvent) -> SandboxActionEvent {
    action.old_text = None;
    action.new_text = None;
    action.output_preview = None;
    action.error = Some("event content omitted: IPC size limit".to_string());
    action.truncated = true;
    action
}

#[cfg(test)]
mod tests {
    use super::*;
    use workbee_codemode::action_events;

    fn emitter() -> (SandboxActionEmitter, broadcast::Receiver<EventFrame>) {
        let (tx, rx) = broadcast::channel(256);
        (
            SandboxActionEmitter::new(
                tx,
                "sess_1".to_string(),
                "run_1".to_string(),
                "call_1".to_string(),
                PathBuf::from("/workspace"),
            ),
            rx,
        )
    }

    #[test]
    fn sandbox_actions_are_opt_in_events_with_absolute_paths() {
        let (emitter, mut rx) = emitter();
        let result = serde_json::json!({
            "path": "src/lib.rs",
            "oldText": "old",
            "newText": "new",
            "changes": [{ "startLine": 4 }],
        });
        for event in action_events(
            "editFile",
            &serde_json::json!({}),
            Some(&result),
            None,
            1,
            0,
            None,
        ) {
            emitter.on_action(event);
        }
        emitter.on_read_only_call();
        assert_eq!(emitter.read_only_calls(), 1);
        let frame = rx.try_recv().expect("sandbox event");
        let Event::SandboxAction(action) = frame.event else {
            panic!("expected sandbox action");
        };
        assert_eq!(action.parent_call_id, "call_1");
        assert_eq!(
            action.action.paths[0],
            PathBuf::from("/workspace/src/lib.rs")
        );
        assert_eq!(action.action.lines, vec![4]);
    }

    #[test]
    fn excessive_actions_collapse_into_a_summary() {
        let (emitter, mut rx) = emitter();
        let base = action_events(
            "editFile",
            &serde_json::json!({}),
            Some(&serde_json::json!({ "path": "src/x.rs" })),
            None,
            1,
            0,
            None,
        )[0]
        .clone();
        for index in 0..MAX_OBSERVED_ACTIONS + 4 {
            let mut event = base.clone();
            event.action_id = format!("action-{index}");
            emitter.on_action(event);
        }
        let mut saw_summary = false;
        while let Ok(frame) = rx.try_recv() {
            let Event::SandboxAction(action) = frame.event else {
                continue;
            };
            if action.action.summary {
                saw_summary = true;
            }
        }
        assert!(saw_summary);
    }

    #[test]
    fn sensitive_paths_never_ship_content() {
        let (emitter, mut rx) = emitter();
        let result = serde_json::json!({
            "path": ".env",
            "oldText": "TOKEN=1",
            "newText": "TOKEN=2",
            "changes": [{ "startLine": 1 }],
        });
        let events = action_events(
            "editFile",
            &serde_json::json!({ "path": ".env" }),
            Some(&result),
            None,
            1,
            0,
            None,
        );
        emitter.on_action(events[1].clone());
        let frame = rx.try_recv().expect("sandbox event");
        let Event::SandboxAction(action) = frame.event else {
            panic!("expected sandbox action");
        };
        assert!(action.action.paths[0].ends_with(".env"));
        assert_eq!(action.action.old_text, None);
        assert_eq!(action.action.new_text, None);
        assert_eq!(action.action.title, "Edit sensitive path");
    }

    #[test]
    fn oversized_events_are_downgraded_to_locations() {
        let (emitter, mut rx) = emitter();
        let mut event = action_events(
            "editFile",
            &serde_json::json!({}),
            Some(&serde_json::json!({ "path": "src/big.rs" })),
            None,
            1,
            0,
            None,
        )[0]
        .clone();
        event.new_text = Some("x".repeat(MAX_SAFE_EVENT_BYTES + 1));
        assert!(serialized_size(&event) > MAX_SAFE_EVENT_BYTES);
        emitter.on_action(downgrade_to_locations(event));
        let frame = rx.try_recv().expect("event");
        let Event::SandboxAction(action) = frame.event else {
            panic!("expected sandbox action");
        };
        assert!(action.action.new_text.is_none());
        assert!(action.action.truncated);
    }
}
