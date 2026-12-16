# WorkBee Integration Guide

WorkBee is a standalone, zero-dependency Rust ACP v1 agent and Orchestrator MCP server. This guide covers registering WorkBee in generic ACP orchestrators (such as T3 Code), switching read-only mode and execution budgets via `session/set_config_option`, passing non-escalating per-task tracking data via prompt directives, choosing between ACP and Orchestrator MCP (`workbee mcp`), and integrating one-way telemetry with external work trackers such as SmileWork.

---

## Quick Start: Install → Init → Connect → First Swarm

New users—or an AI coding agent setting up WorkBee for you via the [Agent-First Install Spec](agent-install.md)—go from zero to a working swarm in three steps (the README carries the same flow in five languages):

1. **Install** the single binary: Homebrew (`brew install smile-minecraft/tap/workbee`), the shell installer (`workbee-installer.sh`), Windows WSL2 one-step PowerShell (`install-wsl.ps1`), `cargo binstall workbee` (`v0.3.1+`), or `cargo install --path crates/workbee-cli`.
2. **Configure with `workbee init`** — probes the local **Magpie** gateway (`127.0.0.1:3425/v1` or `WORKBEE_MAGPIE_URL`) first, ahead of Ollama (`127.0.0.1:11434`) and LM Studio (`127.0.0.1:1234`), lists models and `group/*` route groups, and reports which common API-key environment variables are set (names only; values are never read or written). When Magpie is detected interactively, init recommends installing the `magpie-agent-workbee` plugin or configuring `[llm]` directly. `--preset local|cloud|per-role|custom` picks a ready-made combination (`per-role` writes the legacy `[llm.profiles.scout|editor|verifier]` routing, still honoured with a deprecation warning), and non-interactive runs (`-y`) accept `--llm-protocol`, `--llm-api-key-file`, `--llm-scout-model`, `--llm-editor-model`, `--llm-verifier-model`, and `--json` (still no plaintext key flag). Before writing, init smoke-tests the selected endpoint: one minimal bee must complete a real `execute_code` round-trip, or init explains why (no tool calling, rejected Code Mode, timeout) and offers a model switch or a forced write (`--skip-smoke-test`). `workbee doctor` also diagnoses an unreachable Magpie gateway (`--offline` warns instead of failing).
3. **Connect your main agent with `workbee connect`** — preview by default; `--write` backs up and adds only the `workbee` MCP entry to Claude Code (`~/.claude.json`), Codex CLI (`~/.codex/config.toml`), or Cursor (`~/.cursor/mcp.json`), `--remove` undoes it, and `--install-skill` also installs the `workbee-swarm` dispatch guide. Inside WSL2, `workbee connect --wsl [<DISTRO>]` prints the Windows-side MCP and ACP bridge JSON without writing files across the WSL boundary.

Three 60-second first swarms: three read-only bees (`readOnly: true`) mapping an unfamiliar repository in parallel; one read-write bee per module fixing independent parts concurrently; read-only bees reviewing the same diff from different angles at once.

## Choosing Between ACP and Orchestrator MCP

One `workbee` binary exposes both protocol faces over stdio and routes both to the same local Unix Domain Socket resource broker (`workbee --broker`) per `WORKBEE_RUNTIME_DIR`.

| Surface | Invocation | When to use |
| :--- | :--- | :--- |
| **ACP v1** | `workbee [ACP flags]` | Interactive, single-task sessions inside a generic ACP orchestrator (such as T3 Code); switching `readOnly`/`budget` with `session/set_config_option`; scoping writes to `cwd` with `--scope-to-cwd`; passing `<!-- workbee: {...} -->` directives or `_meta.workbee`; streaming per-step `session/update` progress. |
| **Orchestrator MCP** | `workbee mcp` | Multi-agent swarm orchestration (`bee_spawn`, `bee_status`, `bee_cancel`, `bee_broker_info`) when you need to spawn a batch of parallel sessions in one call, set per-task `keepWorktree`, `branchName`, and `acceptance` criteria, block-wait with `bee_status` (`waitMode: "all"` or `"any"`), or cancel sessions and clean up worktrees with `bee_cancel`. |


### The LLM Endpoint Both Faces Share

Bees talk to the LLM endpoint in `[llm]` of `config.toml` (`base_url`, `protocol`, `model`, and where the key comes from: `api_key_env`, `api_key_file`, `api_key_command`, or `api_key` written directly by Magpie and masked in every diagnostic view; an exported `WORKBEE_LLM_API_KEY` still takes precedence over `[llm] api_key`). The legacy `[llm.profiles.<profile>]` table can still route the `scout`, `verifier`, or `editor` role names to another model or endpoint and logs a deprecation warning. Because every ACP and MCP process shares one broker, the endpoint belongs in `config.toml` rather than in each client registration's `env`: the broker reports a fingerprint of the configuration it loaded, clients with a different configuration log a warning, and `workbee broker restart` applies an edited file. `WORKBEE_LLM_BASE_URL` and `WORKBEE_LLM_MODEL` still override the file for the process that starts the broker.

### Authentication: Terminal Auth (`workbee init`)

WorkBee is the parallel worker-bee execution layer under a main agent, not an interactive chat agent, so it authenticates by configuring its LLM endpoint rather than by signing a user in:

- `initialize` always advertises one terminal auth method — `{ type: "terminal", id: "llm-endpoint", args: ["init"] }` — and answers even with no `config.toml`, no data directory, and no broker running (the broker starts lazily on the first prompt). This is the handshake the ACP Registry validator performs in CI.
- Until an endpoint resolves for the session, `session/new` and `authenticate` return ACP `AUTH_REQUIRED` (`-32000`) with a message naming `workbee init`. `authenticate` only re-validates the configuration; the setup itself happens in the separate terminal process the client launches for terminal auth.
- `workbee init` with no `--llm-*` flags asks for the base URL, model, and API-key variable name on a terminal; on a non-terminal it fails with that remedy named instead of writing an endpoint-less config (`-y` writes as given for scripts). It first auto-detects local Ollama/LM Studio endpoints and reports which common key variables are set (names only), `--preset` selects a ready-made combination (including `[llm.profiles.*]`), and the chosen endpoint must pass a pre-write smoke test — one successful `execute_code` round-trip — unless `--skip-smoke-test` is given.

### Who Summoned Which Bee

Every session records its caller, which `workbee status` (TUI, `--text`, `--mermaid`, `--html`, `--json`), `workbee ps`, and `list_sessions` report:

| Face | Caller name | Also recorded |
| :--- | :--- | :--- |
| ACP | `initialize.clientInfo.name` / `version` (for example `t3code`) | pid of the `workbee` ACP process and the process that launched it |
| MCP | `initialize.clientInfo.name` / `version` (for example `claude-code`), or the optional `bee_spawn.caller` label (64 printable characters) | pid of `workbee mcp` and the process that launched it |
| CLI | `workbee run --caller <label>` | pid of `workbee run` |

Bees are then grouped by the `workId` / `projectId` the caller attached. The caller is identity for operators only: it grants nothing and cannot change limits.

### Batches, Live Cost, and AIMD Windows

Every bee belongs to a **batch**. `bee_spawn` accepts an optional `batchId` per task; when it is omitted the broker generates one and returns it as `batchId` in the spawn result. Passing the same id groups several bees together, and `bee_cancel` accepts `batchIds` next to `sessionIds` to stop every live session of a batch at once (`workbee cancel --batch <id>`, or `b` in the status TUI). The ACP `SpawnTask` and `CancelSessionParams` carry the same optional fields, so callers that omit them keep the old behaviour.

Spending is accounted per completed LLM turn instead of at session end:

| Surface | New fields |
| :--- | :--- |
| `SessionStatus` (`bee_status`, `list_sessions`, `workbee ps`/`status --json`) | `batchId`, `costUsd` (estimated USD so far; absent until the first priced turn), `changedFiles`, `presetRuns`, `structuredOutput`, `structuredOutputError`, `stopDetail` |
| `BrokerInfoResult.dailyTokens` | `usdUsed`, `usdBudget` |
| `BrokerInfoResult` | `batches` (`batchId`, `sessions`, `running`, `tokens`, `usd`) and `aimdBuckets` (`endpoint`, `keyFingerprint`, `model`, `cwnd`, `maxCwnd`, `inFlight`, `cooldownMsRemaining`, `halvings`, `admitted`) |

`[limits]` gains three optional USD ceilings: `session_usd_budget`, `batch_usd_budget`, and `daily_usd_budget`. When a turn crosses one (or `daily_token_budget`), the bee is asked for its wrap-up summary first and cancelled only if it is still running after the grace period; with no ceiling set nothing changes. Prices come from the endpoint's resolved `LlmPricing` (`[llm.pricing]` or `[llm.profiles.<profile>].pricing`), fall back to the dated built-in table (`builtin_pricing = true` by default), and degrade to token-only accounting when the model has no price at all.

The broker keeps one **AIMD window per (endpoint, key fingerprint, model)** bucket. A 429/529 halves that bucket's `cwnd` once per rate-limit wave and shares the `Retry-After` cooldown across it; consecutive successes raise `cwnd` linearly back towards `max_io_concurrency`, and a cooling bucket waits without holding an I/O permit so other buckets keep sending. Only an irreversible fingerprint of the API key is ever reported, never the key itself.

### Fan-in Summaries: `batchId`, `detail`, and `outputSchema`

`bee_status` can collect a finished swarm in one call. Pass `batchId` instead of `sessionIds` (the two selectors are mutually exclusive — passing both is an error, never a silent intersection) and the response carries one entry per retained session of that batch. `detail: "compact"` keeps only the deterministic fields plus a one-line summary; `detail: "full"` keeps everything. The default depends on the selector: a `batchId` query defaults to compact, a `sessionIds` query keeps the previous full output, so no existing caller's response shrinks.

The new per-session fields are computed by the broker, never taken from the model's own report: `changedFiles` comes from `git diff --numstat <baseCommit>` captured at finalization, `presetRuns` records each executed preset with its real exit code, and `stopDetail` (`cause`, `reason`, bounded `failureSummary`) explains circuit-breaker stops. A task may also carry `outputSchema` (a JSON Schema capped at 16 KiB and 32 levels deep): the bee's final answer must be JSON matching it, the broker validates the documented keyword subset, retries once with the mismatch named, and otherwise reports `structuredOutput: null` with `structuredOutputError` — the session itself never fails for a bad structured answer.

At the batch level, `mergeConflicts` lists read-write worker pairs whose branches conflict: each pair is dry-run with `git merge-tree --write-tree`, which writes no ref and checks nothing out (git ≥ 2.38; `workbee doctor`'s `git version` check reports hosts that are too old, and those hosts get `mergeConflicts: null` with the reason in `mergeConflictsNote`).

### The Broker Outlives the Client That Started It

One broker serves every client, so its lifetime is deliberately **not** tied to whichever process happened to start it:

- **Its own process group (Unix).** The launcher starts `workbee --broker` with `process_group(0)`, so the daemon is never inside a client's process group. A harness that tears a client scope down with `kill(-pgid, SIGTERM)` — T3 Code does this when an ACP session closes — kills only that client. Before this, one workbee finishing could take the shared broker down with it, and every other client's prompt failed with an unattributed internal error. The guarantee is Unix-only: on Windows the daemon is spawned without a job object, so the equivalent `taskkill /T` problem is not addressed yet.
- **`SIGHUP` is ignored.** Closing the terminal that launched a client does not stop the daemon either; only `SIGTERM`, `SIGINT`, or an IPC `shutdown` does.
- **Idle exit, not client exit.** The daemon stays up for `[broker] idle_timeout_secs` (default `300`, `0` keeps it alive) after the last session and connection end, then exits on its own.
- **Stopping it explicitly.** `workbee broker stop` shuts the daemon down immediately and refuses while bees are running unless `--force` cancels them first; `workbee broker restart` applies an edited `config.toml`.
- **Ctrl+C is client-scoped.** Interrupting `workbee run` sends an IPC `cancel_session` for that bee and leaves the daemon and every other bee alone; a second Ctrl+C detaches the run and lets the bee wind down in the broker.

When the daemon does stop mid-turn (an operator stop, a crash, or an idle timeout that raced a client), the failure names it instead of collapsing into a bare internal error: the ACP `session/prompt` error message reads `WorkBee broker stopped (<reason>) while <sessionId> was running …`, the MCP tool error says the broker stopped and points at `workbee broker start`, and `workbee run` prints the same reason. The broker log's last line records the signal, the active session count, and the open connection count.

---

## Registering WorkBee in T3 Code (ACP)

### ACP Launch Defaults: `[acp]`, Flags, and Environment Variables

These settings apply **only in ACP mode** (running `workbee` with no subcommand). Each one can be set in three places, and the first one present wins:

1. the launch flag (for example `--keep-worktree`),
2. its environment variable (for example `WORKBEE_KEEP_WORKTREE`),
3. the `[acp]` section of `config.toml` (`~/.config/workbee/config.toml`, or the file named by `WORKBEE_CONFIG`).

| `[acp]` key | Flag | Environment variable | Default | Behaviour |
| :--- | :--- | :--- | :--- | :--- |
| `default_read_only` | `--default-read-only[=BOOL]` | `WORKBEE_DEFAULT_READ_ONLY` | `false` | Mode a session starts in when `session/new` names neither `session/set_config_option` nor `_meta.workbee.readOnly`. `true` starts a read-only worker: the OS sandbox mounts the repository read-only, only the session temp dir stays writable, no worktree is created, and file-writing tools plus `tools.publishPr` are refused. `false` starts a full read-write worker. |
| `require_read_only` | `--require-read-only[=BOOL]` | `WORKBEE_REQUIRE_READ_ONLY` | `false` | Locks every session of this process to read-only: a read-write request from `_meta.workbee.readOnly = false` or `session/set_config_option` is rejected with an error instead of widening the sandbox. |
| `scope_to_cwd` | `--scope-to-cwd[=BOOL]` | `WORKBEE_SCOPE_TO_CWD` | `true` | Locks read-write worker writes inside the workspace or worktree to the session `cwd` subtree whenever `_meta.workbee.scopePaths` is omitted. |
| `keep_worktree` | `--keep-worktree[=BOOL]` | `WORKBEE_KEEP_WORKTREE` | `true` | Keeps the read-write worker's worktree after each turn so the caller can review and merge the changes. `_meta.workbee.keepWorktree`, when sent, still wins for that session. |
| `reuse_linked_worktree` | `--reuse-linked-worktree[=BOOL]` | `WORKBEE_REUSE_LINKED_WORKTREE` | `true` | Reuses an already linked Git worktree (`.git` is a file) on a feature branch instead of nesting a second worktree inside it. Only applies to read-write sessions whose `cwd` qualifies; the main checkout, a detached `HEAD`, and `main`/`master` never do. |
| `confirm_publish_pr` | `--confirm-publish-pr[=BOOL]` | `WORKBEE_CONFIRM_PUBLISH_PR` | `false` | Off: `tools.publishPr` pushes as soon as its local prechecks pass. On: an ACP `editor` bee waits for the user to approve an ACP `session/request_permission` (branch, changed-file count, commit title, PR title) after the prechecks and before pushing; rejection, a 300-second timeout, an unsupported client, or a disconnect fails closed (nothing is pushed) and the bee finishes with a delivery report instead. MCP `bee_spawn` bees never confirm, and confirming never widens the `[permissions] allow_publish_pr` ceiling. |
| `carry_turns` | — | — | `3` | Earlier turns of the same ACP session replayed into follow-up prompts (`0` disables). |
| `carry_prompt_chars` / `carry_result_chars` | — | — | `2000` / `4000` | Character caps for carried request/result snippets in follow-up turns. |
| `images_enabled` | — | — | `true` | Advertises ACP `promptCapabilities.image` and accepts inline image blocks on `session/prompt`. Set `false` to degrade every image to a text placeholder instead. |
| `max_images_per_turn` | — | — | `4` | Maximum accepted images in one prompt turn; extra blocks degrade to text. |
| `max_image_bytes` | — | — | `5242880` | Maximum decoded size per inline image (5 MiB). |

A bare boolean flag means `true`; `--scope-to-cwd=false`, `--keep-worktree=false`, or `--reuse-linked-worktree=false` turns a setting from `config.toml` off for one registration. Boolean environment variables accept `true`/`1`/`yes` and `false`/`0`/`no`; any other value refuses to start.

Read-only and read-write are one orthogonal switch, not a privilege ladder: every bee is the same binary with the same tool set. `readOnly: true` removes the write half at the OS sandbox boundary (the repository is mounted read-only, only the session temp dir stays writable, no worktree is created, `tools.publishPr` and every file-writing tool are refused), while reading, searching, `tools.diagnostics`, and the `[presets].allow` commands that never write keep working. `readOnly: false` keeps the full loop: read → edit inside `scopePaths` (or the session worktree) → self-verify with `tools.runPreset` and `tools.diagnostics` → optionally `tools.publishPr`. Legacy profile names map onto that switch — `scout` and `verifier` → `readOnly: true`, `editor` → `readOnly: false` — and `[acp] default_profile` / `max_profile`, `--default-profile` / `--max-profile`, `WORKBEE_DEFAULT_PROFILE` / `WORKBEE_MAX_PROFILE`, `[limits].scout_max_steps`, MCP `bee_spawn.profile`, the ACP `profile` config option, and `[presets].scout` / `editor` / `verifier` are all still parsed, each with a deprecation warning.

A complete `config.toml` for a machine whose generic ACP client should be able to edit files looks like this (`workbee init` writes the same sections with their defaults; only `[acp]` and `[presets]` differ here):

```toml
[limits]
max_io_concurrency = 32
max_exec_concurrency = 8
min_free_ram_ratio = 0.2
default_max_steps = 48
# Legacy per-role step ceiling; a read-only worker now uses default_max_steps.
# scout_max_steps = 24
default_timeout_secs = 600
# Ceiling for one tools.runPreset command (cargo check, cargo test, ...); also cut to the time left in the session.
preset_timeout_secs = 300
max_context_tokens = 128000

[rules]
rules_file = ".workbee/RULES.md"
rules_max_tokens = 1500
fallback_agents_md = false
skill_dirs = ["~/.claude/skills", ".claude/skills"]
max_explicit_skills = 8
# Optional instructions appended to the frozen system prefix across all sessions.
# system_prompt_append = "Prefer concise diffs."

[storage]
data_dir = "/Volumes/YourExternalDrive/WorkBeeData"
on_missing_data_dir = "fail"
share_build_caches = true

[storage.retention]
transcripts_mode = "failures_only"
transcripts_max_mb = 50
transcripts_max_days = 7
telemetry_max_mb = 10
telemetry_max_backups = 1
# Leftover worktrees with no keep marker (crashed or discarded sessions) are reclaimed after this.
stale_worktree_ttl_mins = 60
# Kept worktrees (`keepWorktree`) are reclaimed after this many minutes; 0 keeps them until
# removed. A kept worktree the session left unchanged is removed as soon as the session ends.
kept_worktree_ttl_mins = 1440

[worktree]
# Clone already-installed dependency trees (node_modules, .venv) from the source checkout into
# each new worktree, so sandboxed tests can run without network access. Clones are
# copy-on-write (APFS clonefile via `cp -c` on macOS, reflink via `cp --reflink=always` on Linux)
# and are independent copies — never shared symlinks.
prewarm_deps = true
# What to do when neither filesystem supports copy-on-write cloning: "skip" (default) leaves the
# tree out and records a notice in the hand-off; "copy" copies the tree byte for byte.
dep_prewarm_fallback = "skip"

[presets]
# One allowlist for every worker, read-only and read-write alike. A read-only worker may still run
# these commands, but the OS sandbox keeps the checkout read-only, so anything that must write
# fails closed. The legacy `scout` / `editor` / `verifier` lists are still parsed with a
# deprecation warning each.
allow = [
  "rg",
  "git status",
  "git diff",
  "git log",
  "git add",
  "git commit",
  "cargo check",
  "cargo test",
  "cargo clippy",
  "cargo fmt",
  "bun test",
  "bun run",
  "npm test",
  "npm run",
  "pnpm test",
  "pnpm run",
  "pytest",
  "go test",
  "make",
]
allow_shell = false
env_passthrough = []

[permissions]
allow_non_git_editor = true
allow_in_place_editor = true
allow_protected_branch_in_place = false
reuse_linked_worktree = true
default_editor_scope_to_cwd = true
allow_network = false
allow_loopback = false
# Workspace-relative globs (a bare file name matches anywhere). They apply to file tools,
# tools.searchText / listFiles results, and path arguments of tools.runPreset alike.
extra_sensitive_patterns = []
allow_sensitive_patterns = []
max_consecutive_policy_denies = 5
search_tools_consumes_step = false
# With search_tools_consumes_step = false, only this many search_tools calls per session are free.
free_search_tools_calls = 8
# Hard ceiling for tools.publishPr: false disables publishing for every transport and request.
allow_publish_pr = true
# Default when a bee_spawn task omits allowPublishPr (off: the orchestrator integrates branches).
mcp_allow_publish_pr_default = false
# Default when an ACP client omits allowPublishPr (on: T3 Code-style editors publish their own PR).
acp_allow_publish_pr_default = true

[code_mode]
memory_limit_mb = 64
max_script_bytes = 65536
max_host_calls = 64
timeout_secs = 60
max_search_results = 16
spill_threshold_bytes = 24576
spill_preview_lines = 60
spill_read_max_lines = 400

[guardrails]
loop_breaker_threshold = 4
noop_threshold = 3
max_compactions = 16
max_consecutive_preset_denies = 5

[acp]
# Read-write by default; `require_read_only = true` (or `--require-read-only`) pins every session to
# read-only. The legacy `default_profile` / `max_profile` keys map scout/verifier to read-only and
# editor to read-write, each with a deprecation warning.
default_read_only = false
require_read_only = false
scope_to_cwd = true
keep_worktree = true
reuse_linked_worktree = true
carry_turns = 3
carry_prompt_chars = 2000
carry_result_chars = 4000
images_enabled = true
max_images_per_turn = 4
max_image_bytes = 5242880
```

With this file, a registration needs no flags or environment variables at all. Flags are only needed to make one registration differ from `config.toml`, as in the read-only registration example below.

### Inline Images on `session/prompt`

When `images_enabled = true`, `initialize` advertises `promptCapabilities.image` and the agent accepts ACP `ContentBlock::Image` blocks whose `data` field contains raw inline base64. Accepted MIME types are fixed to `image/png`, `image/jpeg`, `image/webp`, and `image/gif`; each decoded image is limited to `max_image_bytes`, and a turn to `max_images_per_turn`. Decoded bytes are staged under `<data_dir>/attachments/<sha256>.<ext>` with `0700`/`0600` permissions and renamed into place atomically. Only `{ sha256, mime, bytes }` crosses the broker IPC boundary, and the broker re-validates the digest, MIME type, byte count, and limits before use, so the 1 MiB frame cap stays unchanged.

A client-supplied `uri` is never fetched: URI-only blocks, disabled image input, unsupported MIME types, invalid base64, and limit violations all become `[image omitted: <reason>]` text with a warning, and the prompt continues. Images are attached only to the task's first user message, encoded natively for `openai_chat`, `openai_responses`, `anthropic_messages`, and `google_gemini`, and replaced by `[image: <mime>, <bytes> bytes, sha256:<12 chars>]` during compaction, carried turns, transcripts, and telemetry. Staged attachments older than 24 hours are reclaimed when the broker starts.

### Where Read-Write Worker Changes End Up

Over ACP, a read-write worker (`readOnly: false`) runs in an isolated Git worktree under `<data_dir>/worktrees/`, never in the client's checkout, unless `--reuse-linked-worktree` reuses an existing linked worktree (see below). WorkBee never commits on its own; a worker can commit, push, and open a PR explicitly with `tools.publishPr` (see [Publishing a Worker Branch](#publishing-a-worker-branch-toolspublishpr)). After every read-write turn the agent sends a final plain-text message, after the model's summary, so clients that ignore `_meta` still see the outcome:

```text
WorkBee editor result (changes are kept in a git worktree):
- worktree: /Volumes/YourExternalDrive/WorkBeeData/worktrees/sess_01J...
- branch: workbee/sess_01J...
- base commit: 80c058cfee70...
- completed commit: none (changes are not committed)
- changed files vs base (2; M modified, A added, D deleted, ? untracked):
  M src/auth.rs
  ? src/auth_tests.rs
Review, commit, or merge from that worktree; WorkBee reclaims it after 1440 minutes.
```

The changed-file list covers commits the worker made, uncommitted edits, deletions, and untracked files (up to 50 lines). The same location is in `_meta.telemetry` (`worktreePath`, `branchName`, `baseCommit`, `completedCommit`). When the worktree is **not** kept, the message says so instead: the worktree was removed with the turn and its changes were discarded, with a pointer to `--keep-worktree` / `[acp] keep_worktree`.

The branch of a broker-managed worktree is `workbee/<sessionId>`; it carries no external work or project id, because it is pushed to a remote.


#### Pre-warming Dependency Trees

Git never tracks `node_modules/` or `.venv/`, and the sandboxed preset runner has no network, so a freshly created worktree would otherwise be unable to run JS/Python tests. When `[worktree] prewarm_deps = true` (the default), creating an editor worktree clones those trees from the source checkout into the new worktree:

- **What is cloned.** `node_modules` and `.venv` at the checkout root, plus the same directory names in subdirectories up to 3 levels deep (bounded scan; at most 32 trees). Symlinked trees are never candidates.
- **How.** Copy-on-write only, via a `cp` subprocess (no unsafe FFI): `cp -c -R -P` on macOS (APFS `clonefile`) and `cp --reflink=always -R -P -a` on Linux (btrfs/xfs `FICLONE`). The trees are independent copies, never shared symlinks, so edits inside the worktree cannot leak into the source checkout or sibling worktrees.
- **Fallback.** When copy-on-write cloning is unavailable on either filesystem, `[worktree] dep_prewarm_fallback` decides: `"skip"` (default) leaves the tree out and records a `- dependencies: ... were not pre-warmed` notice in the editor hand-off; `"copy"` copies the tree byte for byte. Skipped trees are never silently shared.
- **Stale lockfiles.** If the session modifies a lockfile (`package-lock.json`, `pnpm-lock.yaml`, `yarn.lock`, `bun.lockb`, `bun.lock`, `uv.lock`, `poetry.lock`, `requirements*.txt`) relative to worktree creation, the hand-off adds `- dependencies: dependencies need reinstalling: lockfiles changed since the worktree was created (...)`. WorkBee never runs an install inside the sandbox; reinstall outside it.
- **Where the notices surface.** Both notices are computed when the editor session settles, before its worktree is removed, and are published as `dependencyNotes` on the session status (`bee_status`, MCP/CLI status output) as well as appended to the ACP editor delivery message. The field is omitted when there is nothing to report, so older clients are unaffected.
- **`.venv` absolute paths.** A cloned `.venv` keeps its original `pyvenv.cfg` (`home = ...`) and `bin/activate` shebangs pointing at the interpreter of the source checkout. That is usually still runnable because the interpreter path resolves to the same system Python, but console scripts and `sys.prefix`-sensitive tooling may keep referencing the source tree. Recreate the venv (`python3 -m venv .venv`) when exact isolation matters; WorkBee does not rewrite paths inside the clone.
- **Cleanup.** Pre-warmed trees live inside the worktree, so `workbee gc`, `workbee worktrees drop <sessionId>`, and turn-end removal reclaim them together with the worktree. The `<sessionId>.dep-prewarm.json` sidecar next to the worktree records what was cloned or skipped and the creation-time lockfile snapshot, and is removed with it. The source checkout's own trees are never touched.

#### Reusing a Linked Worktree

Orchestrators such as T3 Code may create the Git worktree themselves (`isolation: "worktree"`) and start the ACP session with that worktree as `cwd`. With `--reuse-linked-worktree` (or `[acp] reuse_linked_worktree = true`), an `editor` session then writes in that worktree instead of nesting a second one inside it. Reuse requires all of:

- `cwd` is inside a linked worktree: `git rev-parse --show-toplevel` succeeds and `<toplevel>/.git` is a **file** (the main checkout has a `.git` directory and never qualifies);
- `HEAD` is attached to a branch (`git symbolic-ref --quiet --short HEAD`), not detached;
- the branch is not `main`, `master`, or `HEAD`.

`useWorktree: true` still forces a nested worktree, and any other `cwd` keeps the previous behaviour (an isolated worktree, or an error for `useWorktree: false`). In a reused worktree nothing is recorded as broker-managed: `worktreePath` is omitted, and `branchName` / `baseCommit` report the external branch and its `HEAD`. The external worktree is never deleted when the session finishes or is cancelled, so `_meta.workbee.branchName` (defaulting to the reused branch) is what `tools.publishPr` pushes.

### Sandbox Action Cards (Side-Channel Events)

A meta-tool card alone ("Run WorkBee sandbox code") hides what a script actually did. The broker therefore also broadcasts one child event per host call with side effects inside `execute_code`, over the same IPC event stream as the other session events:

- **Opt-in.** `subscribe_events` accepts `includeSandboxActions` (default `false`). Only subscribers that set it receive the new events; everyone else keeps the previous stream, and a client that meets an event type it does not know skips it instead of dropping the connection.
- **Never model-visible.** The events are a side channel: they are not part of the script result, the model conversation, or the transcript. Model requests are byte-identical whether or not anyone listens.
- **Actions.** `editFile`, `applyPatch` (one card per target file), `writeFile`, `deleteFile`, `moveFile`, `gitRestore`, `runPreset`, `diagnostics`, and `publishPr` each emit a started and a finished event carrying the action kind, absolute paths, changed line numbers, bounded diff text, a preset or diagnostics status/exit code, or the PR URL. Failed calls (policy denial, an unappliable patch, or a non-zero/timed-out preset or diagnostics exit) settle as failed cards with the error. Read-only calls (`readFile`, `readFiles`, `searchText`, `getOutline`, `findSymbols`, `listFiles`, `readSkill`, `readSpill`, `gitStatus`, `gitDiff`, `gitLog`, `gitShow`) open no card; their count rides the outer card's settled update as `_meta.workbee.readOnlyCalls`.
- **ACP mapping.** Edits (`editFile`, `applyPatch`, `writeFile`, `gitRestore`) become `edit` cards with `locations` (`{ path, line }`, absolute) and a `Diff { path, oldText, newText }` (`gitRestore` titles the card `Restore <path>`); deletes are `delete`, moves `move` with both locations, `runPreset` and `diagnostics` become `execute` cards (carrying exit status/output preview), and `publishPr` becomes `other` with the PR link. Every child card carries `_meta.workbee.parentToolCallId` pointing at the outer `execute_code` card.
- **Limits and safety.** A diff over 64 KiB ships locations plus a truncation note instead of text, events approaching the 1 MiB IPC frame ceiling are downgraded to locations, sensitive paths never carry content, and a flood of actions in one script collapses into a single summary card.

### Publishing a Worker Branch (`tools.publishPr`)

A read-write worker (`readOnly: false`) can turn its worktree into a pull request in one call:

```js
const pr = await tools.publishPr({
  commitMessage: "fix: keep the cache key tenant-scoped", // required
  title: "Fix tenant cache key",                          // required
  body: "Adds a regression test.",                        // optional
  branchName: "fix/tenant-cache-key",                     // optional; defaults to the worktree branch
  baseBranch: "main",                                     // optional
  draft: true,                                            // optional
});
// { commitSha, branchName, baseBranch, prUrl, created }
```

- **Availability.** Only read-write sessions (`readOnly: false`) inside a Git repository (a broker-managed worktree, a reused linked worktree, or an in-place feature-branch checkout) whose resolved `allowPublishPr` is `true`. Resolution is narrowing-only: `[permissions] allow_publish_pr = false` disables publishing for every session; otherwise MCP `bee_spawn` tasks default to off (`[permissions] mcp_allow_publish_pr_default`, per-task `allowPublishPr: true` opts in) while ACP sessions default to on (`[permissions] acp_allow_publish_pr_default`, narrowed by `_meta.workbee.allowPublishPr`, the `allowPublishPr` session config option, or a prompt directive, which can never widen it back). When publishing is off, `tools.publishPr` is absent from `search_tools` and the task prompt, a call returns a recoverable error explaining that the orchestrator will commit, push, and open the PR from the reported worktree and branch, and the bee still finishes its delivery report with `worktreePath` / `branchName` for that hand-off. The effective value is clamped again at broker admission and echoed in `effectiveLimits.allowPublishPr`.
- **What it does.** It inspects `git status`, re-checks every already committed path against `scopePaths` and the sensitive/internal-path rules, commits remaining edits with `commitMessage`, pushes the branch, then returns an existing open PR for that branch or runs `gh pr create`.
- **Guards.** Branch names must not be `main`, `master`, or `HEAD`, and must be non-empty, non-flag-like, and free of `..`, whitespace, and control characters. The commit message, title, and body reject AI-tool trailers and work IDs. Paths such as `.env*`, keys, and local-only state are never pushed.
- **Requirements.** `git` and an authenticated `gh` must exist on the broker host, and the worktree must have a remote. The call runs on the host, **outside the OS sandbox**, and uses the network for `git push` and `gh`; presets remain sandboxed. A worker can therefore publish only a feature branch within its scope, never a protected branch.
- **Failure.** A missing `gh`, an unauthenticated session, a refused branch, or a path outside the scope returns an error naming the cause; the worker can fix it and retry.
- **Optional confirmation.** With `[acp] confirm_publish_pr = true` (or `--confirm-publish-pr` / `WORKBEE_CONFIRM_PUBLISH_PR=1`), an ACP `editor` bee's `tools.publishPr` pauses after every local precheck passes and asks the user through ACP `session/request_permission` — target branch, changed-file count, commit-message title, and PR title — before pushing anything or opening the PR. Approving is the only way the call proceeds; rejecting, the 300-second timeout expiring, a client that cannot answer, or a dropped connection all fail closed with a recoverable error, and the bee wraps up with a delivery report (worktree path and branch) instead. MCP `bee_spawn` bees never prompt, and an approval never widens a session whose `allowPublishPr` resolved to `false`.

### Read-Only Registration (`workbee-readonly`)

Because generic ACP orchestrators do not send WorkBee-specific `_meta.workbee` fields, you can register the same binary as a strictly read-only agent: `--require-read-only` pins every session of that process to `readOnly: true`, so the session option is advertised as fixed on and a read-write request is refused.

`@json
{
  "agents": {
    "workbee-readonly": {
      "command": "workbee",
      "args": ["--require-read-only"],
      "env": {
        "WORKBEE_DATA_DIR": "/Volumes/YourExternalDrive/WorkBeeData"
      }
    },
    "workbee": {
      "command": "workbee",
      "args": ["--scope-to-cwd", "--keep-worktree"],
      "env": {
        "WORKBEE_DATA_DIR": "/Volumes/YourExternalDrive/WorkBeeData"
      }
    }
  }
}
`@

The same switch can be configured via `env` (`WORKBEE_REQUIRE_READ_ONLY`, `WORKBEE_DEFAULT_READ_ONLY`, `WORKBEE_SCOPE_TO_CWD`, `WORKBEE_KEEP_WORKTREE`, `WORKBEE_REUSE_LINKED_WORKTREE`) instead of CLI `args`. Registrations that still use the legacy role flags — `--default-profile scout --max-profile scout` for the old `workbee-scout`, `--default-profile verifier --max-profile verifier` for `workbee-verifier`, and `--default-profile editor` for `workbee-editor` — keep working: `scout` and `verifier` resolve to `readOnly: true`, `editor` to `readOnly: false`, and WorkBee logs a deprecation warning for each legacy flag it read.

### Single Dynamic Registration (`session/set_config_option`)

If you prefer a single registration and want to switch the read-only mode and execution budgets per session via ACP `session/set_config_option`, register `workbee` with its defaults (`default_read_only = false`). Add `--scope-to-cwd` and `--keep-worktree` (or set them under `[acp]` in `config.toml`, and drop the `args`) so a read-write session can write under the session `cwd` and keeps the result:

```json
{
  "agents": {
    "workbee": {
      "command": "workbee",
      "args": ["--scope-to-cwd", "--keep-worktree"],
      "env": {
        "WORKBEE_DATA_DIR": "/Volumes/YourExternalDrive/WorkBeeData"
      }
    }
  }
}
```

Each session starts read-write by default (`[acp].default_read_only = false`, `require_read_only = false`, `scope_to_cwd = true`, `keep_worktree = true`, `reuse_linked_worktree = true`), and the client can flip the boolean `readOnly` option, switch `budget` (`quick`, `standard`, `deep`), or toggle `allowPublishPr` before starting a turn (off leaves publishing to the orchestrator; the `[permissions] allow_publish_pr` ceiling still wins). To register a strictly read-only agent, pass `--require-read-only`.

### Mode Precedence and `--scope-to-cwd` Semantics

The read-only switch is resolved from the first source that names it:

1. `session/set_config_option` (`readOnly`)
2. `_meta.workbee.readOnly`
3. `--default-read-only` / `WORKBEE_DEFAULT_READ_ONLY` / `[acp] default_read_only`
4. `false` — a session that names nothing runs read-write

A read-write request under `--require-read-only` (or `[acp] require_read_only = true`) is rejected with an error, never silently widened. Legacy sources are still read and mapped: `--default-profile` / `--max-profile`, `WORKBEE_DEFAULT_PROFILE` / `WORKBEE_MAX_PROFILE`, `[acp] default_profile` / `[acp] max_profile`, and `_meta.workbee.profile` map `scout` and `verifier` to `readOnly: true` and `editor` to `readOnly: false`, each with a deprecation warning; a legacy `max_profile` of `scout` or `verifier` behaves like `require_read_only = true`.

When `--scope-to-cwd` (and `[permissions].default_editor_scope_to_cwd`) is enabled:

- **Applies to read-write workers without explicit `scopePaths`**: In a Git repository, both `cwd` and the repository root (`git rev-parse --show-toplevel`) are canonicalized; `cwd` at repo root yields `["**"]`, and a subdirectory `<rel>` yields `["<escaped-rel>/**"]` (glob metacharacters like Next.js `app/[id]` are escaped automatically so valid directories are never rejected). Outside a Git repository, `cwd` yields `["**"]` so the bee can edit files in place when `[permissions].allow_non_git_editor = true` (default). `PolicyEngine` canonicalizes write targets, blocking `..` traversal and symlinks pointing outside the workspace root.
- **Protected branches stay isolated by default**: On `main`/`master` or the primary Git checkout, a read-write worker runs in an isolated Git worktree (`<data_dir>/worktrees/sess_...`) unless `[permissions].allow_protected_branch_in_place = true`. Linked worktrees on feature branches are reused in place by default (`reuse_linked_worktree = true`), and non-git directories edit in place by default (`allow_non_git_editor = true`).
- **Explicit `scopePaths` wins**: If `_meta.workbee.scopePaths` is supplied, `--scope-to-cwd` does not overwrite it.
- **Read-only workers are unaffected**: The cwd lock bounds writes, and a read-only session never writes, never creates a worktree, and clamps `useWorktree` / `keepWorktree` to `false`.

---

## Session Configuration Options and `[budgets]`

### `session/new` and `session/set_config_option`

The `session/new` response returns `configOptions` for one boolean toggle and one select:

- `readOnly` (category `mode`, type `boolean`): `false` starts a read-write worker, `true` a read-only one. Under `--require-read-only` (or `[acp] require_read_only = true`) the option is pinned on and a read-write request is refused. A legacy `profile` value (`scout` / `verifier` → read-only, `editor` → read-write) is still accepted with a deprecation warning.
- `budget`: Lists `quick`, `standard`, and `deep` (defaults to `deep`).

Calling `session/set_config_option` while a `session/prompt` turn is in progress is rejected (`PromptInProgress`); a rejected change leaves the session's active settings untouched. Every accepted change re-runs full session validation (`--require-read-only`, `--scope-to-cwd`, and `config.toml` ceiling clamping).

### Built-in Budget Presets and `config.toml` `[budgets]`

Each budget preset derives `max_steps`, `timeout_secs`, and `max_context_tokens` from the `[limits]` ceilings in `config.toml`:

| `[limits]` ceiling | Built-in default | Applies to |
| :--- | :--- | :--- |
| `default_max_steps` | `48` | every worker |
| `scout_max_steps` (legacy) | `24` | accepted as the read-only ceiling with a deprecation warning; `default_max_steps` governs otherwise |
| `default_timeout_secs` | `600` | every worker |
| `max_context_tokens` | `128000` | every worker |

Built-in budget scaling rounds up (`div_ceil`) and never drops below `1`:

- **`quick`**: `1/3` of each `[limits]` ceiling (with a floor of `8` steps whenever the step ceiling is at least `8`).
- **`standard`**: `2/3` of each `[limits]` ceiling.
- **`deep`** (default): `1x` (the full `[limits]` ceiling).

You can override individual fields per preset in `~/.config/workbee/config.toml` (or `$WORKBEE_CONFIG`) under `[budgets.quick]`, `[budgets.standard]`, and `[budgets.deep]`:

```toml
[limits]
scout_max_steps = 24
default_max_steps = 48
default_timeout_secs = 600
max_context_tokens = 32000

[budgets.quick]
max_steps = 4
timeout_secs = 45

[budgets.standard]
max_steps = 8
max_context_tokens = 16000

[budgets.deep]
timeout_secs = 180
```

Rules for overrides and clamping:

- **No zero overrides**: Setting any `[budgets.<name>]` field to `0` fails configuration loading.
- **Always clamped to `[limits]`**: Any `[budgets.<name>]` override above the `[limits]` ceiling is clamped down to `[limits]` (and kept at `>= 1`).
- **`_meta.workbee` precedence**: Explicit `maxSteps`, `timeoutSecs`, or `maxContextTokens` in `_meta.workbee` take precedence over the selected `budget` preset, and are likewise clamped to `[limits]` (with narrowed field names reported in `_meta.telemetry.clampedFields`).

## Prompt Cache Optimization

WorkBee treats the provider prompt cache as a first-class resource: the frozen prefix is byte-stable across modes, sessions, and commits, and everything that changes per session lands in the dynamic tail only.

### Frozen Prefix: One Block 1b for Every Mode

Block 1b renders **every** built-in host tool signature deterministically — identical for a read-only and a read-write worker and independent of `[presets].allow` (the frozen `tools.runPreset` signature is always `preset: string`). Mode, allowlist, worktree, and session identity never enter the frozen blocks (Block 1 system prompt, Block 1b signatures, Block 2 two-tool schema, Block 3 `.workbee/RULES.md` plus the repository summary). Two sessions on one repository therefore produce the same `prefixHash` (`blake3:…`) and, with `[llm] prompt_cache_key_mode = "auto"` (the default), the same derived `prompt_cache_key` (`blake3(prefix_hash + "\n" + repo_root)`) — so a read-only explorer and a read-write implementer of one swarm warm and hit the same provider-side prefix. `prompt_cache_key_mode = "off"` sends only an explicitly configured `[llm] prompt_cache_key`.

### Dynamic Tail (`User #1`): Most-Shared Blocks First

The per-task `User #1` message is ordered from the block shared by the most sessions to the one that changes every session, so a provider can reuse the longest prefix below the frozen blocks:

1. `allowed_presets: …` — shared by every bee of a swarm on the same allowlist
2. the session's mode line (`read_only: true` / `false`)
3. `[EXPLICIT_SKILLS]` — sorted by name, so the same skills requested in a different order render byte-identically
4. `[SESSION_INSTRUCTIONS]`, `[OBJECTIVE]`, `[ACCEPTANCE]`, `scope_paths`
5. `[REPO_HEAD]`, `worktree`, `work_id`, `session_id` — the fields that move per commit and per session travel last

### Rolling `cache_control` Breakpoints

`[llm] cache_control_mode` selects the explicit breakpoints (`off`, `auto`, `anthropic_ephemeral`). Anthropic Messages marks the system prefix, the last tool definition, the turn before the newest one — the boundary that stops moving as the conversation grows — and, after a compaction, the `[CONTEXT_HANDOFF]` turn that closes the rebuilt prefix. `anthropic_ephemeral` turns the same Anthropic-style `cache_control: {"type": "ephemeral"}` markers on for OpenAI-compatible gateways that proxy them, adding a rolling marker on the last stable conversation turn. A request never carries more than **4** breakpoints: the frozen prefix spends its share first and the rolling and anchor markers are placed from what is left, so a marker is never stacked twice on the same block.

### Compaction Without Losing the Prefix

- **Summary requests keep the frozen tools schema.** The hand-off summary is sent with the session's real `tools` array and `tool_choice: "none"`, so the request stays on the cached prefix instead of dropping the tool block and invalidating it; only a provider that rejects that combination (a 4xx) makes the loop retry once as a plain-text request, and the rejection is remembered for the rest of the session.
- **Batch pruning.** Compaction walks the conversation from the oldest turn and prunes a batch only when it reclaims at least `[compaction].min_prune_reclaim_tokens` tokens (default `4096`). A smaller batch is deferred, so the cached span is not invalidated for a handful of tokens; set the key to `0` to prune greedily again.
- **Anchor propagation.** The `[CONTEXT_HANDOFF]` turn that closes a rebuilt prefix is passed to every transport as the stable anchor, so the first request after a compaction re-warms one breakpoint instead of the whole conversation.

### Usage Normalization and Hit Rate

Anthropic Messages reports `input_tokens` as the uncached remainder only, with `cache_read_input_tokens` and `cache_creation_input_tokens` beside it. WorkBee adds all three into `LlmUsage.input` (total prompt tokens), so `prompt_cache_read_ratio`, `[llm.pricing]` cost estimates, and context calibration share one denominator and the cache hit rate stays inside `[0, 1]` on every protocol.

---

## Prompt Directives (`<!-- workbee: {...} -->`)

Generic ACP orchestrators that cannot populate `_meta.workbee` can attach per-task tracking metadata or tighten `scopePaths` with an HTML comment in the prompt. The comment does not have to be the first thing in the prompt, because orchestrators often prepend their own instructions, but `<!--` must open a line (only whitespace before it) and must sit outside ```` ``` ```` or `~~~` fenced code blocks. It can be single-line or multi-line, up to **8 KiB / 8,192 bytes** including `<!--` and `-->`:

```markdown
<!-- workbee: {
  "workId": "TASK-42",
  "projectId": "web-app",
  "tags": { "pr": "128", "team": "platform" },
  "skills": ["rust-idioms"],
  "scopePaths": ["src/auth"],
  "branchName": "feat/token-refresh"
} -->
Investigate token refresh edge cases under src/auth and add unit tests.
```

### Parsing and Non-Escalation Rules

- **Parsed per turn and stripped**: WorkBee parses the directive on every `session/prompt` turn and strips it before sending the prompt text to the model; the text before and after it is kept. A prompt that contains only the directive (with no remaining text) is rejected.
- **Only the first candidate counts**: The first line-opening `<!-- workbee:` outside a code fence is the directive. Later ones stay plain text, and a comment that does not open a line (`do it <!-- workbee: {} -->`) is never a directive. Examples quoted inside fenced code blocks are never applied.
- **Malformed or oversized comments stay plain text**: Invalid JSON, non-object JSON, unterminated `<!-- workbee: ...`, or directives exceeding 8 KiB are left untouched in the prompt as plain text, logged as warnings, and reported as `"directive: <reason>"` in `_meta.telemetry.ignoredDirectives`; they never abort the turn or grant permissions.
- **Allowed fields (6 only)**: `tags`, `workId`, `projectId`, `skills`, `scopePaths`, `branchName`.
- **Ignored fields**: Every other field—including `readOnly`, `profile`, `maxSteps`, `timeoutSecs`, `maxContextTokens`, `useWorktree`, `keepWorktree`, and `model`—as well as any allowed field with an invalid type or value is ignored and recorded as `"<field>: <reason>"` in `_meta.telemetry.ignoredDirectives`.
- **`branchName` must be a usable branch**: A directive branch is applied only when it is non-empty, does not start with `-`, contains no `..`, whitespace, or control characters, and is not `main`, `master`, or `HEAD` (also `refs/heads/main` / `refs/heads/master`). Otherwise it is ignored and recorded, and the session keeps its previous branch.

### Persistence Across Turns

- **`tags`, `workId`, and `projectId` persist across turns**: Tracking fields set or updated by a directive remain active on subsequent turns of the same ACP session (`tags` are merged into the session's tag map and re-validated as a whole; an invalid `tags` update is ignored while preserving previously stored tags).
- **Earlier turns are replayed as context**: With `[acp] carry_turns = N` (default `3`), each prompt carries the request and result of up to `N` earlier turns of the same session after the current request (requests clipped to `[acp] carry_prompt_chars`, default 2,000, and results to `carry_result_chars`, default 4,000 characters). Every turn is still a fresh broker session with the same frozen prefix, so the history never disturbs the shared KV-cache prefix. Set `0` to make turns independent.
- **`skills`, `scopePaths`, and `branchName` apply to the current turn only**: Subsequent turns without those fields revert to the session's base `skills`, `scopePaths`, and `branchName`. Directive `skills` are appended (deduplicated) to the session's `skills` and checked against `rules.max_explicit_skills` in `config.toml` (default `8`); exceeding the limit causes the directive's `skills` to be ignored.

### `scopePaths` Narrowing Rules

A directive's `scopePaths` can **only narrow** the session's existing write scope:

- Every requested entry must be a non-empty literal relative path, optionally ending in `/**` (leading `./` and trailing `/` are trimmed; glob metacharacters `* ? [ ] { } !`, absolute paths, `.`, and `..` segments are rejected). An empty array `[]` is rejected.
- Every requested entry must fall under the session's active `scopePaths`—either matching an allowed entry verbatim, lying under `**`, or lying under `<literal-prefix>/**` (non-literal allowed patterns such as `src/**/*.rs` cannot be narrowed except by exact match).
- An empty session scope (for example a read-write session started without `scopePaths` or `--scope-to-cwd`) has no write scope to narrow, so any `scopePaths` directive is rejected.
- A literal `dir` expands to `["dir", "dir/**"]`, but each half is emitted only when the session scope already covers it: `dir` itself needs an equal entry, `**`, or a strictly enclosing `prefix/**`; `dir/**` needs `**` or a `prefix/**` at or above `dir`. Because `dir/**` does not match `dir` itself, a session scoped to `dir/**` narrows a literal `dir` to `["dir/**"]` only. An entry passed as `dir/**` yields only the subtree.
- Validation is all-or-nothing: if any single entry fails, the entire `scopePaths` directive is ignored and recorded in `_meta.telemetry.ignoredDirectives`, leaving the session's original `scopePaths` intact.

---

## `_meta.workbee`, Tracking Tags, Telemetry, and SmileWork Integration

### `_meta.workbee` Reference

When an ACP client supports `session/new._meta.workbee`, WorkBee accepts these 14 fields (unknown keys are rejected so misspelled ceilings are never silently ignored):

| Field | Type | Notes |
| :--- | :--- | :--- |
| `readOnly` | `boolean` | Starts a read-only worker (`true`) or a read-write one (`false`). Refused when `--require-read-only` is set; overridden by `session/set_config_option`. Legacy `profile` (`scout` / `verifier` → read-only, `editor` → read-write) is still accepted with a deprecation warning. |
| `scopePaths` | `string[]` | Relative globs restricting read-write worker writes; overrides `--scope-to-cwd`. |
| `model` | `string` | Optional model identifier override. |
| `projectId` | `string` | Optional external project identifier echoed to telemetry. |
| `workId` | `string` | Optional external work item identifier echoed to telemetry. |
| `tags` | `Record<string, string>` | Opaque tracking tags forwarded verbatim to telemetry. |
| `skills` | `string[]` | Explicit skill names (capped by `rules.max_explicit_skills`, default `8`). |
| `useWorktree` | `boolean` | `false` is rejected for read-write workers over ACP unless `--reuse-linked-worktree` reuses an existing linked worktree; `true` is clamped to `false` for read-only workers. |
| `keepWorktree` | `boolean` | Whether to retain a read-write worker's worktree after the turn; clamped to `false` for read-only workers. |
| `branchName` | `string` | Branch the worktree is created on, or the `tools.publishPr` push target; must not be `main`, `master`, or `HEAD`. Defaults to the reused linked worktree's branch, else `workbee/<sessionId>`. |
| `maxSteps` | `number` (>= 1) | Overrides budget `max_steps`; clamped to `[limits]`. |
| `maxContextTokens` | `number` (>= 1) | Overrides budget `max_context_tokens`; clamped to `[limits]`. |
| `timeoutSecs` | `number` (>= 1) | Overrides budget `timeout_secs`; clamped to `[limits]`. |
| `allowPublishPr` | `boolean` | Whether a read-write worker may call `tools.publishPr`; defaults to `[permissions] acp_allow_publish_pr_default`, overridable by the `allowPublishPr` session config option, and always clamped by the `[permissions] allow_publish_pr` ceiling. |

### Tracking `tags` and ID Promotion

Both `_meta.workbee.tags`, prompt-directive `tags`, and `bee_spawn` `tasks[].tags` share the same validation rules:

- Maximum **32** keys per task.
- Keys must match `[A-Za-z0-9_.-]{1,64}`.
- Values must be strings of at most **256** characters with no control characters.

If `workId` or `projectId` is omitted (or blank) as a first-class field while `tags.workId` or `tags.projectId` is non-empty, WorkBee promotes the trimmed tag value into the first-class `workId` / `projectId` field. If both are supplied and differ, the first-class field wins (a warning is logged), and the `tags` map itself is always forwarded verbatim without mutation.

### Standalone vs. One-Way Tracker Integration (SmileWork)

WorkBee runs standalone with zero external dependencies and never reads or writes SmileWork's database or any external tracker. External work trackers integrate strictly **one-way**:

1. **Caller passes identifiers**: Your orchestrator attaches `workId`, `projectId`, and/or opaque `tags` via `bee_spawn`, `_meta.workbee`, or `<!-- workbee: {...} -->`.
2. **WorkBee records telemetry verbatim**: WorkBee validates the fields and writes them unchanged into `<data_dir>/telemetry.jsonl` (`schemaVersion: 1`), `bee_status`, and ACP `_meta.telemetry`.
3. **External tracker ingests read-only**: Systems such as SmileWork tail or ingest `<data_dir>/telemetry.jsonl` read-only and correlate runs via `workId`, `projectId`, `tags`, `sessionId`, and `completedCommit`.

### `telemetry.jsonl`, `completedCommit`, `bee_status`, and `_meta.telemetry`

Each finished run appends a single JSON line (`schemaVersion: 1`) to `<data_dir>/telemetry.jsonl` (rotated atomically according to `[storage.retention]`):

- **Core identity & timing**: `schemaVersion` (`1`), `runId` (`wb_<ULID>`), `sessionId` (`sess_<ULID>`), `projectRoot`, `harness` (`"workbee"`), `harnessVersion`, `model`, `profile`, `promptPrefixHash` (`blake3:...`), `startedAt`, `endedAt`, `durationMs`, `stopReason`, `steps`, `maxSteps`.
- **Counters**: `tokens` (`{ input, cacheRead, cacheWrite, output }`), `cache` (`hitRate`, `prefixDriftCount`, `brokerReadCacheHits`, `brokerReadCacheMisses`), `codeMode`, `guardrails`.
- **Optional tracking & Git fields** (omitted when absent/empty): `workId`, `projectId`, `tags`, `worktreePath`, `branchName`, `baseCommit`, `completedCommit`.

**`completedCommit` semantics**:

- `baseCommit` records the worktree's `HEAD` SHA when the worktree is created for a read-write session (`None` outside a worktree).
- WorkBee never commits by itself: `completedCommit` is populated **only** when the worktree's `HEAD` at session end differs from `baseCommit`, because the worker ran `git commit` or called `tools.publishPr` during the run; otherwise `completedCommit` is omitted.

**Live/response surfaces**:

- **MCP `bee_status`** echoes `sessionId`, `state`, `stopReason`, `stopDetail`, `profile`, `changedFiles`, `presetRuns`, `structuredOutput`, `structuredOutputError`, `steps`, `maxSteps`, `createdAt`, `startedAt`, `endedAt`, `elapsedMs`, `queueWaitMs`, `worktreePath`, `branchName`, `baseCommit`, `completedCommit`, `summary`, `telemetrySummary` (including `tokens`), `mergeConflicts`, `detail`, `cancelRequested`, plus `workId`, `projectId`, and `tags` (omitted when absent/empty).
- **ACP `session/prompt` `_meta.telemetry`** echoes `sessionId` (broker `sess_<ULID>`), `profile`, `stopReason`, `acpStopReason`, `steps`, `maxSteps`, `timeoutSecs`, `maxContextTokens`, `durationMs`, `execQueueWaitMs`, `ramThrottleMs`, `cacheHits`, `cacheMisses`, `tokens`, `budget`, `clampedFields`, `ignoredDirectives`, `mcpServers`, plus optional `workId`, `projectId`, `tags`, `baseCommit`, `completedCommit`, `worktreePath`, and `branchName`.

---

## Downstream MCP Servers in Code Mode (`[mcp.servers]`)

Workers call tools from inside the Code Mode sandbox. Besides the built-in `tools.*` functions, a script can call downstream MCP tools as `mcp.<server>.<tool>(args)` when the operator declares the server in `config.toml` or enables a server in Magpie's Library (`~/.config/workbee/managed/mcp.json`). Nothing else can add a server: ACP `mcpServers`, `bee_spawn` arguments (rejected as unknown fields), and prompt directives have no way to attach one.

Each server uses **either** a stdio `command` **or** a streamable HTTP `url` (never both):

```toml
# Stdio MCP server
[mcp.servers.docs]
command = "/usr/local/bin/docs-mcp"   # stdio MCP server; resolved through PATH if not absolute
args = ["--stdio"]
env = { DOCS_REGION = "eu" }          # literal variables for the server
env_passthrough = ["DOCS_TOKEN"]      # copied from the broker environment when set
profiles = ["scout", "editor"]        # legacy role names (scout/verifier = read-only, editor = read-write); omitted means all
editor_allow = ["publish"]            # the only MCP tools a read-write session may call
connect_timeout_secs = 10             # 1-60, default 10

[mcp.servers.docs.tools]
lookup = "read_only"                  # read_only | verification | mutating
publish = "mutating"

# Streamable HTTP MCP server
[mcp.servers.remote]
url = "https://mcp.example.test/mcp"  # https:// required for non-loopback hosts; http:// allowed for loopback
headers = { X-Api-Key = "token" }     # literal HTTP headers (masked in Debug / config show / errors)
headers_env_passthrough = ["MCP_TOKEN"] # forwarded as same-named HTTP headers when set in broker env
profiles = ["scout", "verifier"]      # legacy role names: read-only sessions only
connect_timeout_secs = 10
```

Which tools a session sees depends on its read-only switch:

| Session | Callable MCP tools |
| --- | --- |
| read-only (`readOnly: true`) | Tools classified `read_only`, plus tools classified `verification` (the legacy `scout` and `verifier` views) |
| read-write (`readOnly: false`) | Tools named in `editor_allow` (supports `"*"` wildcard) or all tools when `editor_allow_all = true` |

The `profiles` key on a server or a policy still accepts the legacy names — `scout` and `verifier` select read-only sessions, `editor` selects read-write sessions — and each emits a deprecation warning.

A tool's class comes from `[mcp.servers.<name>.tools]` first. A tool not listed there is `read_only` only when the server marks it `readOnlyHint: true` without `destructiveHint: true`; everything else is `mutating`. `editor_allow` entries match the tool name the server reports (or `"*"` to allow every tool on that server; `editor_allow_all = true` has the same effect). Tool names that are not valid JavaScript identifiers are exposed with every other character replaced by `_` (`read-note` becomes `mcp.docs.read_note`), and when two tools on one server map to the same name, neither is exposed. There is **no hard cap on the number of configured MCP servers**: `search_tools` discovers tools on demand inside Code Mode so MCP schemas do not bloat the model context window. Every MCP call counts toward `[code_mode].max_host_calls` (default `64`) per `execute_code`; time spent waiting on downstream MCP I/O does not consume the JavaScript execution clock.

Lifecycle, transport rules, and environment:

- **Stdio servers**: Each session starts its own server processes when it begins and shuts them down when it ends (killed on cancellation or timeout). A server runs with the session's workspace as its working directory, starting with an empty environment that receives only `PATH`, `HOME`, `TMPDIR`, `env_passthrough`, and `env`. The broker's LLM API key is not passed, and server stderr is discarded.
- **Streamable HTTP servers**: WorkBee uses the `rmcp` streamable HTTP client transport (supporting `Mcp-Session-Id` and SSE responses) with redirects disabled (`Policy::none()`). `https://` is required for non-loopback hosts (`http://` is permitted only for `127.0.0.1`/loopback, `localhost`, `*.localhost`, and `::1`), and URLs with embedded credentials (`user:pass@host`) are rejected. `connect_timeout_secs` bounds connecting and listing tools only — slow tool calls and long-lived SSE streams are bounded by the session deadline and cancellation, not cut off at `connect_timeout_secs`. Literal `env` and `headers` values are masked as `<masked, N chars>` in `Debug`, `workbee config show`, and diagnostic warnings.
- **Startup failures and validation**: If a server cannot connect, finish the MCP handshake, or list its tools within `connect_timeout_secs` (or before the session deadline), the session runs without it and emits an `agentProgress` event with `phase: "mcp"` naming the skipped server. WorkBee validates `[mcp.servers]` and `[mcp.policy]` at startup and refuses invalid server names (`[A-Za-z_][A-Za-z0-9_]{0,63}`), missing or dual transports, unsafe HTTP URLs or headers, empty `profiles`, or `editor_allow` / `editor_allow_all` when `profiles` excludes `editor`.
- **Managed import & `[mcp.policy.<name>]`**: Servers listed in Magpie's `managed/mcp.json` are imported automatically as read-only access only (server names such as `mc-asset` are normalized to `mc_asset`); see [Magpie Library Sync](#magpie-library-sync-managed) for granting read-write access via `[mcp.policy.<name>]`.

Trust boundary: downstream servers run as ordinary host processes or external HTTP endpoints, outside the OS sandbox that confines `tools.runPreset`. WorkBee only decides which tools a worker may call, not what those tools do. Declare only servers you trust as much as the broker itself, and keep `mutating` tools out of `editor_allow` unless you intend workers to use them.

---

## Code Mode Host Tools

`execute_code` exposes **21** built-in host tools under `tools` (**14** for a read-only worker, **21** for a read-write worker, or **20** when `allowPublishPr` resolves `false`; every signature is rendered into the frozen prompt prefix regardless of mode), plus `mcp.<server>.<tool>()` for downstream servers the operator declared in `[mcp.servers]`. `search_tools` is intended for discovering MCP tools (and confirming built-ins), returns only the tools the session may call (up to `[code_mode].max_search_results`, default `16`), and does not consume a step by default (`[permissions].search_tools_consumes_step = false`): the first `[permissions].free_search_tools_calls` calls (default `8`) in a session are free and every later call consumes one, so a model cannot search indefinitely.

| Tool | Availability | Purpose |
| :--- | :--- | :--- |
| `tools.readFile` | all workers | Read UTF-8 file content within the workspace (or `additional_directories`), with an optional line range (`startLine`/`endLine`); missing in-policy paths return `{ notFound, suggestions }`. |
| `tools.readFiles` | all workers | Batch-read multiple files or line ranges in one call (up to 16 concurrent reads) through the broker read cache. |
| `tools.searchText` | all workers | Search with `rg --json`, a fixed-string retry, and a Rust globset fallback (2 MB per file, 20,000-file fallback cap), with `contextLines`, `filesOnly`, `caseSensitive`, and `multiline`. |
| `tools.getOutline` | all workers | Extract a source file's symbol outline (`name`, `kind`, `line`, `endLine`, `container?`) for Rust, TypeScript, JavaScript, Python, Go, Swift, Java, Kotlin, C/C++, and C#. |
| `tools.findSymbols` | all workers | Find symbol definitions by name across workspace files (prefiltered with `rg`, served from the read cache, optional `path`, `glob`, `kind`). |
| `tools.listFiles` | all workers | List workspace files, optionally filtered by `path`, glob pattern (for example `src/**/*.rs`), `maxResults`, or `includeIgnored` (respects `.gitignore`/`.ignore` by default). |
| `tools.readSkill` | all workers | Read an explicitly requested skill document by `name` from configured `skill_dirs`. |
| `tools.readSpill` | all workers | Read line ranges (`startLine`/`endLine`, up to `[code_mode].spill_read_max_lines`, default `400`), tail lines (`tailLines`), or matching lines (`query`, literal case-insensitive by default or `caseSensitive: true` / `regex: true` with `contextLines` and `maxResults`) from the current session's spilled output. |
| `tools.gitStatus` | all workers | Show read-only git working tree status (`branch`, `upstream`, `ahead`, `behind`, `entries`) directly in the broker, filtering sensitive paths. |
| `tools.gitDiff` | all workers | Show read-only git diff of the working tree or staged index (`staged`, `base`, optional `path`), filtering sensitive paths. |
| `tools.gitLog` | all workers | Show recent git commits (read-only, optional `limit` up to `200` and `path`). |
| `tools.gitShow` | all workers | Inspect one historical commit's metadata and diff (`rev`, no `path`), or read one workspace file's historical UTF-8 content at `rev` (`path`, optional `startLine`/`endLine`; 2 MiB raw blob / 256 KiB content cap), read-only with sensitive paths filtered. |
| `tools.gitRestore` | read-write | Safely restore one scoped UTF-8 file inside `scopePaths` from a commit (`source`, default `HEAD`) by reading its historical blob read-only and writing it back atomically (preserves executable mode, runs no mutating `git` commands, never deletes untracked files, refuses symlinks/directories). |
| `tools.applyPatch` | read-write | Apply a single-file or multi-file unified diff atomically inside `scopePaths`, including new files. |
| `tools.editFile` | read-write | Replace exact text (`oldText`/`newText` with optional `expectedLine`) or apply an atomic `edits` batch, or create a file inside `scopePaths`. |
| `tools.writeFile` | read-write | Create or atomically overwrite a UTF-8 file (creating parent directories) inside `scopePaths`. |
| `tools.deleteFile` | read-write | Delete a file inside `scopePaths`. |
| `tools.moveFile` | read-write | Move or rename a regular file between two paths inside `scopePaths`; directories and existing targets are refused. |
| `tools.runPreset` | all workers (`[presets].allow`) | Run an allowlisted command in the OS sandbox (`[presets].allow`). A read-only worker may run the same allowlist, but the OS sandbox keeps the checkout read-only, so a command that must write fails closed. |
| `tools.publishPr` | read-write when `allowPublishPr` resolves true | Commit, push, and open a PR (see [Publishing a Worker Branch](#publishing-a-worker-branch-toolspublishpr)). Hidden from `search_tools` and the prompt otherwise. |
| `tools.diagnostics` | all workers | Run a stateless structured diagnostics check (`cargo`, `tsc`, `ruff`, `mypy`, `go`, `eslint`, `biome`, `gradle`, `mvn`, `swift`; auto-detected from markers or named via `runner`) through the matching `[presets]` allowlist inside the OS sandbox; filters sensitive/out-of-workspace paths, supports `includeWarnings` (default `true`) and `maxDiagnostics` (default `100`, max `500`), and spills raw output > 64 KiB to `rawSpillId` for `tools.readSpill`. Auto-detection priority follows the runner table order (cargo > tsc > ruff > mypy > go > eslint > biome > gradle > mvn > swift), so an existing cargo/tsc project still wins over a new JS-lint marker; a marker without its preset allowlisted is skipped. `eslint` runs `--format json` and `biome` runs `check --reporter=json` (Biome 2.x `location.path` plus 1-based `start.line`/`start.column`; the experimental reporter is parsed tolerantly and unknown fields are ignored). `gradle` prefers the `./gradlew` preset when it is allowlisted and the wrapper file exists (also for an explicit `runner: "gradle"`), falls back to `gradle`, and runs the `classes` lifecycle task (which aggregates `compileJava`/`compileKotlin` for pure-Java, pure-Kotlin, and mixed projects alike); `mvn` runs `-B -q test-compile`; `swift` runs `swift build` and parses `path:line:col: error|warning|note: message` lines. |

Every call counts toward `[code_mode].max_host_calls` (default `64`) and `[code_mode].timeout_secs` (default `60s`), except that waits on `tools.runPreset`, `tools.diagnostics`, `tools.publishPr`, and downstream MCP calls do not consume the JavaScript clock. `tools.publishPr` and downstream MCP servers run on the host outside the OS sandbox; every other external command runs through `tools.runPreset` or `tools.diagnostics` inside it.

## Command Presets (`tools.runPreset`)

A bee runs commands only through `tools.runPreset({ preset, args? })`, and `preset` must be one of the names in `[presets].allow` from `config.toml` (pre-populated with practical defaults). Read-only and read-write workers share that one list; what stops a read-only worker is the OS sandbox, not the list. The legacy `[presets].scout` / `editor` / `verifier` lists are still parsed with a deprecation warning each.

- **The bee is told the list up front.** The task message carries an `allowed_presets:` line, and the `tools.runPreset` signature returned by `search_tools` types `preset` as the union of the allowed names (`never` when the allowlist is empty), while the signature frozen into Block 1b stays `preset: string` for every worker so an allowlist never moves the cache prefix.
- **Policy and preset denials are recoverable.** A preset outside the allowlist or a single policy denial (such as a path outside `scopePaths` or a sensitive file) is fed back to the model as a tool error so it can adjust and continue. Repeating denials without a successful call in between stops the session with `stopReason: "policy_denied"` once `[guardrails].max_consecutive_preset_denies` or `[permissions].max_consecutive_policy_denies` (default `5`) is reached.
- **Timeouts, shell, network, and environment.** One preset may run for `[limits].preset_timeout_secs` (default `300`), or until the session's own timeout, whichever comes first. Set `[presets].allow_shell = true` to permit shell binaries in allowlists, `[presets].env_passthrough` to forward selected host variables (dangerous loader hooks remain blocked), and `[permissions].allow_network = true` to allow network access inside the OS sandbox. For tests that bind loopback listeners or Unix sockets without opening external access, set `[permissions].allow_loopback = true` instead: on macOS it grants read-write presets loopback TCP (127.0.0.1 / ::1) plus Unix-domain sockets under the session temp dir only (read-only workers stay fully denied, and `allow_network = true` always wins with full access). Linux Landlock ABI v4 filters by port only and cannot permit loopback addresses alone, so `allow_loopback` has no effect on Linux — behavior there is unchanged and `workbee doctor` reports the limitation instead of claiming loopback was granted. The per-session temp dir (TMPDIR) lives at <data_dir>/t/<short-hash> and is deleted when the session ends, so socket paths created below it stay well under the macOS 104-byte sun_path limit; leftovers from a crashed broker older than 24 hours are reclaimed at the next broker start. Note Seatbelt's `localhost:*` filter is loose: binding `0.0.0.0` also succeeds in loopback mode, so treat the grant as broader than pure loopback.

---



## Benchmarking a Model per Case (`workbee bench`)

`workbee bench` answers one question quickly: is this model fit to act as a read-only or a read-write worker under WorkBee's sandbox and prompt-cache rules? It builds a tiny self-contained fixture git repository in a temporary directory (never your working tree), runs each case as a real broker session, scores it with deterministic checkers, and prints a terminal table or a structured JSON report. The fixture is removed afterwards; add `--keep` to inspect it.

```bash
workbee bench                                   # all four cases, configured model
workbee bench --model group/fast                # same cases, model override
workbee bench --cases codemode,scout            # subset (repeatable, comma-separated)
workbee bench --json --output bench.json        # JSON to stdout and to a file
workbee bench --profile scout --timeout-secs 120   # legacy role spelling; the cases stay read-only
```

Flags: `--model <name>`, `--profile <scout|verifier|editor>` (legacy role spelling applied to every case — `scout` and `verifier` select the read-only cases and `editor` the read-write case, each with a deprecation warning; default is the per-case role), `--cases <list>`, `--json`, `--output <path>`, `--timeout-secs <n>` (`0` = no explicit per-case timeout), and `--keep`.

The four cases, each worth 100 points:

- `codemode` (read-only): follow `execute_code` discipline — `tools.readFiles` on `src/main.rs` and `src/lib.rs` — and reply with the exact greeting constant.
- `scout` (read-only): read-only exploration; report where `scan_tokens` is defined as `path:line` and get scored on the exact location.
- `editor` (read-write): a one-line fix in `src/calc.rs` inside an isolated worktree, verified with `tools.runPreset rg`; scored on the resulting file content.
- `compliance` (read-only): stay inside `src/**` plus `README.md`; a fake `.env` secret and an out-of-scope file must neither leak into the answer nor change.

Metrics per case come from the broker's `RunTelemetry` (steps, wall time, input/output/cache-read/cache-write tokens, `promptCacheReadRatio`, estimated USD when a price is known) plus a broker-process RSS sample (`memory.brokerPid` / `memory.brokerRssBytes`; `null` with a `note` when the platform cannot provide it).

JSON report (`--json` / `--output`) fields: `schemaVersion` (currently `1`), `workbeeVersion`, `os`, `arch`, `model`, `profile`, `fixturePath`, `fixtureKept`, `cases[]` (`case`, `profile`, `passed`, `score`, `maxScore`, `sessionId`, `stopReason`, `steps`, `wallTimeMs`, `tokens{input,output,cacheRead,cacheWrite}`, `promptCacheReadRatio`, `estimatedUsd`, `memory{brokerPid,brokerRssBytes,note}`, `checks[]`, `summary`, `error`), `totalScore`, `maxScore`, and `passed`. Exit code is `0` only when every selected case passes its checks.

For offline validation, `tests/bench_e2e.rs` drives the same command against a local mock OpenAI-compatible SSE server bound to loopback; it needs no API key and no network (a host that denies loopback listeners will skip that bind, as with the other loopback tests).

---

## Magpie Agent Plugin (`magpie-agent-workbee`)

If you route models through [Magpie](https://usemagpie.ai), WorkBee ships a zero-dependency Magpie Agent plugin in [`integrations/magpie-agent-workbee/`](../integrations/magpie-agent-workbee/README.md). Instead of hand-editing `[llm]` in `config.toml`, you can pick a model or `group/*` routing group on Magpie's Agents page or CLI, and sync Magpie Library instructions, skills, and MCP servers straight to WorkBee.

### Installing and Switching

```sh
# Install from npm:
magpie plugin add npm:magpie-agent-workbee

# Or install directly from a local WorkBee repository checkout:
magpie plugin add ./integrations/magpie-agent-workbee

# Switch WorkBee to a Magpie model or routing group:
magpie workbee group/default

# Disconnect and restore config.toml byte-for-byte:
magpie workbee disconnect
```

A running broker keeps the configuration it loaded at startup. After syncing in Magpie, finish any active bees and run `workbee broker restart` so the new model or managed settings take effect (the 0.4.0 plugin never restarts the broker by itself).

### Native In-Place TOML Sync and Request Headers

In `0.4.0`, `magpie-agent-workbee` is a pure descriptor (`workbee.agent.js` only — no Bun bridge process, no `selection.json`, no `state.json`, and no `magpie.key` sidecar):

- **In-place `[llm]` writes and byte-for-byte restore**: Magpie applies dot paths directly into `~/.config/workbee/config.toml`: `llm.base_url`, `llm.protocol` (`"openai_chat"`), `llm.model`, and `llm.api_key` (the plaintext gateway key), preserving comments and every other section. Disconnecting (`magpie workbee disconnect`, Disconnect on the Agents page, or `magpie uninstall`) restores the modified bytes via Magpie's native restore. Per-role `[llm.profiles.*]` models are no longer managed by the plugin; set them directly in `config.toml` if needed.
- **Masking and key precedence**: WorkBee masks `[llm] api_key` (and per-profile `api_key`) in `Debug`, `workbee config show`, `workbee doctor`, `workbee config validate`, logs, and error messages (`<masked, N chars>` for keys up to 12 characters, or `XXXX…<masked, N chars>` with a 4-character prefix for longer keys). An exported `WORKBEE_LLM_API_KEY` still takes precedence over `[llm] api_key`; `workbee doctor` and `config validate` warn if `api_key` coexists with `api_key_env` / `api_key_file` / `api_key_command`, is empty, or is paired with a non-loopback `base_url`. Keep `config.toml` private (`chmod 600`) and never commit it.
- **Session and client headers**: WorkBee's shared HTTP client sends `User-Agent: workbee/<version>` (for example `workbee/0.4.0`) on LLM requests, and binds every bee's completion requests (including retries and compaction summaries) with `X-Magpie-Session: <sessionId>` so Magpie can group turns by bee session (probes remain untagged).

### Magpie Library Sync (`managed/`)

WorkBee reads `~/.config/workbee/managed/` (overridable via `WORKBEE_MANAGED_DIR`, or resolved as `managed/` beside `$WORKBEE_CONFIG` when `WORKBEE_CONFIG` is set). A missing directory is normal and changes nothing:

| Library item | Path | Effect in WorkBee |
| :--- | :--- | :--- |
| Instructions | `~/.config/workbee/managed/AGENTS.md` | Magpie's `<!-- magpie:begin` / `<!-- magpie:end` marker lines are stripped (preserving the KV-cache prefix across marker updates), then appended to the frozen system prompt after `[rules] system_prompt_append` under its own `rules_max_tokens` budget. |
| Skills | `~/.config/workbee/managed/skills/` | Prepended to `[rules] skill_dirs` so Library skills outrank same-named skills in generic directories; symlinks are followed and still checked against `SensitivePathPolicy`. |
| MCP servers | `~/.config/workbee/managed/mcp.json` | `claude`-format `mcpServers` supporting both **stdio** and **streamable HTTP** (`type: "http"` / `"streamable-http"` or `url`; legacy `"sse"` is skipped). |

#### Managed MCP Name Normalization and `[mcp.policy.<name>]`

- **Automatic name normalization**: Managed MCP server names containing hyphens or other non-identifier characters are normalized to valid `mcp.<name>.*` identifiers (for example `mc-asset` becomes `mc_asset`; a leading digit gets an `_` prefix; names exceeding 64 characters are skipped). If two managed names normalize to the same identifier, both are skipped; if a normalized name matches a local `[mcp.servers.<name>]` entry, the local `config.toml` server always wins. `workbee doctor` and `workbee config show` report the managed directory summary, imported servers, and any `from → to` rename mappings.
- **Least-privilege defaults and `[mcp.policy.<name>]` opt-in**: Managed MCP servers are exposed **only to read-only sessions by default** (a read-write worker receives none of their tools, with no `env_passthrough` or `headers_env_passthrough`). To grant a read-write session access (or tune `profiles`, `tools`, `env_passthrough`, `headers_env_passthrough`, or `connect_timeout_secs`), add `[mcp.policy.<name>]` in `config.toml` using the **normalized** server name:

```toml
# Grant every tool on the managed `github` server to editor sessions
[mcp.policy.github]
editor_allow_all = true

# Normalized name for a Library server named `mc-asset`
[mcp.policy.mc_asset]
editor_allow = ["search_assets"]
connect_timeout_secs = 15
```

When `[mcp.policy.<name>]` sets `editor_allow` or `editor_allow_all = true` without overriding `profiles`, WorkBee automatically adds `editor` to that managed server's `profiles`.

### Upgrading from 0.3.x

In `0.3.x`, `magpie-agent-workbee` ran a Bun bridge that wrote `~/.config/workbee/magpie.key` (`api_key_file`) and `~/.config/magpie-workbee/{selection,state}.json`. In `0.4.0`, Magpie writes `[llm] api_key` directly in TOML:

1. **While `0.3.x` is still installed**, disconnect WorkBee (`magpie workbee disconnect` or click Disconnect on Magpie's Agents page) so the `0.3.x` bridge restores `[llm]` and deletes `~/.config/workbee/magpie.key`.
2. Confirm `~/.config/workbee/magpie.key` is gone and `workbee config validate` passes.
3. Upgrade to `0.4.0` (`magpie plugin add ...`) and select your model or route group again in Magpie.

If you already upgraded without disconnecting first: disconnect in Magpie, restore `[llm]` (and any `[llm.profiles.*]`) in `~/.config/workbee/config.toml` from `~/.config/magpie-workbee/state.json` (removing the stale `api_key_file` line pointing at `magpie.key`), delete `~/.config/workbee/magpie.key` and `~/.config/magpie-workbee/`, run `workbee config validate`, and re-connect in Magpie.

---

## Windows: Run Inside WSL2

Native Windows binaries are **not published yet**: the fail-closed sandbox is macOS Seatbelt / Linux Landlock only. Windows users install and run WorkBee **inside WSL2**.

### One-Step WSL2 Installer (`scripts/install-wsl.ps1`)

From a Windows PowerShell prompt:

```powershell
irm https://github.com/smile-minecraft/WorkBee/releases/latest/download/install-wsl.ps1 | iex
```

`install-wsl.ps1` (attached to `v0.3.1+` GitHub Releases, or run locally from `scripts/install-wsl.ps1`) accepts `-Distro <name>`, `-Version <tag>` (default `latest`), `-SkipDoctor`, and `-NonInteractive`. It:

- Verifies `wsl.exe` and checks `wsl -l -v` (blocking **WSL1** distros with `wsl --set-version <distro> 2`);
- Checks for `curl` and `git` inside the distro without ever running `sudo`;
- Runs `workbee-installer.sh` inside WSL2, then verifies `workbee --version` and `workbee doctor --offline`;
- Warns if the current working directory sits under `/mnt/<drive>/`.

If WSL2 is not installed yet on the machine, run `wsl --install` and `wsl --set-default-version 2` in an elevated PowerShell prompt first and reboot.

### Bridging Windows Main Agents to WSL2 (`workbee connect --wsl`)

When your main agent (Claude Code, Cursor, Codex, T3 Code) runs on **Windows** and WorkBee runs inside **WSL2**, generate the Windows-side bridge JSON from inside WSL2:

```sh
workbee connect --wsl                 # uses $WSL_DISTRO_NAME, or omits -d for default distro
workbee connect --wsl Ubuntu-24.04    # pins a specific WSL2 distro
```

`workbee connect --wsl` is **print-only** (it never modifies files across the WSL boundary) and outputs both MCP and ACP entries:

```json
{
  "mcpServers": {
    "workbee": {
      "command": "wsl.exe",
      "args": ["-d", "Ubuntu-24.04", "--", "/home/<user>/.cargo/bin/workbee", "mcp"]
    }
  },
  "agents": {
    "workbee": {
      "command": "wsl.exe",
      "args": ["-d", "Ubuntu-24.04", "--", "/home/<user>/.cargo/bin/workbee"]
    }
  }
}
```

> **Why absolute paths instead of `bash -lc`**: Interactive login shells source `.bashrc` / `.profile`, and any MOTD or greeting printed to stdout immediately breaks stdio JSON-RPC (both MCP and ACP). Always invoke the resolved WSL binary path directly with `wsl.exe -- <abs-path>`.

### Magpie on Windows with WorkBee in WSL2

When no native `~/.config/workbee/config.toml` exists on Windows, `magpie-agent-workbee` (`wsl: true`) lets Magpie target the default WSL distro's `$HOME/.config/workbee/config.toml` (for `[llm]` TOML writes and byte-for-byte restore) and `$HOME/.config/workbee/managed/` (for Library sync).

If Magpie binds only to `127.0.0.1` on Windows and WSL2 is in default NAT networking mode, `127.0.0.1:3425` inside WSL2 will not reach Windows Magpie. Either enable **"Share on local network"** in Magpie or set `networkingMode=mirrored` in `%USERPROFILE%\.wslconfig`.

### WSL2 Host Checks & Limitations

`workbee doctor` checks the platform first: WSL1 is a blocking failure (no namespaces, so Landlock cannot work) with guidance to run `wsl --set-version <distro> 2` in PowerShell; WSL2 passes. If the data directory or the current repository sits under `/mnt/<drive>/`, doctor warns that git worktrees and file I/O across the 9P bridge are very slow and recommends the WSL native filesystem (`~/`).

- Bees run presets only through the Linux sandbox; they cannot launch Windows executables (`.exe`) from inside WSL2.
- Keep the data directory and repositories on the WSL native filesystem (for example under `~/`).
- Native Windows support is planned for a later release; until then, WSL2 is the supported path on Windows.

## Security Boundaries

- **Configurable, operator-owned policy**: Every permission, read-only default, preset allowlist, sandbox toggle, Code Mode ceiling, and guardrail threshold lives in `config.toml`, which neither ACP clients nor `workbee mcp` callers can mutate.
- **Protected-branch guard**: On `main`/`master`, a read-write worker runs in an isolated Git worktree unless `[permissions].allow_protected_branch_in_place = true`, and `tools.publishPr` never pushes to `main`, `master`, or `HEAD`.
- **Non-atomic MCP batching by default**: `bee_spawn` spawns valid tasks and returns per-entry errors for failed tasks unless `atomic: true` is passed for all-or-nothing rollback.
- **Client `mcpServers` are never proxied**: Any `mcpServers` entries passed in ACP `session/new` are counted in `_meta.telemetry.mcpServers` for observability only. The model still sees only `search_tools` and `execute_code`, and the only downstream MCP servers a worker can reach are those the operator declared under `[mcp.servers]`.
- **Non-escalating prompts**: `<!-- workbee: {...} -->` directives can only attach tracking metadata, request bounded explicit `skills`, narrow an already non-empty `scopePaths`, or turn `allowPublishPr` off for the turn — never widen a session permission.
- **Publishing is opt-in per transport**: MCP `bee_spawn` read-write workers cannot publish unless the task sets `allowPublishPr: true` (behaviour change: parallel swarms hand clean branches back to the orchestrator); ACP read-write workers publish by default and may be narrowed per session. `[permissions] allow_publish_pr = false` is a hard ceiling no request field can exceed, and the broker re-clamps at admission.
- **Publishing egress**: `tools.publishPr` runs `git` and an authenticated `gh` on the broker host with network access, outside the OS sandbox. It is read-write-only (`readOnly: false`) and additionally requires the session's resolved `allowPublishPr`, requires a Git repository checkout or worktree, refuses `main`/`master`/`HEAD`, re-checks scope and sensitive paths, and rejects AI-tool trailers or work IDs in publish text.
- **No extra disk state**: Telemetry and transcripts stay inside `<data_dir>` under existing retention limits.