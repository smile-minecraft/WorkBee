//! Broker-side side-channel emitter for sandbox actions.
//!
//! Every action is broadcast as a broker IPC event. The event never enters the LLM request and is
//! only forwarded to subscribers that explicitly opted in with `includeSandboxActions`.

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};

use tokio::sync::broadcast;
use workbee_codemode::{
    MAX_OBSERVED_ACTIONS, SandboxActionEvent, SandboxActionKind, SandboxActionObserver,
    SandboxActionPhase,
};

use crate::protocol::{BrokerSandboxAction, Event, EventFrame};

/// Approaching the one-MiB IPC frame ceiling: drop file content before encoding.
const MAX_SAFE_EVENT_BYTES: usize = 900 * 1024;

/// Per-call bookkeeping for the summary card.
///
/// One host call can produce several events (started and finished), so the ceiling counts
/// distinct `action_id`s, not events: 40 write calls collapse into 8, not into 48 events.
#[derive(Debug, Default)]
struct ActionTally {
    indices: HashMap<String, u32>,
    collapsed: u32,
    first_collapsed: Option<(u32, String)>,
}

/// Emits one `execute_code` call's actions as child-card events.
#[derive(Debug)]
pub struct SandboxActionEmitter {
    events: broadcast::Sender<EventFrame>,
    session_id: String,
    run_id: String,
    parent_call_id: String,
    workspace_root: PathBuf,
    tally: Mutex<ActionTally>,
    read_only_calls: AtomicU32,
    changed_files: AtomicU32,
    commands: AtomicU32,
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
            tally: Mutex::new(ActionTally::default()),
            read_only_calls: AtomicU32::new(0),
            changed_files: AtomicU32::new(0),
            commands: AtomicU32::new(0),
        }
    }

    /// Read-only host calls counted for the outer card's `_meta.workbee`.
    pub fn read_only_calls(&self) -> u32 {
        self.read_only_calls.load(Ordering::Acquire)
    }

    /// Successful file-changing actions, collapsed ones included.
    pub fn changed_files(&self) -> u32 {
        self.changed_files.load(Ordering::Acquire)
    }

    /// Commands executed by the script, successful or not.
    pub fn commands(&self) -> u32 {
        self.commands.load(Ordering::Acquire)
    }

    /// Counts one settled action for the outer card's summary.
    ///
    /// This runs before the collapse decision on purpose: an action folded into the summary card
    /// still happened, and the counts describe the script's real work, not what was rendered.
    fn count(&self, event: &SandboxActionEvent) {
        if event.phase != SandboxActionPhase::Finished {
            return;
        }
        match event.kind {
            SandboxActionKind::Edit | SandboxActionKind::Delete | SandboxActionKind::Move => {
                if event.success {
                    self.changed_files.fetch_add(1, Ordering::Relaxed);
                }
            }
            SandboxActionKind::Execute => {
                self.commands.fetch_add(1, Ordering::Relaxed);
            }
            SandboxActionKind::PublishPr
            | SandboxActionKind::Other
            | SandboxActionKind::Unknown => {}
        }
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
            // The command line can name the sensitive path or embed a secret argument.
            action.command = None;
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

    /// Sends one phase of the summary card, addressed by a stable id so the final count updates
    /// the card the first collapsed action opened instead of creating a second one.
    fn send_summary(&self, phase: SandboxActionPhase, count: u32, step: u32, tool_name: &str) {
        self.send(SandboxActionEvent {
            action_id: format!("{}-summary", self.parent_call_id),
            step,
            tool_name: tool_name.to_string(),
            kind: SandboxActionKind::Other,
            phase,
            success: true,
            title: format!("{count} more sandbox actions"),
            paths: Vec::new(),
            lines: Vec::new(),
            old_text: None,
            new_text: None,
            output_preview: None,
            error: None,
            url: None,
            command: None,
            exit_code: None,
            timed_out: None,
            truncated: true,
            summary: true,
        });
    }
}

impl SandboxActionObserver for SandboxActionEmitter {
    fn on_action(&self, event: SandboxActionEvent) {
        self.count(&event);

        enum Outcome {
            Send,
            Collapsed,
            FirstCollapsed(u32),
        }

        let outcome = {
            let mut tally = self.tally.lock().unwrap_or_else(|err| err.into_inner());
            match tally.indices.get(&event.action_id).copied() {
                Some(index) if index < MAX_OBSERVED_ACTIONS as u32 => Outcome::Send,
                Some(_) => Outcome::Collapsed,
                None => {
                    let index = tally.indices.len() as u32;
                    tally.indices.insert(event.action_id.clone(), index);
                    if index < MAX_OBSERVED_ACTIONS as u32 {
                        Outcome::Send
                    } else {
                        tally.collapsed += 1;
                        if tally.first_collapsed.is_none() {
                            tally.first_collapsed = Some((event.step, event.tool_name.clone()));
                        }
                        if index == MAX_OBSERVED_ACTIONS as u32 {
                            Outcome::FirstCollapsed(tally.collapsed)
                        } else {
                            Outcome::Collapsed
                        }
                    }
                }
            }
        };

        match outcome {
            Outcome::Send => self.send(event),
            Outcome::Collapsed => {}
            Outcome::FirstCollapsed(count) => {
                self.send_summary(
                    SandboxActionPhase::Started,
                    count,
                    event.step,
                    &event.tool_name,
                );
            }
        }
    }

    fn on_read_only_call(&self) {
        self.read_only_calls.fetch_add(1, Ordering::Relaxed);
    }

    fn on_finish(&self) {
        let settled = {
            let tally = self.tally.lock().unwrap_or_else(|err| err.into_inner());
            match tally.first_collapsed.clone() {
                Some((step, tool_name)) if tally.collapsed > 0 => {
                    Some((tally.collapsed, step, tool_name))
                }
                _ => None,
            }
        };
        if let Some((count, step, tool_name)) = settled {
            self.send_summary(SandboxActionPhase::Finished, count, step, &tool_name);
        }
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
    fn excessive_actions_collapse_into_an_updated_summary() {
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
        // 40 write calls emit 80 events; the ceiling counts calls, so 32 cards stay and 8 collapse.
        for index in 0..40 {
            for phase in [SandboxActionPhase::Started, SandboxActionPhase::Finished] {
                let mut event = base.clone();
                event.action_id = format!("action-{index}");
                event.phase = phase;
                emitter.on_action(event);
            }
        }
        emitter.on_finish();

        let mut summaries = Vec::new();
        let mut individual = 0;
        while let Ok(frame) = rx.try_recv() {
            let Event::SandboxAction(action) = frame.event else {
                continue;
            };
            if action.action.summary {
                summaries.push(action.action);
            } else {
                individual += 1;
            }
        }
        assert_eq!(individual, MAX_OBSERVED_ACTIONS * 2);
        assert_eq!(summaries.len(), 2, "{summaries:?}");
        assert_eq!(summaries[0].phase, SandboxActionPhase::Started);
        assert_eq!(summaries[0].title, "1 more sandbox actions");
        assert_eq!(summaries[1].phase, SandboxActionPhase::Finished);
        assert_eq!(summaries[1].title, "8 more sandbox actions");
        assert_eq!(summaries[0].action_id, summaries[1].action_id);
    }

    #[test]
    fn a_sensitive_path_clears_the_command() {
        let (emitter, mut rx) = emitter();
        let args = serde_json::json!({ "preset": "cat", "args": [".env"] });
        let result = serde_json::json!({
            "exitCode": 0,
            "stdout": "TOKEN=1",
            "stderr": "",
            "timedOut": false,
        });
        let mut event =
            action_events("runPreset", &args, Some(&result), None, 1, 0, None)[1].clone();
        assert_eq!(event.command.as_deref(), Some("cat .env"));
        event.paths = vec![PathBuf::from(".env")];
        emitter.on_action(event);
        let frame = rx.try_recv().expect("sandbox event");
        let Event::SandboxAction(action) = frame.event else {
            panic!("expected sandbox action");
        };
        assert!(action.action.paths[0].ends_with(".env"));
        assert_eq!(action.action.command, None);
        assert_eq!(action.action.output_preview, None);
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

    fn observe(
        emitter: &SandboxActionEmitter,
        tool_name: &str,
        args: serde_json::Value,
        result: serde_json::Value,
    ) {
        for event in action_events(tool_name, &args, Some(&result), None, 1, 0, None) {
            emitter.on_action(event);
        }
    }

    #[test]
    fn two_edits_and_one_preset_are_counted_for_the_outer_card() {
        use serde_json::json;
        let (emitter, _rx) = emitter();
        for path in ["src/a.rs", "src/b.rs"] {
            observe(
                &emitter,
                "editFile",
                json!({ "path": path }),
                json!({ "path": path, "oldText": "", "newText": "x\n" }),
            );
        }
        observe(
            &emitter,
            "runPreset",
            json!({ "preset": "cargo", "args": ["test"] }),
            json!({ "exitCode": 1, "stdout": "", "stderr": "boom", "timedOut": false }),
        );

        assert_eq!(emitter.changed_files(), 2);
        assert_eq!(emitter.commands(), 1, "a failed command still ran");
    }

    #[test]
    fn collapsed_actions_still_count_and_failed_edits_and_publishes_do_not() {
        use serde_json::json;
        let (emitter, _rx) = emitter();
        let settled = action_events(
            "editFile",
            &json!({}),
            Some(&json!({ "path": "src/x.rs" })),
            None,
            1,
            0,
            None,
        )[1]
        .clone();
        let total = (MAX_OBSERVED_ACTIONS + 5) as u32;
        for index in 0..total {
            let mut event = settled.clone();
            event.action_id = format!("action-{index}");
            emitter.on_action(event);
        }
        assert_eq!(
            emitter.changed_files(),
            total,
            "actions folded into the summary card still happened"
        );

        let mut failed = settled.clone();
        failed.action_id = "failed".to_string();
        failed.success = false;
        emitter.on_action(failed);
        assert_eq!(
            emitter.changed_files(),
            total,
            "a failed edit changed nothing"
        );

        let mut published = settled;
        published.action_id = "published".to_string();
        published.kind = SandboxActionKind::PublishPr;
        emitter.on_action(published);
        assert_eq!(emitter.changed_files(), total);
        assert_eq!(emitter.commands(), 0);
    }
}
