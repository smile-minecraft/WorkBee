//! `workbee status`: who summoned which bees, and what each one is working on.
//!
//! One [`Snapshot`] (broker info plus every retained session) is grouped into a tree
//!
//! ```text
//! broker
//! └─ caller (the orchestrator: client name, protocol face, pid, launching process)
//!    └─ work (workId / projectId the orchestrator attached)
//!       └─ bee (session: profile, state, steps, tokens, prompt)
//! ```
//!
//! and rendered as an interactive TUI ([`crate::tui`]), plain text, a Mermaid flowchart, or an
//! HTML page that renders that flowchart. The page loads Mermaid from the jsDelivr CDN; offline it
//! still shows the diagram source and the bee table.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::IsTerminal;
use std::path::PathBuf;
use std::process::ExitCode;

use chrono::{DateTime, Utc};
use serde::Serialize;
use workbee_broker::BrokerClient;
use workbee_broker::protocol::{
    BrokerInfoResult, CallerInfo, CallerKind, ListSessionsParams, SessionState, SessionStatus,
};
use workbee_core::{StepLimit, StopReason};

use crate::context::RuntimeContext;
use crate::ops::{block_on, clip, connect_existing, fail, profile_name};

/// Everything one status view shows.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    /// `None` when no broker is running.
    pub broker: Option<BrokerInfoResult>,
    pub sessions: Vec<SessionStatus>,
    pub taken_at: DateTime<Utc>,
    /// Whether the running broker loaded the same configuration as this shell.
    pub config_matches: Option<bool>,
}

impl Snapshot {
    /// Reads a snapshot over an existing connection, or an empty one when `client` is `None`.
    pub async fn read(
        client: Option<&mut BrokerClient>,
        include_finished: bool,
        fingerprint: &str,
    ) -> Result<Self, workbee_broker::BrokerError> {
        let Some(client) = client else {
            return Ok(Self {
                broker: None,
                sessions: Vec::new(),
                taken_at: Utc::now(),
                config_matches: None,
            });
        };
        let info = client.broker_info().await?;
        let sessions = client
            .list_sessions(ListSessionsParams { include_finished })
            .await?
            .sessions;
        Ok(Self {
            config_matches: Some(info.config_fingerprint.as_deref() == Some(fingerprint)),
            broker: Some(info),
            sessions,
            taken_at: Utc::now(),
        })
    }

    /// Groups sessions by caller, then by work item.
    pub fn tree(&self) -> Vec<CallerGroup> {
        let mut callers: BTreeMap<CallerKey, BTreeMap<WorkKey, Vec<SessionStatus>>> =
            BTreeMap::new();
        for session in &self.sessions {
            callers
                .entry(CallerKey(session.caller.clone()))
                .or_default()
                .entry(WorkKey {
                    work_id: session.work_id.clone(),
                    project_id: session.project_id.clone(),
                })
                .or_default()
                .push(session.clone());
        }
        let mut groups: Vec<CallerGroup> = callers
            .into_iter()
            .map(|(caller, works)| CallerGroup {
                caller: caller.0,
                works: works
                    .into_iter()
                    .map(|(key, sessions)| WorkGroup {
                        work_id: key.work_id,
                        project_id: key.project_id,
                        sessions,
                    })
                    .collect(),
            })
            .collect();
        // Unknown callers first, then by name; the key order breaks ties deterministically.
        groups.sort_by_cached_key(|group| (group.caller.is_some(), group.title()));
        groups
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct CallerKey(Option<CallerInfo>);

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct WorkKey {
    work_id: Option<String>,
    project_id: Option<String>,
}

/// Bees one orchestrator summoned.
#[derive(Debug, Clone)]
pub struct CallerGroup {
    pub caller: Option<CallerInfo>,
    pub works: Vec<WorkGroup>,
}

impl CallerGroup {
    /// Headline: who this is.
    pub fn title(&self) -> String {
        self.caller
            .as_ref()
            .map(CallerInfo::display_name)
            .unwrap_or_else(|| "unknown caller".to_string())
    }

    /// Detail: protocol face, client pid, and the process that launched it.
    pub fn subtitle(&self) -> String {
        let Some(caller) = &self.caller else {
            return "spawned without caller information".to_string();
        };
        let face = match caller.kind {
            CallerKind::Acp => "ACP",
            CallerKind::Mcp => "MCP",
            CallerKind::Cli => "CLI",
        };
        let mut out = format!("{face} · pid {}", caller.pid);
        if let Some(version) = &caller.client_version {
            let _ = write!(out, " · v{version}");
        }
        match (&caller.parent_name, caller.parent_pid) {
            (Some(name), Some(pid)) => {
                let _ = write!(out, " · under {name} ({pid})");
            }
            (None, Some(pid)) => {
                let _ = write!(out, " · under pid {pid}");
            }
            _ => {}
        }
        if caller.label.is_some()
            && let Some(client) = &caller.client_name
        {
            let _ = write!(out, " · client {client}");
        }
        out
    }

    /// Sessions of this caller that have not finished.
    pub fn active(&self) -> usize {
        self.works
            .iter()
            .flat_map(|work| &work.sessions)
            .filter(|session| !session.state.is_finished())
            .count()
    }
}

/// Bees working on one work item.
#[derive(Debug, Clone)]
pub struct WorkGroup {
    pub work_id: Option<String>,
    pub project_id: Option<String>,
    pub sessions: Vec<SessionStatus>,
}

impl WorkGroup {
    /// `work W-1 · project P` or `no work id`.
    pub fn title(&self) -> String {
        match (&self.work_id, &self.project_id) {
            (Some(work), Some(project)) => format!("work {work} · project {project}"),
            (Some(work), None) => format!("work {work}"),
            (None, Some(project)) => format!("project {project} (no work id)"),
            (None, None) => "no work id".to_string(),
        }
    }
}

/// `running`, `queued`, or the stop reason of a finished session.
pub fn state_label(session: &SessionStatus) -> String {
    match session.state {
        SessionState::Queued => "queued".to_string(),
        SessionState::Running if session.cancel_requested => "stopping".to_string(),
        SessionState::Running => "running".to_string(),
        SessionState::Finished => match session.stop_reason {
            Some(StopReason::Completed) => "done".to_string(),
            Some(StopReason::MaxSteps) => "max_steps".to_string(),
            Some(StopReason::Timeout) => "timeout".to_string(),
            Some(StopReason::Stalled) => "stalled".to_string(),
            Some(StopReason::LoopBreaker) => "loop_break".to_string(),
            Some(StopReason::Cancelled) => "cancelled".to_string(),
            Some(StopReason::PolicyDenied) => "denied".to_string(),
            Some(StopReason::ContextExhausted) => "exhausted".to_string(),
            Some(StopReason::Failed) | None => "failed".to_string(),
        },
    }
}

/// `1.2s`, `3m04s`, `1h02m`.
pub fn human_duration(ms: u64) -> String {
    let secs = ms / 1000;
    if secs < 60 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else if secs < 3600 {
        format!("{}m{:02}s", secs / 60, secs % 60)
    } else {
        format!("{}h{:02}m", secs / 3600, (secs % 3600) / 60)
    }
}

/// `950`, `12.3k`, `1.4M`.
pub fn human_tokens(tokens: u64) -> String {
    match tokens {
        0..1_000 => tokens.to_string(),
        1_000..1_000_000 => format!("{:.1}k", tokens as f64 / 1_000.0),
        _ => format!("{:.1}M", tokens as f64 / 1_000_000.0),
    }
}

/// Formats an estimated USD amount; sub-dollar values keep four decimals so one cheap turn shows.
pub fn human_usd(usd: f64) -> String {
    if usd.abs() >= 1.0 {
        format!("${usd:.2}")
    } else {
        format!("${usd:.4}")
    }
}

/// `batch_01JABCDEF…` shortened to the last 8 characters.
pub fn short_batch(batch_id: &str) -> String {
    let tail: String = batch_id
        .chars()
        .rev()
        .take(8)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!("batch_…{tail}")
}

/// Tokens of a session (only known once it finished).
pub fn session_tokens(session: &SessionStatus) -> Option<u64> {
    session
        .telemetry_summary
        .as_ref()
        .map(|t| t.tokens.input + t.tokens.output)
}

/// `3/16`, or `3/∞` when the bee has no step ceiling (`max_steps == 0`).
pub fn steps_progress(steps: u32, max_steps: u32) -> String {
    match StepLimit::from_raw(max_steps) {
        StepLimit::Unlimited => format!("{steps}/∞"),
        StepLimit::Bounded(bound) => format!("{steps}/{bound}"),
    }
}

/// One-line description of a bee used by every renderer.
pub fn bee_line(session: &SessionStatus) -> String {
    let mut line = format!(
        "{} · {} · {} · {} steps · {}",
        short_id(&session.session_id),
        profile_name(session.profile),
        state_label(session),
        steps_progress(session.steps, session.max_steps),
        human_duration(session.elapsed_ms)
    );
    if let Some(tokens) = session_tokens(session) {
        let _ = write!(line, " · {} tok", human_tokens(tokens));
    }
    if let Some(cost) = session.cost_usd {
        let _ = write!(line, " · {}", human_usd(cost));
    }
    if let Some(batch) = &session.batch_id {
        let _ = write!(line, " · {}", short_batch(batch));
    }
    if !session.changed_files.is_empty() {
        let added: u64 = session.changed_files.iter().map(|file| file.added).sum();
        let removed: u64 = session.changed_files.iter().map(|file| file.removed).sum();
        let _ = write!(
            line,
            " · {} files +{added}/-{removed}",
            session.changed_files.len()
        );
    }
    if !session.preset_runs.is_empty() {
        let failed = session
            .preset_runs
            .iter()
            .filter(|run| run.exit_code != 0)
            .count();
        if failed > 0 {
            let _ = write!(
                line,
                " · {failed}/{} presets failed",
                session.preset_runs.len()
            );
        } else {
            let _ = write!(line, " · {} presets ok", session.preset_runs.len());
        }
    }
    if let Some(detail) = &session.stop_detail {
        let _ = write!(line, " · !{}", detail.cause);
    }
    line
}

/// `sess_01JABCDEF…` shortened to the last 8 characters of the ULID.
pub fn short_id(session_id: &str) -> String {
    let tail: String = session_id
        .chars()
        .rev()
        .take(8)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!("sess_…{tail}")
}

fn broker_headline(snapshot: &Snapshot) -> String {
    match &snapshot.broker {
        None => "WorkBee broker: not running".to_string(),
        Some(info) => {
            let model = info
                .llm
                .as_ref()
                .and_then(|llm| llm.endpoints.first())
                .map(|endpoint| endpoint.model.clone())
                .unwrap_or_else(|| "no llm".to_string());
            format!(
                "WorkBee broker · pid {} · v{} · {} · {} active · exec {}/{} · ram free {:.0}% · {} today",
                info.pid,
                info.version,
                model,
                info.active_sessions,
                info.queue.exec.in_use,
                info.queue.exec.limit,
                info.ram_free_ratio * 100.0,
                human_usd(info.daily_tokens.usd_used),
            )
        }
    }
}

/// Plain-text tree (used when stdout is not a terminal, or with `--text`).
pub fn render_text(snapshot: &Snapshot) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "{}", broker_headline(snapshot));
    if snapshot.config_matches == Some(false) {
        let _ = writeln!(
            out,
            "! the broker runs with a different configuration; `workbee broker restart` applies yours"
        );
    }
    let tree = snapshot.tree();
    if tree.is_empty() {
        let _ = writeln!(out, "└─ no bees");
        return out;
    }
    for (ci, caller) in tree.iter().enumerate() {
        let last_caller = ci + 1 == tree.len();
        let (branch, pad) = if last_caller {
            ("└─", "   ")
        } else {
            ("├─", "│  ")
        };
        let _ = writeln!(
            out,
            "{branch} {}  ({}; {} active)",
            caller.title(),
            caller.subtitle(),
            caller.active()
        );
        for (wi, work) in caller.works.iter().enumerate() {
            let last_work = wi + 1 == caller.works.len();
            let (wbranch, wpad) = if last_work {
                ("└─", "   ")
            } else {
                ("├─", "│  ")
            };
            let _ = writeln!(out, "{pad}{wbranch} {}", work.title());
            for (si, session) in work.sessions.iter().enumerate() {
                let last = si + 1 == work.sessions.len();
                let sbranch = if last { "└─" } else { "├─" };
                let _ = writeln!(out, "{pad}{wpad}{sbranch} {}", bee_line(session));
                let spad = if last { "   " } else { "│  " };
                if let Some(prompt) = &session.prompt_preview {
                    let _ = writeln!(out, "{pad}{wpad}{spad}   “{}”", clip(prompt, 100));
                }
                if let Some(branch) = &session.branch_name {
                    let _ = writeln!(out, "{pad}{wpad}{spad}   branch {branch}");
                }
            }
        }
    }
    if let Some(info) = &snapshot.broker {
        for line in fleet_lines(info) {
            let _ = writeln!(out, "{line}");
        }
    }
    out
}

/// Batch spending and AIMD window lines shared by `status --text` and `ps`.
pub fn fleet_lines(info: &BrokerInfoResult) -> Vec<String> {
    let mut lines = Vec::new();
    if !info.batches.is_empty() {
        lines.push("batches:".to_string());
        for batch in &info.batches {
            lines.push(format!(
                "  {} · {} bees ({} running) · {} tok · {}",
                short_batch(&batch.batch_id),
                batch.sessions,
                batch.running,
                human_tokens(batch.tokens),
                human_usd(batch.usd),
            ));
        }
    }
    if !info.aimd_buckets.is_empty() {
        lines.push("aimd buckets:".to_string());
        for bucket in &info.aimd_buckets {
            let cooldown = if bucket.cooldown_ms_remaining > 0 {
                format!(
                    " · cooling {:.1}s",
                    bucket.cooldown_ms_remaining as f64 / 1_000.0
                )
            } else {
                String::new()
            };
            lines.push(format!(
                "  {} · {} · {} · cwnd {}/{}{}",
                bucket.endpoint,
                bucket.model,
                bucket.key_fingerprint,
                bucket.cwnd,
                bucket.max_cwnd,
                cooldown,
            ));
        }
    }
    lines
}

/// Escapes text for a Mermaid `["..."]` label.
fn mermaid_label(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('\n', " ")
}

/// Mermaid flowchart of the same tree. States become classes so a renderer can colour them.
pub fn render_mermaid(snapshot: &Snapshot) -> String {
    let mut out = String::from("flowchart LR\n");
    let _ = writeln!(
        out,
        "  broker[\"{}\"]",
        mermaid_label(&broker_headline(snapshot))
    );
    let _ = writeln!(out, "  class broker broker");
    for (ci, caller) in snapshot.tree().iter().enumerate() {
        let caller_id = format!("c{ci}");
        let _ = writeln!(
            out,
            "  {caller_id}[\"<b>{}</b><br/>{}\"]",
            mermaid_label(&caller.title()),
            mermaid_label(&caller.subtitle())
        );
        let _ = writeln!(out, "  class {caller_id} caller");
        let _ = writeln!(out, "  broker --> {caller_id}");
        for (wi, work) in caller.works.iter().enumerate() {
            let work_id = format!("c{ci}w{wi}");
            let _ = writeln!(out, "  {work_id}[\"{}\"]", mermaid_label(&work.title()));
            let _ = writeln!(out, "  class {work_id} work");
            let _ = writeln!(out, "  {caller_id} --> {work_id}");
            for (si, session) in work.sessions.iter().enumerate() {
                let bee_id = format!("c{ci}w{wi}s{si}");
                let mut label = mermaid_label(&bee_line(session));
                if let Some(prompt) = &session.prompt_preview {
                    let _ = write!(label, "<br/><i>{}</i>", mermaid_label(&clip(prompt, 60)));
                }
                let _ = writeln!(out, "  {bee_id}[\"{label}\"]");
                let class = match session.state {
                    SessionState::Queued => "queued",
                    SessionState::Running => "running",
                    SessionState::Finished
                        if session.stop_reason == Some(StopReason::Completed) =>
                    {
                        "done"
                    }
                    SessionState::Finished => "stopped",
                };
                let _ = writeln!(out, "  class {bee_id} {class}");
                let _ = writeln!(out, "  {work_id} --> {bee_id}");
            }
        }
    }
    out.push_str(
        "  classDef broker fill:#1f2937,color:#f9fafb,stroke:#111827\n\
         \x20 classDef caller fill:#fef3c7,color:#78350f,stroke:#d97706\n\
         \x20 classDef work fill:#e0e7ff,color:#312e81,stroke:#6366f1\n\
         \x20 classDef running fill:#dcfce7,color:#14532d,stroke:#16a34a\n\
         \x20 classDef queued fill:#f3f4f6,color:#374151,stroke:#9ca3af\n\
         \x20 classDef done fill:#ecfeff,color:#155e75,stroke:#0891b2\n\
         \x20 classDef stopped fill:#fee2e2,color:#7f1d1d,stroke:#dc2626\n",
    );
    out
}

fn html_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Single-file page: the Mermaid diagram plus a table of every bee.
///
/// Mermaid itself comes from the jsDelivr CDN, so the diagram needs network access; offline the
/// `<pre class="mermaid">` source and the table still render.
pub fn render_html(snapshot: &Snapshot) -> String {
    let mut rows = String::new();
    for caller in snapshot.tree() {
        for work in &caller.works {
            for session in &work.sessions {
                let _ = write!(
                    rows,
                    "<tr><td>{}</td><td>{}</td><td><code>{}</code></td><td>{}</td><td>{}</td>\
                     <td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
                    html_escape(&caller.title()),
                    html_escape(&work.title()),
                    html_escape(&session.session_id),
                    profile_name(session.profile),
                    html_escape(&state_label(session)),
                    steps_progress(session.steps, session.max_steps),
                    session_tokens(session)
                        .map(human_tokens)
                        .unwrap_or_default(),
                    session.cost_usd.map(human_usd).unwrap_or_default(),
                    session
                        .batch_id
                        .as_deref()
                        .map(short_batch)
                        .unwrap_or_default(),
                    html_escape(session.prompt_preview.as_deref().unwrap_or("")),
                );
            }
        }
    }
    if rows.is_empty() {
        rows.push_str("<tr><td colspan=\"10\">no bees</td></tr>");
    }
    format!(
        r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>WorkBee Swarm</title>
<style>
  :root {{ --bg:#ffffff; --fg:#111827; --muted:#6b7280; --line:#e5e7eb; }}
  @media (prefers-color-scheme: dark) {{ :root {{ --bg:#0b0f17; --fg:#e5e7eb; --muted:#9ca3af; --line:#1f2937; }} }}
  body {{ margin:0; padding:24px 16px; background:var(--bg); color:var(--fg);
         font:14px/1.5 ui-sans-serif, system-ui, -apple-system, "Segoe UI", sans-serif; }}
  main {{ max-width:1200px; margin:0 auto; }}
  h1 {{ font-size:20px; margin:0 0 4px; }}
  p.meta {{ color:var(--muted); margin:0 0 16px; }}
  .diagram {{ overflow-x:auto; border:1px solid var(--line); border-radius:8px; padding:12px; background:#fff; }}
  table {{ width:100%; border-collapse:collapse; margin-top:20px; }}
  th, td {{ text-align:left; padding:6px 8px; border-bottom:1px solid var(--line); vertical-align:top; }}
  th {{ color:var(--muted); font-weight:600; }}
  .wrap {{ overflow-x:auto; }}
  code {{ font-size:12px; }}
</style>
</head>
<body>
<main>
<h1>WorkBee swarm</h1>
<p class="meta">{headline} · snapshot {taken}</p>
<div class="diagram"><pre class="mermaid">
{mermaid}</pre></div>
<div class="wrap"><table>
<thead><tr><th>Caller</th><th>Work</th><th>Session</th><th>Profile</th><th>State</th><th>Steps</th><th>Tokens</th><th>Cost</th><th>Batch</th><th>Prompt</th></tr></thead>
<tbody>{rows}</tbody>
</table></div>
</main>
<script type="module">
  import mermaid from "https://cdn.jsdelivr.net/npm/mermaid@11.4.1/dist/mermaid.esm.min.mjs";
  mermaid.initialize({{ startOnLoad: true, securityLevel: "strict", flowchart: {{ htmlLabels: true }} }});
</script>
</body>
</html>
"#,
        headline = html_escape(&broker_headline(snapshot)),
        taken = snapshot.taken_at.format("%Y-%m-%d %H:%M:%S UTC"),
        mermaid = html_escape(&render_mermaid(snapshot)),
    )
}

/// Output selected by `workbee status` flags.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StatusFormat {
    /// Interactive TUI when stdout is a terminal, text otherwise.
    Auto,
    Text,
    Json,
    Mermaid,
    /// Write an HTML page (default `<data_dir>/status.html`) and optionally open it.
    Html {
        path: Option<PathBuf>,
        open: bool,
    },
}

/// Runs `workbee status`.
pub fn run(format: StatusFormat, include_finished: bool) -> ExitCode {
    let context = match RuntimeContext::load(None) {
        Ok(context) => context,
        Err(err) => return fail(format!("configuration error: {err}")),
    };
    if format == StatusFormat::Auto && std::io::stdout().is_terminal() {
        return match crate::tui::run(context, include_finished) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => fail(err),
        };
    }
    let fingerprint = context.fingerprint();
    let snapshot = block_on(async {
        let mut client = connect_existing(&context).await?;
        Snapshot::read(client.as_mut(), include_finished, &fingerprint).await
    });
    let snapshot = match snapshot {
        Ok(Ok(snapshot)) => snapshot,
        Ok(Err(err)) => return fail(err),
        Err(err) => return fail(err),
    };
    match format {
        StatusFormat::Auto | StatusFormat::Text => print!("{}", render_text(&snapshot)),
        StatusFormat::Mermaid => print!("{}", render_mermaid(&snapshot)),
        StatusFormat::Json => match serde_json::to_string_pretty(&snapshot) {
            Ok(text) => println!("{text}"),
            Err(err) => return fail(err),
        },
        StatusFormat::Html { path, open } => {
            let path = path.unwrap_or_else(|| context.layout().data_dir().join("status.html"));
            if let Err(err) = write_html(&path, &snapshot) {
                return fail(format!("{}: {err}", path.display()));
            }
            println!("{}", path.display());
            if open && let Err(err) = open_in_browser(&path) {
                return fail(format!("could not open {}: {err}", path.display()));
            }
        }
    }
    ExitCode::SUCCESS
}

/// Writes the HTML page, creating parent directories.
pub fn write_html(path: &std::path::Path, snapshot: &Snapshot) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, render_html(snapshot))
}

/// Opens `path` with the platform opener (`open` on macOS, `xdg-open` elsewhere).
pub fn open_in_browser(path: &std::path::Path) -> std::io::Result<()> {
    let opener = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let status = std::process::Command::new(opener)
        .arg(path)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(std::io::Error::other(format!(
            "{opener} exited with {status}"
        )))
    }
}

#[cfg(test)]
pub(crate) mod fixtures {
    use super::*;
    use workbee_broker::protocol::SessionTelemetrySummary;
    use workbee_core::{PolicyProfile, TokenMetrics};

    pub(crate) fn session(
        id: &str,
        caller: Option<CallerInfo>,
        work: Option<&str>,
        state: SessionState,
    ) -> SessionStatus {
        SessionStatus {
            session_id: id.to_string(),
            state,
            stop_reason: state.is_finished().then_some(StopReason::Completed),
            stop_detail: None,
            profile: PolicyProfile::Editor,
            steps: 3,
            max_steps: 16,
            created_at: Utc::now(),
            started_at: None,
            ended_at: None,
            elapsed_ms: 12_500,
            queue_wait_ms: 0,
            work_id: work.map(str::to_string),
            project_id: None,
            worktree_path: None,
            branch_name: Some(format!("workbee/{id}")),
            base_commit: None,
            completed_commit: None,
            pr_url: None,
            changed_files: Vec::new(),
            preset_runs: Vec::new(),
            structured_output: None,
            structured_output_error: None,
            dependency_notes: Vec::new(),
            tags: workbee_core::Tags::new(),
            summary: None,
            caller,
            repo_root: None,
            prompt_preview: Some("Fix the \"parser\" <now>".to_string()),
            model: Some("fast".to_string()),
            batch_id: None,
            cost_usd: None,
            telemetry_summary: state.is_finished().then(|| SessionTelemetrySummary {
                tokens: TokenMetrics {
                    input: 1_000,
                    cache_read: 0,
                    cache_write: 0,
                    output: 250,
                },
                ..SessionTelemetrySummary::default()
            }),
            cancel_requested: false,
        }
    }

    pub(crate) fn caller(name: &str, pid: u32, kind: CallerKind) -> CallerInfo {
        CallerInfo {
            kind,
            client_name: Some(name.to_string()),
            client_version: Some("1.0".to_string()),
            pid,
            parent_pid: Some(pid - 1),
            parent_name: Some(format!("{name}-host")),
            label: None,
        }
    }

    pub(crate) fn snapshot() -> Snapshot {
        let claude = caller("claude-code", 400, CallerKind::Mcp);
        let t3 = caller("t3code", 900, CallerKind::Acp);
        Snapshot {
            broker: None,
            sessions: vec![
                session(
                    "sess_01AAAAAAAAAAAAAAAAAAAAAAAA",
                    Some(claude.clone()),
                    Some("W-1"),
                    SessionState::Running,
                ),
                session(
                    "sess_01BBBBBBBBBBBBBBBBBBBBBBBB",
                    Some(claude),
                    Some("W-1"),
                    SessionState::Finished,
                ),
                session(
                    "sess_01CCCCCCCCCCCCCCCCCCCCCCCC",
                    Some(t3),
                    None,
                    SessionState::Queued,
                ),
                session(
                    "sess_01DDDDDDDDDDDDDDDDDDDDDDDD",
                    None,
                    None,
                    SessionState::Running,
                ),
            ],
            taken_at: Utc::now(),
            config_matches: Some(true),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::snapshot;
    use super::*;

    #[test]
    fn bees_are_grouped_under_their_caller_and_work_item() {
        let tree = snapshot().tree();
        let titles: Vec<String> = tree.iter().map(CallerGroup::title).collect();
        assert_eq!(titles, ["unknown caller", "claude-code", "t3code"]);
        let claude = &tree[1];
        assert_eq!(claude.works.len(), 1);
        assert_eq!(claude.works[0].title(), "work W-1");
        assert_eq!(claude.works[0].sessions.len(), 2);
        assert_eq!(claude.active(), 1);
        assert!(
            claude.subtitle().contains("MCP · pid 400"),
            "{}",
            claude.subtitle()
        );
        assert!(claude.subtitle().contains("under claude-code-host (399)"));
        assert_eq!(tree[2].works[0].title(), "no work id");
    }

    #[test]
    fn text_tree_names_caller_work_and_prompt() {
        let text = render_text(&snapshot());
        assert!(text.starts_with("WorkBee broker: not running\n"), "{text}");
        assert!(text.contains("├─ claude-code  (MCP · pid 400"), "{text}");
        assert!(text.contains("work W-1"), "{text}");
        assert!(
            text.contains("sess_…AAAAAAAA · editor · running · 3/16 steps"),
            "{text}"
        );
        assert!(
            text.contains("sess_…BBBBBBBB · editor · done · 3/16 steps · 12.5s · 1.2k tok"),
            "{text}"
        );
        assert!(text.contains("“Fix the \"parser\" <now>”"), "{text}");
    }

    #[test]
    fn an_unlimited_step_ceiling_reads_as_infinity_everywhere() {
        assert_eq!(steps_progress(3, 16), "3/16");
        assert_eq!(steps_progress(3, 0), "3/∞");
        let mut snapshot = snapshot();
        for session in &mut snapshot.sessions {
            session.max_steps = 0;
        }
        let text = render_text(&snapshot);
        assert!(text.contains("· 3/∞ steps ·"), "{text}");
        let html = render_html(&snapshot);
        assert!(html.contains("<td>3/∞</td>"), "{html}");
        for output in [text, html] {
            assert!(!output.contains("3/0"), "{output}");
        }
    }

    #[test]
    fn mermaid_links_broker_to_callers_to_work_to_bees_and_escapes_labels() {
        let mermaid = render_mermaid(&snapshot());
        assert!(mermaid.starts_with("flowchart LR\n"));
        assert!(mermaid.contains("broker --> c1"));
        assert!(mermaid.contains("c1 --> c1w0"));
        assert!(mermaid.contains("c1w0 --> c1w0s1"));
        assert!(mermaid.contains("class c1w0s0 running"));
        assert!(mermaid.contains("class c1w0s1 done"));
        assert!(
            mermaid.contains("&quot;parser&quot; &lt;now&gt;"),
            "{mermaid}"
        );
        assert!(!mermaid.contains("<now>"));
    }

    #[test]
    fn html_page_embeds_the_diagram_and_escapes_the_table() {
        let html = render_html(&snapshot());
        assert!(html.contains("<title>WorkBee Swarm</title>"));
        assert!(html.contains("<pre class=\"mermaid\">\nflowchart LR"));
        assert!(html.contains("mermaid@11.4.1"));
        assert!(html.contains("Fix the &quot;parser&quot; &lt;now&gt;"));
        assert!(!html.contains("Fix the \"parser\" <now>"));
    }
}
