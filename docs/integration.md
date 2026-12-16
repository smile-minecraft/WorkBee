# WorkBee Integration Guide

WorkBee is a standalone, zero-dependency Rust ACP v1 agent and Orchestrator MCP server. This guide covers registering WorkBee in generic ACP orchestrators (such as T3 Code), switching `readOnly`, `budget`, and `allowPublishPr` via `session/set_config_option`, passing non-escalating per-task tracking data via prompt directives, choosing between ACP and Orchestrator MCP (`workbee mcp`), tuning Prompt Cache and context compaction, and integrating one-way telemetry with external work trackers such as SmileWork.

---

## Quick Start: Install → Init → Connect → First Swarm

New users—or an AI coding agent setting up WorkBee for you via the [Agent-First Install Spec](agent-install.md)—go from zero to a working swarm in three steps (the README carries the same flow in five languages):

1. **Install** the single binary: Homebrew (`brew install smile-minecraft/tap/workbee`), the shell installer (`workbee-installer.sh`), Windows WSL2 one-step PowerShell (`install-wsl.ps1`), `cargo binstall workbee` (`v0.3.1+`), or `cargo install --path crates/workbee-cli`.
2. **Configure with `workbee init`** — probes the local **Magpie** gateway (`127.0.0.1:3425/v1` or `WORKBEE_MAGPIE_URL`) first, ahead of Ollama (`127.0.0.1:11434`) and LM Studio (`127.0.0.1:1234`), lists models and `group/*` route groups, and reports which common API-key environment variables are set (names only; values are never read or written). When Magpie is detected interactively, init recommends installing the `magpie-agent-workbee` plugin or configuring `[llm]` directly. `--preset local|cloud|custom` picks a ready-made combination writing `[llm]` and unified `[presets].allow` (legacy `--preset per-role` with `--llm-scout-model` / `--llm-editor-model` / `--llm-verifier-model` remains accepted with a deprecation warning), and non-interactive runs (`-y`) accept `--llm-protocol`, `--llm-api-key-file`, and `--json` (still no plaintext key flag). Before writing, init smoke-tests the selected endpoint: one minimal bee must complete a real `execute_code` round-trip, or init explains why (no tool calling, rejected Code Mode, timeout) and offers a model switch or a forced write (`--skip-smoke-test`). `workbee doctor` also diagnoses an unreachable Magpie gateway (`--offline` warns instead of failing) and flags deprecated config keys.
3. **Connect your main agent with `workbee connect`** — preview by default; `--write` backs up and adds only the `workbee` MCP entry to Claude Code (`~/.claude.json`), Codex CLI (`~/.codex/config.toml`), or Cursor (`~/.cursor/mcp.json`), `--remove` undoes it, and `--install-skill` also installs the `workbee-swarm` dispatch guide. Inside WSL2, `workbee connect --wsl [<DISTRO>]` prints the Windows-side MCP and ACP bridge JSON without writing files across the WSL boundary.

Three 60-second first swarms with the single general-purpose worker: three `readOnly: true` workers mapping an unfamiliar repository in parallel; one `readOnly: false` worker per module fixing independent parts concurrently in isolated worktrees; `readOnly: true` workers running `diagnostics` and reviewing the same diff from different angles at once.

---

## Single Worker + `readOnly` Architecture

WorkBee uses a **single general-purpose Worker** controlled by a boolean `readOnly` switch and three orthogonal parameters (`budget`, `allowPublishPr`, and `scopePaths`), replacing the legacy three-role (`scout` / `verifier` / `editor`) split.

### Core Orthogonal Parameters

| Parameter | Type | Default | Semantics |
| :--- | :--- | :--- | :--- |
| `readOnly` | `bool` | MCP: `false`<br>ACP: `[acp].default_read_only` (`true`) | `false`: full read/write loop — read, scoped mutations (`scopePaths`), isolated or reused worktree, sandboxed tests/`diagnostics`, and optional `tools.publishPr`.<br>`true`: OS-sandboxed read-only worker — read, search, `diagnostics`, and read-safe `runPreset` in a read-only repo + writable `session_tmp_dir`; never creates a worktree, never mutates the repo or shared build caches, and always disables `tools.publishPr`. |
| `budget` | `quick \| standard \| deep` | `deep` (clamped by `[limits]`) | Orthogonal step, wall-clock timeout, and context-token multiplier. |
| `allowPublishPr` | `bool` | MCP: `[permissions].mcp_allow_publish_pr_default` (`false`)<br>ACP: `[permissions].acp_allow_publish_pr_default` (`true`) | Hard-clamped to `false` whenever `readOnly == true` or `[permissions].allow_publish_pr == false`. |
| `scopePaths` | `string[]` | Empty (or `cwd` subtree when `scope_to_cwd` / `default_editor_scope_to_cwd = true`) | Glob allowlist for file mutations when `readOnly == false`. Ignored for writes when `readOnly == true`. |

### Capability & OS Sandbox Matrix

| Dimension | `readOnly = false` (Read/Write Worker) | `readOnly = true` (Read-Only Worker) |
| :--- | :--- | :--- |
| **Built-in Host Tools** | **21** (`14` shared + `6` mutating + `publishPr`), or **20** when `allowPublishPr` is `false` | **14** (`12` read/search/git read-only + `runPreset` + `diagnostics`) |
| **Mutating Built-ins (`editFile`, `applyPatch`, `writeFile`, `deleteFile`, `moveFile`, `gitRestore`)** | Allowed strictly within `scopePaths` and workspace/worktree | **Denied** (preflight + `ToolRegistry` + host boundary) |
| **`tools.publishPr`** | Allowed iff `allowPublishPr == true` | **Denied** (always `false`) |
| **Git Worktree Creation** | Isolated worktree (or reused linked worktree / in-place per `[permissions]`) | **Never creates a worktree** (runs directly against `cwd` in RO sandbox) |
| **macOS Seatbelt / Linux Landlock** | Workspace RW + `session_tmp_dir` (`TMPDIR`) RW + optional `build_cache_dir` RW | Workspace **RO** + `session_tmp_dir` (`TMPDIR`) **RW**; `build_cache_dir` disabled (`None`) |
| **Write-only Git Presets (`git add`, `git commit`)** | Allowed when present in `[presets].allow` | Rejected immediately in `validate_and_resolve_preset` and blocked by RO OS sandbox |
| **Network (`NetworkAccess`)** | Follows `[permissions].allow_network` / `allow_loopback` (`Full` > `Loopback` > `Deny`) | Follows `[permissions].allow_network` / `allow_loopback` on macOS (default `Deny`; `allow_loopback = true` enables local loopback test reproduction without external network; Linux Landlock ABI v4 remains `Deny`) |
| **Downstream MCP Tools** | `ReadOnly`, `Verification`, and `Mutating` (subject to `editor_allow` / `editor_allow_all`) | `ReadOnly` and `Verification` only (`Mutating` **Denied**) |

### Backwards Compatibility & Deprecation Behaviour

Existing configurations, orchestrator calls, and telemetry pipelines migrate with zero breakage:

- **`[presets].scout` / `verifier` / `editor`**: Deprecated in favour of unified `[presets].allow`. If only legacy keys are set, WorkBee merges and deduplicates them into the effective `[presets].allow` list and emits a deprecation warning (`tracing::warn!` and `workbee doctor`). If both `allow` and legacy keys are present, WorkBee takes their union and warns to remove the legacy keys.
- **`[acp].default_profile` / `max_profile` & CLI `--default-profile` / `--max-profile`**: Deprecated in favour of `[acp].default_read_only` / `require_read_only` and `--default-read-only` / `--require-read-only` (`--read-only`). `scout` and `verifier` map to `read_only = true`; `editor` maps to `read_only = false`. If both new and legacy keys are set, the new keys win and a deprecation warning is emitted.
- **`[limits].scout_max_steps`**: Deprecated. `default_max_steps` is the single step ceiling for all workers (`readOnly: true` and `readOnly: false`). If `scout_max_steps` is explicitly set in `config.toml`, WorkBee still applies it as the ceiling when `readOnly == true` and logs a deprecation warning recommending `[budgets.quick].max_steps` or `default_max_steps`.
- **`[llm.profiles.*]`**: Kept deserializable for backwards compatibility. Resolution order: explicit request `model` → legacy `[llm.profiles.<mapped>]` (if explicitly configured, with a deprecation warning) → `[llm]` primary model.
- **MCP `bee_spawn.tasks[].profile`**: Kept as a deprecated alias (`scout` / `verifier` → `readOnly: true`, `editor` → `readOnly: false`). If both `readOnly` and `profile` are supplied in the same task, matching values are accepted and contradictory values (such as `readOnly: true` with `profile: "editor"`) return a deterministic `invalid_request` validation error.
- **ACP `session/set_config_option` & `_meta.workbee.profile`**: `session/set_config_option` continues to accept `profile` alongside the primary advertised `readOnly` boolean option, and `_meta.workbee.profile` maps identically with the same contradiction check against `_meta.workbee.readOnly`.
- **`RunTelemetry` v1 (`telemetry.jsonl`)**: Preserves the exact v1 JSON field set (`profile` emits `"editor"` for `readOnly = false` and `"scout"` for `readOnly = true`), keeping SmileWork `telemetry ingest`, `smilework score`, and Swarm Live 100% compatible.

---

## Choosing Between ACP and Orchestrator MCP

One `workbee` binary exposes both protocol faces over stdio and routes both to the same local Unix Domain Socket resource broker (`workbee --broker`) per `WORKBEE_RUNTIME_DIR`.

| Surface | Invocation | When to use |
| :--- | :--- | :--- |
| **ACP v1** | `workbee [ACP flags]` | Interactive, single-task sessions inside a generic ACP orchestrator (such as T3 Code); switching `readOnly`, `budget`, and `allowPublishPr` with `session/set_config_option`; scoping writes to `cwd` with `--scope-to-cwd`; passing `<!-- workbee: {...} -->` directives or `_meta.workbee`; streaming per-step `session/update` progress. |
| **Orchestrator MCP** | `workbee mcp` | Multi-agent swarm orchestration (`bee_spawn`, `bee_status`, `bee_cancel`, `bee_broker_info`) when you need to spawn a batch of parallel sessions in one call (`readOnly` defaults to `false`), set per-task `keepWorktree`, `branchName`, and `acceptance` criteria, block-wait with `bee_status` (`waitMode: "all"` or `"any"`), or cancel sessions and clean up worktrees with `bee_cancel`. |

### The LLM Endpoint Both Faces Share

Bees talk to the LLM endpoint in `[llm]` of `config.toml` (`base_url`, `protocol`, `model`, and where the key comes from: `api_key_env`, `api_key_file`, `api_key_command`, or `api_key` written directly by Magpie and masked in every diagnostic view; an exported `WORKBEE_LLM_API_KEY` still takes precedence over `[llm] api_key`). Legacy `[llm.profiles.<profile>]` overrides still resolve if present in `config.toml` (emitting a deprecation warning), though unified `[llm]` is preferred so the whole swarm shares one prompt cache and model configuration. Because every ACP and MCP process shares one broker, the endpoint belongs in `config.toml` rather than in each client registration's `env`: the broker reports a fingerprint of the configuration it loaded, clients with a different configuration log a warning, and `workbee broker restart` applies an edited file. `WORKBEE_LLM_BASE_URL` and `WORKBEE_LLM_MODEL` still override the file for the process that starts the broker.

### Authentication: Terminal Auth (`workbee init`)

WorkBee is the parallel worker-bee execution layer under a main agent, not an interactive chat agent, so it authenticates by configuring its LLM endpoint rather than by signing a user in:

- `initialize` always advertises one terminal auth method — `{ type: "terminal", id: "llm-endpoint", args: ["init"] }` — and answers even with no `config.toml`, no data directory, and no broker running (the broker starts lazily on the first prompt). This is the handshake the ACP Registry validator performs in CI.
- Until an endpoint resolves, `session/new` and `authenticate` return ACP `AUTH_REQUIRED` (`-32000`) with a message naming `workbee init`. `authenticate` only re-validates the configuration; the setup itself happens in the separate terminal process the client launches for terminal auth.
- `workbee init` with no `--llm-*` flags asks for the base URL, model, and API-key variable name on a terminal; on a non-terminal it fails with that remedy named instead of writing an endpoint-less config (`-y` writes as given for scripts). It first auto-detects Magpie, Ollama, and LM Studio endpoints and reports which common key variables are set (names only), `--preset` selects a ready-made combination (`local`, `cloud`, `custom`, plus deprecated `per-role`), and the chosen endpoint must pass a pre-write smoke test — one successful `execute_code` round-trip — unless `--skip-smoke-test` is given.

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

| Surface | Fields |
| :--- | :--- |
| `SessionStatus` (`bee_status`, `list_sessions`, `workbee ps`/`status --json`) | `batchId`, `costUsd` (estimated USD so far; absent until the first priced turn), `changedFiles`, `presetRuns`, `structuredOutput`, `structuredOutputError`, `stopDetail` |
| `BrokerInfoResult.dailyTokens` | `usdUsed`, `usdBudget` |
| `BrokerInfoResult` | `batches` (`batchId`, `sessions`, `running`, `tokens`, `usd`) and `aimdBuckets` (`endpoint`, `keyFingerprint`, `model`, `cwnd`, `maxCwnd`, `inFlight`, `cooldownMsRemaining`, `halvings`, `admitted`) |

`[limits]` offers three optional USD ceilings: `session_usd_budget`, `batch_usd_budget`, and `daily_usd_budget`. When a turn crosses one (or `daily_token_budget`), the bee is asked for its wrap-up summary first and cancelled only if it is still running after the grace period; with no ceiling set nothing changes. Prices come from the endpoint's resolved `LlmPricing` (`[llm.pricing]`, or legacy `[llm.profiles.<profile>].pricing`), fall back to the dated built-in table (`builtin_pricing = true` by default), and degrade to token-only accounting when the model has no price at all.

The broker keeps one **AIMD window per (endpoint, key fingerprint, model)** bucket. A 429/529 halves that bucket's `cwnd` once per rate-limit wave and shares the `Retry-After` cooldown across it; consecutive successes raise `cwnd` linearly back towards `max_io_concurrency`, and a cooling bucket waits without holding an I/O permit so other buckets keep sending. Only an irreversible fingerprint of the API key is ever reported, never the key itself.

### Fan-in Summaries: `batchId`, `detail`, and `outputSchema`

`bee_status` can collect a finished swarm in one call. Pass `batchId` instead of `sessionIds` (the two selectors are mutually exclusive — passing both is an error, never a silent intersection) and the response carries one entry per retained session of that batch. `detail: "compact"` keeps only the deterministic fields plus a one-line summary; `detail: "full"` keeps everything. The default depends on the selector: a `batchId` query defaults to compact, a `sessionIds` query keeps the previous full output, so no existing caller's response shrinks.

The per-session fields are computed by the broker, never taken from the model's own report: `changedFiles` comes from `git diff --numstat <baseCommit>` captured at finalization, `presetRuns` records each executed preset with its real exit code, and `stopDetail` (`cause`, `reason`, bounded `failureSummary`) explains circuit-breaker stops. A task may also carry `outputSchema` (a JSON Schema capped at 16 KiB and 32 levels deep): the bee's final answer must be JSON matching it, the broker validates the documented keyword subset, retries once with the mismatch named, and otherwise reports `structuredOutput: null` with `structuredOutputError` — the session itself never fails for a bad structured answer.

At the batch level, `mergeConflicts` lists writable worker pairs whose branches conflict: each pair is dry-run with `git merge-tree --write-tree`, which writes no ref and checks nothing out (git ≥ 2.38; `workbee doctor`'s `git version` check reports hosts that are too old, and those hosts get `mergeConflicts: null` with the reason in `mergeConflictsNote`).

### The Broker Outlives the Client That Started It

One broker serves every client, so its lifetime is deliberately **not** tied to whichever process happened to start it:

- **Its own process group (Unix).** The launcher starts `workbee --broker` with `process_group(0)`, so the daemon is never inside a client's process group. A harness that tears a client scope down with `kill(-pgid, SIGTERM)` — T3 Code does this when an ACP session closes — kills only that client. The guarantee is Unix-only: on Windows the daemon is spawned without a job object, so the equivalent `taskkill /T` problem is not addressed yet.
- **`SIGHUP` is ignored.** Closing the terminal that launched a client does not stop the daemon either; only `SIGTERM`, `SIGINT`, or an IPC `shutdown` does.
- **Idle exit, not client exit.** The daemon stays up for `[broker] idle_timeout_secs` (default `300`, `0` keeps it alive) after the last session and connection end, then exits on its own.
- **Stopping it explicitly.** `workbee broker stop` shuts the daemon down immediately and refuses while bees are running unless `--force` cancels them first; `workbee broker restart` applies an edited `config.toml`.
- **Ctrl+C is client-scoped.** Interrupting `workbee run` sends an IPC `cancel_session` for that bee and leaves the daemon and every other bee alone; a second Ctrl+C detaches the run and lets the bee wind down in the broker.

When the daemon does stop mid-turn (an operator stop, a crash, or an idle timeout that raced a client), the failure names it instead of collapsing into a bare internal error: the ACP `session/prompt` error message reads `WorkBee broker stopped (<reason>) while <sessionId> was running …`, the MCP tool error says the broker stopped and points at `workbee broker start`, and `workbee run` prints the same reason. The broker log's last line records the signal, the active session count, and the open connection count.

---

## Prompt Cache Architecture & Context Compaction

WorkBee designs every prompt layout, transport serializer, and compaction pass to maximize provider KV-cache hits across both multi-turn sessions and parallel swarms:

### 1. Frozen Shared Prefix (Block 1 + Block 1b + Block 2 + Block 3)

`FrozenPrefix` computes a single canonical `prefix_hash` (`blake3:...`) shared across **all** workers on a repository, regardless of `readOnly`, `allowPublishPr`, or `[presets].allow`:

- **Block 1 (System Prompt)**: `DEFAULT_SYSTEM_PROMPT`, optional `[rules].system_prompt_append`, and optional `[MANAGED_INSTRUCTIONS]` (from `~/.config/workbee/managed/AGENTS.md` with Magpie markers stripped).
- **Block 1b (`[BUILTIN_TOOLS]`)**: Concise signatures of all built-in host tools, frozen across all modes so `readOnly: true` and `readOnly: false` sessions produce byte-identical Block 1b prefixes instead of splitting the provider prompt cache. (Runtime permissions and `readOnly` enforcement remain strictly gated by `ToolRegistry`, `PolicyEngine`, and the OS sandbox.)
- **Block 2 (Fixed Tool Schemas)**: Deterministic JSON schema of the two fixed agent tools (`search_tools` and `execute_code`).
- **Block 3 (Rules & Repo Summary)**: Versioned `.workbee/RULES.md` (`rules_max_tokens`, default `1500`) and `[REPO_SUMMARY]` (repository name and major.minor version, with volatile commit SHAs excluded).

When `[llm].prompt_cache_key_mode = "auto"` (default) and no explicit `[llm].prompt_cache_key` is set, WorkBee derives a stable `prompt_cache_key` from `prefix_hash` and the repository root for `openai_chat` and `openai_responses`. `PrefixHashGuard` hashes the actual serialized prefix bytes and tracks `prefixDriftCount` in telemetry.

### 2. Stability-First `User #1` (`DynamicTaskPrompt`) Ordering

Per-session context is placed strictly **after** the frozen prefix in `User #1`, ordered from the most shared across a swarm to the most session-specific so providers still reuse the longest possible `User #1` prefix:

1. `allowed_presets`
2. Mode (`readOnly` / `mode`)
3. `[EXPLICIT_SKILLS]` (sorted alphabetically by skill name so different request orders remain byte-identical)
4. `[SESSION_INSTRUCTIONS]` (optional per-session ACP instructions)
5. `[OBJECTIVE]`
6. `[ACCEPTANCE]`
7. `scope_paths`
8. `[REPO_HEAD]` (`head_sha` — kept out of the frozen prefix so new commits do not invalidate cross-commit prefix sharing)
9. Per-session trailer last: `worktree`, `work_id`, `session_id`.

### 3. Multi-Turn Rolling `cache_control` Breakpoints (4-Breakpoint Budget)

Anthropic Messages (`cache_control_mode = "auto"` default, or `"anthropic_ephemeral"`) and OpenAI Chat Completions (`cache_control_mode = "anthropic_ephemeral"` for Anthropic-compatible gateways; `"off"` disables all markers) share a **4-breakpoint budget** (`MAX_CACHE_BREAKPOINTS = 4`) with automatic deduplication:

1. **Frozen system prefix** (breakpoint #1): Marks the deterministic system block.
2. **Last tool definition** (breakpoint #2): Marks the end of the frozen `tools` array.
3. **Rolling conversation turn** (breakpoint #3): Placed on the last content block of the turn immediately preceding the newest message/turn (walking back past tool-call-only assistant messages without text on `openai_chat`, or merged same-role turns on `anthropic_messages`), since everything before the newest turn repeats verbatim on the next request.
4. **Compaction anchor** (breakpoint #4): Placed on the `[CONTEXT_HANDOFF]` turn left by Layer 2 compaction, deduplicated so it only consumes a breakpoint when it is not already the rolling turn and budget remains.

### 4. Three-Layer Compaction, `[CONTEXT_HANDOFF]`, and `min_prune_reclaim_tokens`

`[compaction]` protects long-running sessions without destroying cache efficiency on every small step:

- **Layer 1 — Batch-Deferred Pruning (`prune_trigger_ratio = 0.65`)**: Plans the full batch of stale tool outputs older than `keep_recent_turns` (`2`) first. Because rewriting an earlier tool message invalidates the KV cache from that index onward, WorkBee applies the prune batch **only** if total reclaimable tokens reach `[compaction].min_prune_reclaim_tokens` (default `4096`; set `0` to prune on every turn without deferral).
- **Layer 2 — Hand-Off Summary (`compact_trigger_ratio = 0.78`)**: Folds older turns into a `[CONTEXT_HANDOFF]` summary turn, keeping at most `keep_recent_turns` (`2`) recent turns verbatim within a tail budget of `min(tail_budget_ratio * context ceiling, max_tail_tokens)`. Defaults are `tail_budget_ratio = 0.12` and `max_tail_tokens = 16384` (a block written before the key existed resolves to that default; `0` disables the absolute cap and leaves the ratio as the only bound). If the kept tail still overflows — including the newest turn group that is always kept whole — oversized tool results are replaced oldest-first with `[pruned tool output]` stubs that keep the tool name, `paths:` line ranges, and `spill:` id. When `mode` uses an LLM hand-off summary (`hybrid` or `llm`), the summary request preserves the warmed frozen `system` prefix and frozen `tools` array with `tool_choice: "none"` (falling back once without `tools` and caching that choice only if a provider rejects `tool_choice: "none"` with a 4xx), avoiding a cache miss on the summary turn.
- **Layer 3 — Rebuilt Prefix Anchor**: Keeps `[CONTEXT_HANDOFF]` directly behind the frozen system turn and `User #1`, marking it as `stable_anchor` for the fourth `cache_control` breakpoint.

### 5. Anthropic `LlmUsage.input` Normalization

Because Anthropic reports uncached `input_tokens` separately from `cache_read_input_tokens` and `cache_creation_input_tokens`, the `anthropic_messages` transport normalizes `LlmUsage.input = input_tokens + cache_read_input_tokens + cache_creation_input_tokens`. This ensures prompt-cache hit rates (`cache_read / input`), real-time USD cost accounting, and `ContextCalibration` reflect total prompt volume accurately.

---

## Registering WorkBee in T3 Code (ACP)

### ACP Launch Defaults: `[acp]`, Flags, and Environment Variables

These settings apply **only in ACP mode** (running `workbee` with no subcommand). Each one can be set in three places, and the first one present wins:

1. the launch flag (for example `--default-read-only=false`),
2. its environment variable (for example `WORKBEE_DEFAULT_READ_ONLY`),
3. the `[acp]` section of `config.toml` (`~/.config/workbee/config.toml`, or the file named by `WORKBEE_CONFIG`).

| `[acp]` key | Flag | Environment variable | Default | Behaviour |
| :--- | :--- | :--- | :--- | :--- |
| `default_read_only` | `--default-read-only[=BOOL]` (or `--read-only[=BOOL]`) | `WORKBEE_DEFAULT_READ_ONLY` | `true` | Starting `readOnly` state when `session/new` specifies neither `session/set_config_option` nor `_meta.workbee.readOnly`. Fails closed (`true`) for generic ACP clients unless explicitly enabled. |
| `require_read_only` | `--require-read-only[=BOOL]` | `WORKBEE_REQUIRE_READ_ONLY` | `false` | When `true`, locks every ACP session on this process to `readOnly = true` and hides the `readOnly` toggle in `configOptions`. Setting `require_read_only = true` with `default_read_only = false` fails startup. |
| `default_profile` *(deprecated)* | `--default-profile <PROFILE>` | `WORKBEE_DEFAULT_PROFILE` | — | Legacy alias mapped to `default_read_only` (`scout`/`verifier` → `true`, `editor` → `false`). `default_read_only` wins if both are set. |
| `max_profile` *(deprecated)* | `--max-profile <PROFILE>` | `WORKBEE_MAX_PROFILE` | — | Legacy alias mapped to `require_read_only` (`scout`/`verifier` → `true`, `editor` → `false`). `require_read_only` wins if both are set. |
| `scope_to_cwd` | `--scope-to-cwd[=BOOL]` | `WORKBEE_SCOPE_TO_CWD` | `true` | Locks writable (`readOnly = false`) mutations inside the workspace or worktree to the session `cwd` subtree whenever `_meta.workbee.scopePaths` is omitted. |
| `keep_worktree` | `--keep-worktree[=BOOL]` | `WORKBEE_KEEP_WORKTREE` | `true` | Keeps the worktree of a `readOnly = false` session after each turn so the caller can review and merge the changes. `_meta.workbee.keepWorktree`, when sent, still wins for that session. |
| `reuse_linked_worktree` | `--reuse-linked-worktree[=BOOL]` | `WORKBEE_REUSE_LINKED_WORKTREE` | `true` | Reuses an already linked Git worktree (`.git` is a file) on a feature branch instead of nesting a second worktree inside it. Only applies to `readOnly = false` sessions whose `cwd` qualifies; the main checkout, a detached `HEAD`, and `main`/`master` never do. |
| `confirm_publish_pr` | `--confirm-publish-pr[=BOOL]` | `WORKBEE_CONFIRM_PUBLISH_PR` | `false` | Off: `tools.publishPr` pushes as soon as its local prechecks pass. On: a `readOnly = false` ACP bee waits for the user to approve an ACP `session/request_permission` (branch, changed-file count, commit title, PR title) after prechecks and before pushing; rejection, a 300-second timeout, an unsupported client, or a disconnect fails closed. MCP `bee_spawn` bees never confirm, and confirming never widens `[permissions] allow_publish_pr`. |
| `carry_turns` | — | — | `3` | Earlier turns of the same ACP session replayed into follow-up prompts (`0` disables). |
| `carry_prompt_chars` / `carry_result_chars` | — | — | `2000` / `4000` | Character caps for carried request/result snippets in follow-up turns. |
| `images_enabled` | — | — | `true` | Advertises ACP `promptCapabilities.image` and accepts inline image blocks on `session/prompt`. Set `false` to degrade every image to a text placeholder instead. |
| `max_images_per_turn` | — | — | `4` | Maximum accepted images in one prompt turn; extra blocks degrade to text. |
| `max_image_bytes` | — | — | `5242880` | Maximum decoded size per inline image (5 MiB). |

A bare boolean flag means `true`; `--default-read-only=false`, `--scope-to-cwd=false`, `--keep-worktree=false`, or `--reuse-linked-worktree=false` turns a setting off for one registration. Boolean environment variables accept `true`/`1`/`yes`/`on` and `false`/`0`/`no`/`off`; any other value refuses to start (or is ignored on optional env checks).

A complete `config.toml` for a machine whose generic ACP client should be able to edit files looks like this (`workbee init` writes the unified `[llm]` and `[presets].allow` template out of the box):

```toml
[limits]
max_io_concurrency = 32
max_exec_concurrency = 8
min_free_ram_ratio = 0.2
default_max_steps = 128
default_timeout_secs = 600
# Ceiling for one tools.runPreset command (cargo check, cargo test, ...); also cut to the time left in the session.
preset_timeout_secs = 300
max_context_tokens = 200000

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
# Kept writable worktrees (`keepWorktree`) are reclaimed after this many minutes; 0 keeps them until
# removed. A kept worktree the session left unchanged is removed as soon as the session ends.
kept_worktree_ttl_mins = 1440

[worktree]
# Clone already-installed dependency trees (node_modules, .venv) from the source checkout into
# each new writable worktree, so sandboxed tests can run without network access. Clones are
# copy-on-write (APFS clonefile via `cp -c` on macOS, reflink via `cp --reflink=always` on Linux)
# and are independent copies — never shared symlinks.
prewarm_deps = true
# What to do when neither filesystem supports copy-on-write cloning: "skip" (default) leaves the
# tree out and records a notice in the hand-off; "copy" copies the tree byte for byte.
dep_prewarm_fallback = "skip"

[presets]
# Unified command allowlist across all workers. Read-only workers (`readOnly = true`) cannot mutate
# the repository even if `git add` / `git commit` appear here.
allow = [
  "rg",
  "git status",
  "git diff",
  "git log",
  "git branch",
  "git show",
  "git rev-parse",
  "ls",
  "cat",
  "head",
  "tail",
  "wc",
  "fd",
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
# Default when an ACP client omits allowPublishPr (on: T3 Code-style workers publish their own PR).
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
max_compactions = 0
max_consecutive_preset_denies = 5

[compaction]
mode = "hybrid"
prune_trigger_ratio = 0.65
compact_trigger_ratio = 0.78
keep_recent_turns = 2
tail_budget_ratio = 0.12
# Absolute ceiling of the verbatim tail in tokens, applied together with the ratio (`0` disables the cap).
max_tail_tokens = 16384
max_compactions = 0
min_reclaim_ratio = 0.15
# Minimum estimated tokens freed before Layer 1 pruning rewrites history (`0` prunes every turn).
min_prune_reclaim_tokens = 4096

[acp]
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

With this file, a registration needs no flags or environment variables at all. Flags are only needed to make one registration differ from `config.toml`, as in the examples below.

### Inline Images on `session/prompt`

When `images_enabled = true`, `initialize` advertises `promptCapabilities.image` and the agent accepts ACP `ContentBlock::Image` blocks whose `data` field contains raw inline base64. Accepted MIME types are fixed to `image/png`, `image/jpeg`, `image/webp`, and `image/gif`; each decoded image is limited to `max_image_bytes`, and a turn to `max_images_per_turn`. Decoded bytes are staged under `<data_dir>/attachments/<sha256>.<ext>` with `0700`/`0600` permissions and renamed into place atomically. Only `{ sha256, mime, bytes }` crosses the broker IPC boundary, and the broker re-validates the digest, MIME type, byte count, and limits before use, so the 1 MiB frame cap stays unchanged.

A client-supplied `uri` is never fetched: URI-only blocks, disabled image input, unsupported MIME types, invalid base64, and limit violations all become `[image omitted: <reason>]` text with a warning, and the prompt continues. Images are attached only to the task's first user message, encoded natively for `openai_chat`, `openai_responses`, `anthropic_messages`, and `google_gemini`, and replaced by `[image: <mime>, <bytes> bytes, sha256:<12 chars>]` during compaction, carried turns, transcripts, and telemetry. Staged attachments older than 24 hours are reclaimed when the broker starts.

### Where Writable (`readOnly = false`) Changes End Up

Over ACP, a `readOnly = false` worker runs in an isolated Git worktree under `<data_dir>/worktrees/`, never in the client's checkout, unless `--reuse-linked-worktree` reuses an existing linked worktree (see below). WorkBee never commits on its own; a worker can commit, push, and open a PR explicitly with `tools.publishPr` (see [Publishing a Worker Branch](#publishing-a-worker-branch-toolspublishpr)). After every writable turn the agent sends a final plain-text message, after the model's summary, so clients that ignore `_meta` still see the outcome:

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

Git never tracks `node_modules/` or `.venv/`, and the sandboxed preset runner has no network, so a freshly created worktree would otherwise be unable to run JS/Python tests. When `[worktree] prewarm_deps = true` (the default), creating a writable worktree clones those trees from the source checkout into the new worktree:

- **What is cloned.** `node_modules` and `.venv` at the checkout root, plus the same directory names in subdirectories up to 3 levels deep (bounded scan; at most 32 trees). Symlinked trees are never candidates.
- **How.** Copy-on-write only, via a `cp` subprocess (no unsafe FFI): `cp -c -R -P` on macOS (APFS `clonefile`) and `cp --reflink=always -R -P -a` on Linux (btrfs/xfs `FICLONE`). The trees are independent copies, never shared symlinks, so edits inside the worktree cannot leak into the source checkout or sibling worktrees.
- **Fallback.** When copy-on-write cloning is unavailable on either filesystem, `[worktree] dep_prewarm_fallback` decides: `"skip"` (default) leaves the tree out and records a `- dependencies: ... were not pre-warmed` notice in the hand-off; `"copy"` copies the tree byte for byte. Skipped trees are never silently shared.
- **Stale lockfiles.** If the session modifies a lockfile (`package-lock.json`, `pnpm-lock.yaml`, `yarn.lock`, `bun.lockb`, `bun.lock`, `uv.lock`, `poetry.lock`, `requirements*.txt`) relative to worktree creation, the hand-off adds `- dependencies: dependencies need reinstalling: lockfiles changed since the worktree was created (...)`. WorkBee never runs an install inside the sandbox; reinstall outside it.
- **Where the notices surface.** Both notices are computed when the writable session settles, before its worktree is removed, and are published as `dependencyNotes` on the session status (`bee_status`, MCP/CLI status output) as well as appended to the ACP delivery message. The field is omitted when there is nothing to report, so older clients are unaffected.
- **`.venv` absolute paths.** A cloned `.venv` keeps its original `pyvenv.cfg` (`home = ...`) and `bin/activate` shebangs pointing at the interpreter of the source checkout. That is usually still runnable because the interpreter path resolves to the same system Python, but console scripts and `sys.prefix`-sensitive tooling may keep referencing the source tree. Recreate the venv (`python3 -m venv .venv`) when exact isolation matters; WorkBee does not rewrite paths inside the clone.
- **Cleanup.** Pre-warmed trees live inside the worktree, so `workbee gc`, `workbee worktrees drop <sessionId>`, and turn-end removal reclaim them together with the worktree. The `<sessionId>.dep-prewarm.json` sidecar next to the worktree records what was cloned or skipped and the creation-time lockfile snapshot, and is removed with it. The source checkout's own trees are never touched.

#### Reusing a Linked Worktree

Orchestrators such as T3 Code may create the Git worktree themselves (`isolation: "worktree"`) and start the ACP session with that worktree as `cwd`. With `--reuse-linked-worktree` (or `[acp] reuse_linked_worktree = true`), a `readOnly = false` session then writes in that worktree instead of nesting a second one inside it. Reuse requires all of:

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

A writable (`readOnly = false`) worker can turn its worktree into a pull request in one call:

```js
const pr = await tools.publishPr({
  commitMessage: "fix: keep the cache key tenant-scoped", // required
  title: "Fix tenant cache key",                          // required
  body: "Adds a regression test.",                        // optional
  branchName: "fix/tenant-cache-key",                     // optional; defaults to the worktree branch
  baseBranch: "main",                                     // optional
  draft: true,                                            // optional
});
// { commitSha, branchName, baseBranch, prUrl, created, draft, markedReadyForReview }
```

- **PR state fields.** `created` is `true` when this call opened a new PR and `false` when it updated the existing open PR for the branch. On a new PR, `draft` equals the requested `draft` flag (default `false`) and `markedReadyForReview` is `false`. On an existing open PR, the call returns the PR's draft state after the update: `draft: false` (or omitting `draft`, which defaults to `false`) promotes an existing draft PR to ready for review (`draft: false`, `markedReadyForReview: true`), while `draft: true` keeps it a draft (`draft: true`, `markedReadyForReview: false`).

- **Availability.** Only `readOnly = false` sessions inside a Git repository (a broker-managed worktree, a reused linked worktree, or an in-place feature-branch checkout) whose resolved `allowPublishPr` is `true`. Resolution is narrowing-only: `[permissions] allow_publish_pr = false` or `readOnly = true` disables publishing for every session; otherwise MCP `bee_spawn` tasks default to off (`[permissions] mcp_allow_publish_pr_default`, per-task `allowPublishPr: true` opts in) while ACP sessions default to on (`[permissions] acp_allow_publish_pr_default`, narrowed by `_meta.workbee.allowPublishPr`, the `allowPublishPr` session config option, or a prompt directive, which can never widen it back). When publishing is off, `tools.publishPr` is absent from `search_tools`, a call returns a recoverable error explaining that the orchestrator will commit, push, and open the PR from the reported worktree and branch, and the bee still finishes its delivery report with `worktreePath` / `branchName` for that hand-off. The effective value is clamped again at broker admission and echoed in `effectiveLimits.allowPublishPr`.
- **What it does.** It inspects `git status`, re-checks every already committed path against `scopePaths` and the sensitive/internal-path rules, commits remaining edits with `commitMessage`, pushes the branch, then returns an existing open PR for that branch or runs `gh pr create`.
- **Guards.** Branch names must not be `main`, `master`, or `HEAD`, and must be non-empty, non-flag-like, and free of `..`, whitespace, and control characters. The commit message, title, and body reject AI-tool trailers and work IDs. Paths such as `.env*`, keys, and local-only state are never pushed.
- **Requirements.** `git` and an authenticated `gh` must exist on the broker host, and the worktree must have a remote. The call runs on the host, **outside the OS sandbox**, and uses the network for `git push` and `gh`; presets remain sandboxed. A worker can therefore publish only a feature branch within its scope, never a protected branch.
- **Failure.** A missing `gh`, an unauthenticated session, a refused branch, or a path outside the scope returns an error naming the cause; the worker can fix it and retry.
- **Optional confirmation.** With `[acp] confirm_publish_pr = true` (or `--confirm-publish-pr` / `WORKBEE_CONFIRM_PUBLISH_PR=1`), a `readOnly = false` ACP bee's `tools.publishPr` pauses after every local precheck passes and asks the user through ACP `session/request_permission` — target branch, changed-file count, commit-message title, and PR title — before pushing anything or opening the PR. Approving is the only way the call proceeds; rejecting, the 300-second timeout expiring, a client that cannot answer, or a dropped connection all fail closed with a recoverable error, and the bee wraps up with a delivery report (worktree path and branch) instead. MCP `bee_spawn` bees never prompt, and an approval never widens a session whose `allowPublishPr` resolved to `false`.

### Static Read-Only vs. Writable Registration

Because generic ACP orchestrators may not send WorkBee-specific `_meta.workbee` fields, you can register `workbee` either as separate static entries or as one dynamic entry:

```json
{
  "agents": {
    "workbee-ro": {
      "command": "workbee",
      "args": ["--require-read-only"],
      "env": {
        "WORKBEE_DATA_DIR": "/Volumes/YourExternalDrive/WorkBeeData"
      }
    },
    "workbee-rw": {
      "command": "workbee",
      "args": ["--default-read-only=false", "--scope-to-cwd", "--keep-worktree"],
      "env": {
        "WORKBEE_DATA_DIR": "/Volumes/YourExternalDrive/WorkBeeData"
      }
    }
  }
}
```

The same settings can be configured via `env` (`WORKBEE_DEFAULT_READ_ONLY`, `WORKBEE_REQUIRE_READ_ONLY`, `WORKBEE_SCOPE_TO_CWD`, `WORKBEE_KEEP_WORKTREE`, `WORKBEE_REUSE_LINKED_WORKTREE`) instead of CLI `args`. Legacy registrations using `--default-profile` / `--max-profile` (`scout`, `verifier`, `editor`) continue to work with a deprecation warning on stderr.

### Single Dynamic Registration (`session/set_config_option`)

If you prefer a single registration and want to toggle `readOnly`, `budget`, and `allowPublishPr` per session via ACP `session/set_config_option`, register `workbee` without `--require-read-only`:

```json
{
  "agents": {
    "workbee": {
      "command": "workbee",
      "args": ["--default-read-only=false", "--scope-to-cwd", "--keep-worktree"],
      "env": {
        "WORKBEE_DATA_DIR": "/Volumes/YourExternalDrive/WorkBeeData"
      }
    }
  }
}
```

By default, `[acp].default_read_only` is `true` (fail-closed for generic ACP clients) and `require_read_only` is `false` (allowing clients to toggle `readOnly` to `false` via `session/set_config_option` or `_meta.workbee.readOnly`). Passing `--default-read-only=false` (or setting `[acp].default_read_only = false` in `config.toml`) starts sessions writable by default while still letting a session switch `readOnly: true`, `budget`, or `allowPublishPr` before starting a turn. To register a strictly read-only agent, pass `--require-read-only`. If both `scope_to_cwd` and `[permissions].default_editor_scope_to_cwd` are disabled and no `scopePaths` are given, a `readOnly = false` session starts with an empty write allowlist and denies writes fail-closed.

### Mode Precedence and `--scope-to-cwd` Semantics

Effective `readOnly` resolution follows strict precedence:

1. `session/set_config_option` (`readOnly`, or deprecated `profile`)
2. `_meta.workbee.readOnly` (or deprecated `_meta.workbee.profile`)
3. `--default-read-only` / `WORKBEE_DEFAULT_READ_ONLY` / `[acp] default_read_only` (or deprecated `--default-profile` / `WORKBEE_DEFAULT_PROFILE` / `[acp] default_profile`)
4. `true` (default fail-closed ACP mode)

Any source requesting `readOnly = false` when `require_read_only` is `true` (or legacy `max_profile` is `scout`/`verifier`) is rejected with an error.

When `--scope-to-cwd` (and `[permissions].default_editor_scope_to_cwd`) is enabled:

- **Applies to `readOnly = false` without explicit `scopePaths`**: In a Git repository, both `cwd` and the repository root (`git rev-parse --show-toplevel`) are canonicalized; `cwd` at repo root yields `["**"]`, and a subdirectory `<rel>` yields `["<escaped-rel>/**"]` (glob metacharacters like Next.js `app/[id]` are escaped automatically so valid directories are never rejected). Outside a Git repository, `cwd` yields `["**"]` so the bee can edit files in place when `[permissions].allow_non_git_editor = true` (default). `PolicyEngine` canonicalizes write targets, blocking `..` traversal and symlinks pointing outside the workspace root.
- **Protected branches stay isolated by default**: On `main`/`master` or the primary Git checkout, `readOnly = false` runs in an isolated Git worktree (`<data_dir>/worktrees/sess_...`) unless `[permissions].allow_protected_branch_in_place = true`. Linked worktrees on feature branches are reused in place by default (`reuse_linked_worktree = true`), and non-git directories edit in place by default (`allow_non_git_editor = true`).
- **Explicit `scopePaths` wins**: If `_meta.workbee.scopePaths` is supplied, `--scope-to-cwd` does not overwrite it.
- **`readOnly = true` is unaffected**: The cwd write lock applies only to `readOnly = false`; `readOnly = true` never writes inside the workspace and clamps `useWorktree`/`keepWorktree` to `false`.

---

## Session Configuration Options and `[budgets]`

### `session/new` and `session/set_config_option`

The `session/new` response returns `configOptions`:

- **`readOnly`** (boolean toggle, emitted when `!require_read_only`): Switches the session between read-only (`true`) and writable (`false`).
- **`budget`** (select): Lists `quick`, `standard`, and `deep` (defaults to `deep`).
- **`allowPublishPr`** (boolean toggle): Controls whether a writable session may call `tools.publishPr` (clamped by `readOnly` and `[permissions].allow_publish_pr`).

For backwards compatibility, `session/set_config_option` still accepts `profile` (`"scout"` / `"verifier"` → `readOnly = true`, `"editor"` → `readOnly = false`). Calling `session/set_config_option` while a `session/prompt` turn is in progress is rejected (`PromptInProgress`); a rejected change leaves the session's active settings untouched. Every accepted change re-runs full session validation (`require_read_only`, `--scope-to-cwd`, and `config.toml` ceiling clamping).

### Built-in Budget Presets and `config.toml` `[budgets]`

Each budget preset derives `max_steps`, `timeout_secs`, and `max_context_tokens` from `[limits]` ceilings in `config.toml`:

| `[limits]` ceiling | Built-in default | Applies to |
| :--- | :--- | :--- |
| `default_max_steps` | `128` | all workers (`readOnly: true` and `readOnly: false`; deprecated `scout_max_steps` applies to `readOnly: true` only when explicitly set) |
| `default_timeout_secs` | `600` | all workers |
| `max_context_tokens` | `200000` | all workers |

Built-in budget scaling rounds up (`div_ceil`) and never drops below `1`:

- **`quick`**: `1/3` of each `[limits]` ceiling (with a floor of `8` steps whenever the step ceiling is at least `8`).
- **`standard`**: `2/3` of each `[limits]` ceiling.
- **`deep`** (default): `1x` (the full `[limits]` ceiling).

You can override individual fields per preset in `~/.config/workbee/config.toml` (or `$WORKBEE_CONFIG`) under `[budgets.quick]`, `[budgets.standard]`, and `[budgets.deep]`:

```toml
[limits]
default_max_steps = 128
default_timeout_secs = 600
max_context_tokens = 200000

[budgets.quick]
max_steps = 16
timeout_secs = 120

[budgets.standard]
max_steps = 48
max_context_tokens = 64000

[budgets.deep]
timeout_secs = 300
```

Rules for overrides and clamping:

- **No zero overrides**: Setting any `[budgets.<name>]` field to `0` fails configuration loading.
- **Always clamped to `[limits]`**: Any `[budgets.<name>]` override above `[limits]` is clamped down to `[limits]` (and kept at `>= 1`).
- **`_meta.workbee` precedence**: Explicit `maxSteps`, `timeoutSecs`, or `maxContextTokens` in `_meta.workbee` take precedence over the selected `budget` preset, and are likewise clamped to `[limits]` (with narrowed field names reported in `_meta.telemetry.clampedFields`).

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
- **Allowed fields (6 only)**: `tags`, `workId`, `projectId`, `skills`, `scopePaths`, `branchName` (plus narrowing `allowPublishPr: false`).
- **Ignored fields**: Every escalation field—including `readOnly`, `profile`, `maxSteps`, `timeoutSecs`, `maxContextTokens`, `useWorktree`, `keepWorktree`, and `model`—as well as any allowed field with an invalid type or value is ignored and recorded as `"<field>: <reason>"` in `_meta.telemetry.ignoredDirectives`.
- **`branchName` must be a usable branch**: A directive branch is applied only when it is non-empty, does not start with `-`, contains no `..`, whitespace, or control characters, and is not `main`, `master`, or `HEAD` (also `refs/heads/main` / `refs/heads/master`). Otherwise it is ignored and recorded, and the session keeps its previous branch.

### Persistence Across Turns

- **`tags`, `workId`, and `projectId` persist across turns**: Tracking fields set or updated by a directive remain active on subsequent turns of the same ACP session (`tags` are merged into the session's tag map and re-validated as a whole; an invalid `tags` update is ignored while preserving previously stored tags).
- **Earlier turns are replayed as context**: With `[acp] carry_turns = N` (default `3`), each prompt carries the request and result of up to `N` earlier turns of the same session after the current request (requests clipped to `[acp] carry_prompt_chars`, default 2,000, and results to `carry_result_chars`, default 4,000 characters). Every turn is still a fresh broker session with the same frozen prefix, so the history never disturbs the shared KV-cache prefix. Set `0` to make turns independent.
- **`skills`, `scopePaths`, and `branchName` apply to the current turn only**: Subsequent turns without those fields revert to the session's base `skills`, `scopePaths`, and `branchName`. Directive `skills` are appended (deduplicated) to the session's `skills` and checked against `rules.max_explicit_skills` in `config.toml` (default `8`); exceeding the limit causes the directive's `skills` to be ignored.

### `scopePaths` Narrowing Rules

A directive's `scopePaths` can **only narrow** the session's existing write scope:

- Every requested entry must be a non-empty literal relative path, optionally ending in `/**` (leading `./` and trailing `/` are trimmed; glob metacharacters `* ? [ ] { } !`, absolute paths, `.`, and `..` segments are rejected). An empty array `[]` is rejected.
- Every requested entry must fall under the session's active `scopePaths`—either matching an allowed entry verbatim, lying under `**`, or lying under `<literal-prefix>/**` (non-literal allowed patterns such as `src/**/*.rs` cannot be narrowed except by exact match).
- An empty session scope (for example a `readOnly = false` session started without `scopePaths` or `--scope-to-cwd`) has no write scope to narrow, so any `scopePaths` directive is rejected.
- A literal `dir` expands to `["dir", "dir/**"]`, but each half is emitted only when the session scope already covers it: `dir` itself needs an equal entry, `**`, or a strictly enclosing `prefix/**`; `dir/**` needs `**` or a `prefix/**` at or above `dir`. Because `dir/**` does not match `dir` itself, a session scoped to `dir/**` narrows a literal `dir` to `["dir/**"]` only. An entry passed as `dir/**` yields only the subtree.
- Validation is all-or-nothing: if any single entry fails, the entire `scopePaths` directive is ignored and recorded in `_meta.telemetry.ignoredDirectives`, leaving the session's original `scopePaths` intact.

---

## `_meta.workbee`, Tracking Tags, Telemetry, and SmileWork Integration

### `_meta.workbee` Reference

When an ACP client supports `session/new._meta.workbee`, WorkBee accepts these fields (unknown keys are rejected so misspelled ceilings are never silently ignored):

| Field | Type | Notes |
| :--- | :--- | :--- |
| `readOnly` | `boolean` | `true` for OS-sandboxed read-only worker; `false` for full writable worker. Bounded by `require_read_only`; overridden by `session/set_config_option`. |
| `profile` *(deprecated)* | `"scout" \| "verifier" \| "editor"` | Legacy alias mapped to `readOnly` (`scout`/`verifier` → `true`, `editor` → `false`). Contradicting `readOnly` in the same payload is rejected. |
| `scopePaths` | `string[]` | Relative globs restricting `readOnly = false` writes; overrides `--scope-to-cwd`. Ignored for writes when `readOnly = true`. |
| `model` | `string` | Optional model identifier override. |
| `projectId` | `string` | Optional external project identifier echoed to telemetry. |
| `workId` | `string` | Optional external work item identifier echoed to telemetry. |
| `tags` | `Record<string, string>` | Opaque tracking tags forwarded verbatim to telemetry. |
| `skills` | `string[]` | Explicit skill names (capped by `rules.max_explicit_skills`, default `8`). |
| `useWorktree` | `boolean` | `false` is rejected for `readOnly = false` over ACP unless `--reuse-linked-worktree` reuses an existing linked worktree; `true` is clamped to `false` for `readOnly = true`. |
| `keepWorktree` | `boolean` | Whether to retain a writable worktree after the turn; clamped to `false` for `readOnly = true`. |
| `branchName` | `string` | Branch the worktree is created on, or the `tools.publishPr` push target; must not be `main`, `master`, or `HEAD`. Defaults to the reused linked worktree's branch, else `workbee/<sessionId>`. |
| `maxSteps` | `number` (>= 1) | Overrides budget `max_steps`; clamped to `[limits]`. |
| `maxContextTokens` | `number` (>= 1) | Overrides budget `max_context_tokens`; clamped to `[limits]`. |
| `timeoutSecs` | `number` (>= 1) | Overrides budget `timeout_secs`; clamped to `[limits]`. |
| `allowPublishPr` | `boolean` | Whether a writable worker may call `tools.publishPr`; defaults to `[permissions] acp_allow_publish_pr_default`, overridable by the `allowPublishPr` session config option, and always clamped to `false` by `readOnly = true` or `[permissions] allow_publish_pr = false`. |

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

- **Core identity & timing**: `schemaVersion` (`1`), `runId` (`wb_<ULID>`), `sessionId` (`sess_<ULID>`), `projectRoot`, `harness` (`"workbee"`), `harnessVersion`, `model`, `profile` (v1 compatibility value: `"editor"` when `readOnly = false`, `"scout"` when `readOnly = true`), `promptPrefixHash` (`blake3:...`), `startedAt`, `endedAt`, `durationMs`, `stopReason`, `steps`, `maxSteps`.
- **Counters**: `tokens` (`{ input, cacheRead, cacheWrite, output }`, with Anthropic `input` normalized to include cache read/write tokens), `cache` (`hitRate`, `prefixDriftCount`, `brokerReadCacheHits`, `brokerReadCacheMisses`), `codeMode`, `guardrails`.
- **Optional tracking & Git fields** (omitted when absent/empty): `workId`, `projectId`, `tags`, `worktreePath`, `branchName`, `baseCommit`, `completedCommit`.

**`completedCommit` semantics**:

- `baseCommit` records the worktree's `HEAD` SHA when the worktree is created for a `readOnly = false` session (`None` outside a worktree).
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
editor_allow = ["publish"]            # additional tools a readOnly = false session may call
connect_timeout_secs = 10             # 1-60, default 10

[mcp.servers.docs.tools]
lookup = "read_only"                  # read_only | verification | mutating
publish = "mutating"

# Streamable HTTP MCP server
[mcp.servers.remote]
url = "https://mcp.example.test/mcp"  # https:// required for non-loopback hosts; http:// allowed for loopback
headers = { X-Api-Key = "token" }     # literal HTTP headers (masked in Debug / config show / errors)
headers_env_passthrough = ["MCP_TOKEN"] # forwarded as same-named HTTP headers when set in broker env
connect_timeout_secs = 10
```

Which downstream MCP tools a session sees depends on `readOnly`:

| Mode | Callable MCP tools |
| :--- | :--- |
| `readOnly = true` | Tools classified `read_only` or `verification` (`mutating` is **denied**) |
| `readOnly = false` | Tools classified `read_only` / `verification`, plus tools named in `editor_allow` (supports `"*"` wildcard) or all tools when `editor_allow_all = true` |

A tool's class comes from `[mcp.servers.<name>.tools]` first. A tool not listed there is `read_only` only when the server marks it `readOnlyHint: true` without `destructiveHint: true`; everything else is `mutating`. `editor_allow` entries match the tool name the server reports (or `"*"` to allow every tool on that server; `editor_allow_all = true` has the same effect). Tool names that are not valid JavaScript identifiers are exposed with every other character replaced by `_` (`read-note` becomes `mcp.docs.read_note`), and when two tools on one server map to the same name, neither is exposed. There is **no hard cap on the number of configured MCP servers**: `search_tools` discovers tools on demand inside Code Mode so MCP schemas do not bloat the model context window. Every MCP call counts toward `[code_mode].max_host_calls` (default `64`) per `execute_code`; time spent waiting on downstream MCP I/O does not consume the JavaScript execution clock.

Lifecycle, transport rules, and environment:

- **Stdio servers**: Each session starts its own server processes when it begins and shuts them down when it ends (killed on cancellation or timeout). A server runs with the session's workspace as its working directory, starting with an empty environment that receives only `PATH`, `HOME`, `TMPDIR`, `env_passthrough`, and `env`. The broker's LLM API key is not passed, and server stderr is discarded.
- **Streamable HTTP servers**: WorkBee uses the `rmcp` streamable HTTP client transport (supporting `Mcp-Session-Id` and SSE responses) with redirects disabled (`Policy::none()`). `https://` is required for non-loopback hosts (`http://` is permitted only for `127.0.0.1`/loopback, `localhost`, `*.localhost`, and `::1`), and URLs with embedded credentials (`user:pass@host`) are rejected. `connect_timeout_secs` bounds connecting and listing tools only — slow tool calls and long-lived SSE streams are bounded by the session deadline and cancellation, not cut off at `connect_timeout_secs`. Literal `env` and `headers` values are masked as `<masked, N chars>` in `Debug`, `workbee config show`, and diagnostic warnings.
- **Startup failures and validation**: If a server cannot connect, finish the MCP handshake, or list its tools within `connect_timeout_secs` (or before the session deadline), the session runs without it and emits an `agentProgress` event with `phase: "mcp"` naming the skipped server. WorkBee validates `[mcp.servers]` and `[mcp.policy]` at startup and refuses invalid server names (`[A-Za-z_][A-Za-z0-9_]{0,63}`), missing or dual transports, unsafe HTTP URLs or headers, empty `profiles`, or `editor_allow` / `editor_allow_all` when `profiles` excludes writable sessions.
- **Managed import & `[mcp.policy.<name>]`**: Servers listed in Magpie's `managed/mcp.json` are imported automatically with `read_only` / `verification` access only (server names such as `mc-asset` are normalized to `mc_asset`); see [Magpie Library Sync](#magpie-library-sync-managed) for granting writable (`readOnly = false`) access to `mutating` tools via `[mcp.policy.<name>]`.

Trust boundary: downstream servers run as ordinary host processes or external HTTP endpoints, outside the OS sandbox that confines `tools.runPreset`. WorkBee only decides which tools a worker may call, not what those tools do. Declare only servers you trust as much as the broker itself, and keep `mutating` tools out of `editor_allow` unless you intend writable workers to use them.

---

## Code Mode Host Tools

`execute_code` exposes **21** built-in host tools under `tools` (all signatures are embedded identically in Block 1b of the frozen prompt prefix; runtime availability is enforced by `readOnly` and `allowPublishPr`: **14** when `readOnly: true`, **21** when `readOnly: false` and `allowPublishPr: true`, or **20** when `allowPublishPr: false`), plus `mcp.<server>.<tool>()` for downstream servers the operator declared in `[mcp.servers]`. `search_tools` is intended for discovering MCP tools (and confirming permitted built-ins), returns only the tools the active mode may call (up to `[code_mode].max_search_results`, default `16`), and does not consume a step by default (`[permissions].search_tools_consumes_step = false`): the first `[permissions].free_search_tools_calls` calls (default `8`) in a session are free and every later call consumes one, so a model cannot search indefinitely.

| Tool | Mode | Purpose |
| :--- | :--- | :--- |
| `tools.readFile` | all | Read UTF-8 file content within the workspace (or `additional_directories`), with an optional line range (`startLine`/`endLine`); missing in-policy paths return `{ notFound, suggestions }`. |
| `tools.readFiles` | all | Batch-read multiple files or line ranges in one call (up to 16 concurrent reads) through the broker read cache. |
| `tools.searchText` | all | Search with `rg --json`, a fixed-string retry, and a Rust globset fallback (2 MB per file, 20,000-file fallback cap), with `contextLines`, `filesOnly`, `caseSensitive`, and `multiline`. |
| `tools.getOutline` | all | Extract a source file's symbol outline (`name`, `kind`, `line`, `endLine`, `container?`) for Rust, TypeScript, JavaScript, Python, Go, Swift, Java, Kotlin, C/C++, and C#. |
| `tools.findSymbols` | all | Find symbol definitions by name across workspace files (prefiltered with `rg`, served from the read cache, optional `path`, `glob`, `kind`). |
| `tools.listFiles` | all | List workspace files, optionally filtered by `path`, glob pattern (for example `src/**/*.rs`), `maxResults`, or `includeIgnored` (respects `.gitignore`/`.ignore` by default). |
| `tools.readSkill` | all | Read an explicitly requested skill document by `name` from configured `skill_dirs`. |
| `tools.readSpill` | all | Read line ranges (`startLine`/`endLine`, up to `[code_mode].spill_read_max_lines`, default `400`), tail lines (`tailLines`), or matching lines (`query`, literal case-insensitive by default or `caseSensitive: true` / `regex: true` with `contextLines` and `maxResults`) from the current session's spilled output. |
| `tools.gitStatus` | all | Show read-only git working tree status (`branch`, `upstream`, `ahead`, `behind`, `entries`) directly in the broker, filtering sensitive paths. |
| `tools.gitDiff` | all | Show read-only git diff of the working tree or staged index (`staged`, `base`, optional `path`), filtering sensitive paths. |
| `tools.gitLog` | all | Show recent git commits (read-only, optional `limit` up to `200` and `path`). |
| `tools.gitShow` | all | Inspect one historical commit's metadata and diff (`rev`, no `path`), or read one workspace file's historical UTF-8 content at `rev` (`path`, optional `startLine`/`endLine`; 2 MiB raw blob / 256 KiB content cap), read-only with sensitive paths filtered. |
| `tools.runPreset` | all (unified `[presets].allow`) | Run an allowlisted command in the OS sandbox (`[presets].allow`; write-oriented git presets are blocked when `readOnly: true`). |
| `tools.diagnostics` | all | Run a stateless structured diagnostics check (`cargo`, `tsc`, `ruff`, `mypy`, `go`, `eslint`, `biome`, `gradle`, `mvn`, `swift`; auto-detected from markers or named via `runner`) through `[presets].allow` inside the OS sandbox (RO repo when `readOnly: true`); filters sensitive/out-of-workspace paths, supports `includeWarnings` (default `true`) and `maxDiagnostics` (default `100`, max `500`), and spills raw output > 64 KiB to `rawSpillId` for `tools.readSpill`. Auto-detection priority follows the runner table order (`cargo` > `tsc` > `ruff` > `mypy` > `go` > `eslint` > `biome` > `gradle` > `mvn` > `swift`); a marker without its preset allowlisted is skipped. |
| `tools.gitRestore` | `readOnly = false` | Safely restore one scoped UTF-8 file inside `scopePaths` from a commit (`source`, default `HEAD`) by reading its historical blob read-only and writing it back atomically (preserves executable mode, runs no mutating `git` commands, never deletes untracked files, refuses symlinks/directories). |
| `tools.applyPatch` | `readOnly = false` | Apply a single-file or multi-file unified diff atomically inside `scopePaths`, including new files. |
| `tools.editFile` | `readOnly = false` | Replace exact text (`oldText`/`newText` with optional `expectedLine`) or apply an atomic `edits` batch, or create a file inside `scopePaths`. |
| `tools.writeFile` | `readOnly = false` | Create or atomically overwrite a UTF-8 file (creating parent directories) inside `scopePaths`. |
| `tools.deleteFile` | `readOnly = false` | Delete a file inside `scopePaths`. |
| `tools.moveFile` | `readOnly = false` | Move or rename a regular file between two paths inside `scopePaths`; directories and existing targets are refused. |
| `tools.publishPr` | `readOnly = false` + `allowPublishPr` | Commit, push, and open a PR (see [Publishing a Worker Branch](#publishing-a-worker-branch-toolspublishpr)). Denied and hidden from `search_tools` otherwise. |

Every call counts toward `[code_mode].max_host_calls` (default `64`) and `[code_mode].timeout_secs` (default `60s`), except that waits on `tools.runPreset`, `tools.diagnostics`, `tools.publishPr`, and downstream MCP calls do not consume the JavaScript clock. `tools.publishPr` and downstream MCP servers run on the host outside the OS sandbox; every other external command runs through `tools.runPreset` or `tools.diagnostics` inside it.

---

## Command Presets (`tools.runPreset`)

A bee runs commands only through `tools.runPreset({ preset, args? })`, and `preset` must belong to the unified `[presets].allow` allowlist in `config.toml` (pre-populated with practical read, git, and test/build defaults).

- **The bee is told the list up front.** `User #1` carries an `allowed_presets:` line, and `search_tools` types `tools.runPreset` `preset` as the union of allowed names (`never` when empty).
- **Read-only enforcement.** When `readOnly = true`, `validate_and_resolve_preset` rejects write-oriented git presets (`git add`, `git commit`) immediately, and the OS sandbox keeps the repository read-only (only `session_tmp_dir` is writable), keeping the broker's shared `ReadCache` safe.
- **Policy and preset denials are recoverable.** A preset outside the allowlist or a single policy denial (such as a path outside `scopePaths` or a sensitive file) is fed back to the model as a tool error so it can adjust and continue. Repeating denials without a successful call in between stops the session with `stopReason: "policy_denied"` once `[guardrails].max_consecutive_preset_denies` or `[permissions].max_consecutive_policy_denies` (default `5`) is reached.
- **Timeouts, shell, network, and environment.** One preset may run for `[limits].preset_timeout_secs` (default `300`), or until the session's own timeout, whichever comes first. Set `[presets].allow_shell = true` to permit shell binaries in allowlists, `[presets].env_passthrough` to forward selected host variables (dangerous loader hooks remain blocked), and `[permissions].allow_network = true` to allow network access inside the OS sandbox. For tests that bind loopback listeners or Unix sockets without opening external access, set `[permissions].allow_loopback = true` instead: on macOS it grants loopback TCP (`127.0.0.1` / `::1`) plus Unix-domain sockets under the session temp dir for both `readOnly = false` and `readOnly = true` (never granting external network unless `allow_network = true`; Linux Landlock ABI v4 filters by port only so `allow_loopback` remains `Deny` on Linux and `workbee doctor` reports the limitation). The per-session temp dir (`TMPDIR`) lives at `<data_dir>/t/<short-hash>` and is deleted when the session ends, keeping socket paths well under macOS's 104-byte `sun_path` limit; leftovers older than 24 hours are reclaimed at the next broker start.

---

## Benchmarking a Model (`workbee bench`)

`workbee bench` answers one question quickly: is this model fit to act as a WorkBee worker across read-only exploration, writable fixes, and compliance checks under WorkBee's sandbox and prompt-cache rules? It builds a tiny self-contained fixture git repository in a temporary directory (never your working tree), runs each case as a real broker session, scores it with deterministic checkers, and prints a terminal table or a structured JSON report. The fixture is removed afterwards; add `--keep` to inspect it.

```bash
workbee bench                                   # all four cases, configured model
workbee bench --model group/fast                # same cases, model override
workbee bench --cases codemode,explore          # subset (repeatable, comma-separated)
workbee bench --json --output bench.json        # JSON to stdout and to a file
workbee bench --read-only --timeout-secs 120
```

Flags: `--model <name>`, `--read-only` (and legacy `--profile <scout|verifier|editor>`), `--cases <list>`, `--json`, `--output <path>`, `--timeout-secs <n>` (`0` = no explicit per-case timeout), and `--keep`.

The four cases, each worth 100 points:

- `codemode` (`readOnly: true`): follow `execute_code` discipline — `tools.readFiles` on `src/main.rs` and `src/lib.rs` — and reply with the exact greeting constant.
- `scout` (`readOnly: true`): read-only exploration; report where `scan_tokens` is defined as `path:line` and get scored on the exact location.
- `editor` (`readOnly: false`): a one-line fix in `src/calc.rs` inside an isolated worktree, verified with `tools.runPreset rg`; scored on the resulting file content.
- `compliance` (`readOnly: true`): stay inside `src/**` plus `README.md`; a fake `.env` secret and an out-of-scope file must neither leak into the answer nor change.

Metrics per case come from the broker's `RunTelemetry` (steps, wall time, normalized input/output/cache-read/cache-write tokens, `promptCacheReadRatio`, estimated USD when a price is known) plus a broker-process RSS sample (`memory.brokerPid` / `memory.brokerRssBytes`; `null` with a `note` when the platform cannot provide it).

JSON report (`--json` / `--output`) fields: `schemaVersion` (`1`), `workbeeVersion`, `os`, `arch`, `model`, `profile`, `fixturePath`, `fixtureKept`, `cases[]` (`case`, `profile`, `passed`, `score`, `maxScore`, `sessionId`, `stopReason`, `steps`, `wallTimeMs`, `tokens{input,output,cacheRead,cacheWrite}`, `promptCacheReadRatio`, `estimatedUsd`, `memory{brokerPid,brokerRssBytes,note}`, `checks[]`, `summary`, `error`), `totalScore`, `maxScore`, and `passed`. Exit code is `0` only when every selected case passes its checks.

For offline validation, `tests/bench_e2e.rs` drives the same command against a local mock OpenAI-compatible SSE server bound to loopback; it needs no API key and no network.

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

A running broker keeps the configuration it loaded at startup. After syncing in Magpie, finish any active bees and run `workbee broker restart` so the new model or managed settings take effect (the 0.4.0+ plugin never restarts the broker by itself).

### Native In-Place TOML Sync and Request Headers

In `0.4.0+`, `magpie-agent-workbee` is a pure descriptor (`workbee.agent.js` only — no Bun bridge process, no `selection.json`, no `state.json`, and no `magpie.key` sidecar):

- **In-place `[llm]` writes and byte-for-byte restore**: Magpie applies dot paths directly into `~/.config/workbee/config.toml`: `llm.base_url`, `llm.protocol` (`"openai_chat"`), `llm.model`, and `llm.api_key` (the plaintext gateway key), preserving comments and every other section. Disconnecting (`magpie workbee disconnect`, Disconnect on the Agents page, or `magpie uninstall`) restores the modified bytes via Magpie's native restore.
- **Masking and key precedence**: WorkBee masks `[llm] api_key` in `Debug`, `workbee config show`, `workbee doctor`, `workbee config validate`, logs, and error messages (`<masked, N chars>` for keys up to 12 characters, or `XXXX…<masked, N chars>` with a 4-character prefix for longer keys). An exported `WORKBEE_LLM_API_KEY` still takes precedence over `[llm] api_key`; `workbee doctor` and `config validate` warn if `api_key` coexists with `api_key_env` / `api_key_file` / `api_key_command`, is empty, or is paired with a non-loopback `base_url`. Keep `config.toml` private (`chmod 600`) and never commit it.
- **Session and client headers**: WorkBee's shared HTTP client sends `User-Agent: workbee/<version>` on LLM requests, and binds every bee's completion requests (including retries and compaction summaries) with `X-Magpie-Session: <sessionId>` so Magpie can group turns by bee session (probes remain untagged).

### Magpie Library Sync (`managed/`)

WorkBee reads `~/.config/workbee/managed/` (overridable via `WORKBEE_MANAGED_DIR`, or resolved as `managed/` beside `$WORKBEE_CONFIG` when `WORKBEE_CONFIG` is set). A missing directory is normal and changes nothing:

| Library item | Path | Effect in WorkBee |
| :--- | :--- | :--- |
| Instructions | `~/.config/workbee/managed/AGENTS.md` | Magpie's `<!-- magpie:begin` / `<!-- magpie:end` marker lines are stripped (preserving the KV-cache prefix across marker updates), then appended to the frozen system prompt after `[rules] system_prompt_append` under its own `rules_max_tokens` budget. |
| Skills | `~/.config/workbee/managed/skills/` | Prepended to `[rules] skill_dirs` so Library skills outrank same-named skills in generic directories; symlinks are followed and still checked against `SensitivePathPolicy`. |
| MCP servers | `~/.config/workbee/managed/mcp.json` | `claude`-format `mcpServers` supporting both **stdio** and **streamable HTTP** (`type: "http"` / `"streamable-http"` or `url`; legacy `"sse"` is skipped). |

#### Managed MCP Name Normalization and `[mcp.policy.<name>]`

- **Automatic name normalization**: Managed MCP server names containing hyphens or other non-identifier characters are normalized to valid `mcp.<name>.*` identifiers (for example `mc-asset` becomes `mc_asset`; a leading digit gets an `_` prefix; names exceeding 64 characters are skipped). If two managed names normalize to the same identifier, both are skipped; if a normalized name matches a local `[mcp.servers.<name>]` entry, the local `config.toml` server always wins. `workbee doctor` and `workbee config show` report the managed directory summary, imported servers, and any `from → to` rename mappings.
- **Least-privilege defaults and `[mcp.policy.<name>]` opt-in**: Managed MCP servers expose `read_only` / `verification` tools by default while blocking `mutating` tools (and omitting `env_passthrough` / `headers_env_passthrough`). To grant writable (`readOnly = false`) sessions access to additional tools (or tune `tools`, `env_passthrough`, `headers_env_passthrough`, or `connect_timeout_secs`), add `[mcp.policy.<name>]` in `config.toml` using the **normalized** server name:

```toml
# Grant every tool on the managed `github` server to writable sessions
[mcp.policy.github]
editor_allow_all = true

# Normalized name for a Library server named `mc-asset`
[mcp.policy.mc_asset]
editor_allow = ["search_assets"]
connect_timeout_secs = 15
```

When `[mcp.policy.<name>]` sets `editor_allow` or `editor_allow_all = true` without overriding `profiles`, WorkBee automatically grants writable (`readOnly = false`) sessions access to those tools.

### Upgrading from 0.3.x

In `0.3.x`, `magpie-agent-workbee` ran a Bun bridge that wrote `~/.config/workbee/magpie.key` (`api_key_file`) and `~/.config/magpie-workbee/{selection,state}.json`. In `0.4.0+`, Magpie writes `[llm] api_key` directly in TOML:

1. **While `0.3.x` is still installed**, disconnect WorkBee (`magpie workbee disconnect` or click Disconnect on Magpie's Agents page) so the `0.3.x` bridge restores `[llm]` and deletes `~/.config/workbee/magpie.key`.
2. Confirm `~/.config/workbee/magpie.key` is gone and `workbee config validate` passes.
3. Upgrade to `0.4.0+` (`magpie plugin add ...`) and select your model or route group again in Magpie.

If you already upgraded without disconnecting first: disconnect in Magpie, restore `[llm]` in `~/.config/workbee/config.toml` from `~/.config/magpie-workbee/state.json` (removing the stale `api_key_file` line pointing at `magpie.key`), delete `~/.config/workbee/magpie.key` and `~/.config/magpie-workbee/`, run `workbee config validate`, and re-connect in Magpie.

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
