# Changelog

## Unreleased

### Added

- **AIMD concurrency, live USD budgets, and batch braking.** LLM attempts are paced per (endpoint, key fingerprint, model) bucket: a 429/529 halves the bucket's window once per rate-limit wave and shares its `Retry-After` cooldown, successes raise it linearly back towards `max_io_concurrency`, and a cooling bucket waits without holding an I/O permit so other buckets keep sending (`workbee status` reports each bucket's window and cooldown). Every turn is charged to a session/batch/UTC-day ledger as soon as its usage arrives, with optional `[limits] session_usd_budget`, `batch_usd_budget` and `daily_usd_budget` ceilings that trigger the existing wrap-up before cancelling after a grace period, and a dated built-in price table (`[llm] builtin_pricing`) when no `[llm.pricing]` is set. `bee_spawn` returns a `batchId`, `bee_cancel` accepts `batchIds`, `workbee cancel --batch` and the status TUI can brake a whole batch, and `workbee status`/`ps`/`--json` report per-bee and per-batch spend plus AIMD window state.
- **WSL2 support on Windows, guarded by doctor and CI.** Native Windows builds are not published yet; Windows users run WorkBee inside WSL2. `workbee doctor` now starts with a `platform` check: WSL1 is a blocking failure with `wsl --set-version <distro> 2` upgrade guidance (no namespaces, so Landlock cannot run), WSL2 passes, and a data directory or working directory under `/mnt/<drive>/` warns about slow 9P file I/O. CI gains a `windows-check` job that runs `cargo check` for the platform-independent crates (`workbee-core`, `workbee-codemode`) on `windows-latest` so new Unix-only assumptions fail review instead of landing silently.


### Changed

- **Built-in tools are described before the first turn.** The frozen prompt prefix now carries a profile-filtered block of every permitted built-in signature, so the model calls `tools.readFile` and friends directly instead of spending a turn on `search_tools`, which is now documented as MCP-only discovery; signatures name the key result fields instead of `Promise<any>`, the search schema states the real 16-hit cap, and `search_tools` matching normalizes punctuation, stems English suffixes and falls back to ranked partial matches instead of returning nothing. `execute_code` also gains a `console` shim (`log`/`info`/`warn`/`error`/`debug`) whose output is appended to the result (unchanged when unused, logs alone when the script returned `undefined`, a `[console logs]` block otherwise) and readable errors for `require`, `process`, `fs`, `Deno` and `Bun` that name the `tools.*` replacement. Read tools answer a missing in-policy path with `{ notFound, suggestions }` from the nearest existing directory (never for a policy-denied or sensitive path, and suggestions skip sensitive entries and symlinks), `editFile`/`applyPatch`/`writeFile` return each change's `startLine`/`endLine` with bounded before/changed/after snippets, `readFiles` keeps at most 16 file reads in flight, and `runPreset` resolves the executable on `PATH` before sandboxing so a missing tool is one clear error naming the preset and program on every platform (`workbee doctor` warns about allowlisted presets whose executable is absent).
- **`workbee status` draws the swarm as a diagram.** The interactive view now opens with the WorkBee mascot (colored half-block cells) beside the version and broker state, and shows callers, work items and bees as boxes joined by arrows, laid out left to right with a queued → running → done census on top. Each bee box shows its profile, state, steps, elapsed time and session id tail; the selected box is drawn heavy and the diagram scrolls to keep it in view.

### Fixed

- **Retry backoff no longer holds an I/O slot.** The broker takes its I/O permit per HTTP attempt and releases it before any retry wait, so a bee sleeping on `Retry-After` (or a 5xx backoff) no longer blocks the rest of the swarm from `max_io_concurrency`; the permit of a successful attempt is still held while its response streams. The stall wrap-up request now goes through the same pool instead of bypassing it, its wait is bounded by the wrap-up timeout and cancelled with the session, and the compaction hand-off request follows the same per-attempt rule.
- **A harness tearing down one client no longer kills the shared broker.** `ProcessSpawner` now starts `workbee --broker` in its own process group (`process_group(0)` on Unix) instead of leaving it inside the spawning client's group, so the `kill(-pgid, SIGTERM)` a harness issues when a client scope ends takes down only that client. Previously one workbee finishing could stop the broker and fail every other client's prompt with an unattributed `Internal error`. The daemon also ignores `SIGHUP`, so closing the terminal that launched a client leaves it serving, and it still exits on `SIGTERM`/`SIGINT`, on `workbee broker stop`, or after `[broker] idle_timeout_secs` (default `300`). The fix is Unix-only; the Windows process-tree case is unchanged.
- **A broker that stops mid-turn says why.** The ACP `session/prompt` error keeps the internal-error code but now carries the reason in its `message` (`WorkBee broker stopped (signal) while sess_… was running …`) instead of burying it in `data`, `workbee mcp` tool errors name the stop and point at `workbee broker start`, `workbee run` prints the same reason, and a half-closed socket mid-request is reported as a stopped broker rather than `I/O error at <broker socket>`. The broker's shutdown log line records the signal, the active session count, and the open connection count.
- **Unlimited step ceilings no longer read as zero.** A bee with `max_steps = 0` showed `3/0` in `workbee status`, `workbee ps`, the HTML page and `workbee inspect`; it now shows `3/∞` (and `3/∞ (unlimited)` in the TUI details). The wire format is unchanged: `maxSteps` is still `0` for unlimited.

## 0.2.0 - 2026-12-07

### Added

- **Multi-protocol LLM transport.** The broker's transport layer is split into one module per wire protocol: `openai_chat` (the default), `openai_responses`, `anthropic_messages`, and `google_gemini`, selectable per profile. Protocol options cover `reasoning_effort`, `thinking_budget_tokens`, `anthropic_version`/`anthropic_beta`, `prompt_cache_key`, and `prompt_cache_retention`, validated against the protocols in use. Streaming is native per protocol (function-call items with `cached_tokens`, `x-api-key` with `cache_control` breakpoints, thinking blocks with cache creation/read tokens, and `systemInstruction` with `functionDeclarations`, thought parts and cached content token counts). Probe and `workbee doctor` are protocol-aware, including endpoints that expose no model listing, and the generated config template documents the choice. The OpenAI Chat request body stays byte-identical when no new option is set.
- **Stall, step-budget, and context-ceiling controls.** `[limits]` and `[budgets.<name>].max_steps` accept unlimited step ceilings (`0` or `"unlimited"`) and the defaults rise to 96 (`scout`) / 128, with a one-shot wrap-up reminder once 15% (minimum 3 steps) of the budget remains and a reserved slice of the wall clock (capped at a quarter of the timeout) for the final summary turn. `[limits].stall_timeout_secs` (default `1800`, `0` disables) adds a session activity tracker and a watchdog that cancels only the in-flight I/O and ends the session with `StopReason::Stalled` after one short summary attempt. `max_context_tokens` no longer scales with the budget; it is set by `[llm.profiles.<profile>].max_context_tokens`, `--max-context-tokens`, or `WORKBEE_MAX_CONTEXT_TOKENS`, and budgets derive from the launch ceiling.
- **Code Mode batch reads, multi-edit, and cross-file patches.** `tools.readFiles` loads several files and line ranges in one host call, reading each distinct file once through the whole-file cache and slicing in memory, capped by the host call limit and checked by the same scope and sensitive-path policy as a single read. `tools.editFile` accepts an `edits` array with an optional `expectedLine` anchor, applies edits sequentially to the running text, and writes the file once only if every edit applies (the legacy `oldText`/`newText` arguments keep working). `tools.applyPatch` accepts a unified diff spanning several files: every target is validated before anything is written, all sections are applied in memory and staged to temp files before the renames commit, and a failing section leaves every file untouched.
- **Symbol outline, symbol search, and richer text search.** `tools.getOutline` parses Rust, TypeScript, JavaScript, Python, Go, and Swift with exact line ranges while ignoring comments and strings. `tools.findSymbols` ranks definition matches across files and serves both file text and query results from the read cache. `tools.searchText` gains `contextLines`, `filesOnly`, `caseSensitive`, and `multiline`, bounded by `maxResults` and an output byte budget.
- **Read-only git tools and a repeated-exploration guard.** `gitStatus`, `gitDiff`, and `gitLog` are broker-executed host tools that filter sensitive paths, reuse the read cache without ever invalidating it, and cap large output. `NoOpGuard` now tracks cross-turn exploration, so a model re-reading an overlapping range is hinted first and blocked only when it keeps looping.
- **`workbee inspect` and criterion benchmark suites.** `workbee inspect <sessionId> [--json]` prints a per-step transcript timeline (tool and model latency, output bytes, spill and compaction markers, estimated context) beside exact telemetry token, cache, spill, and compaction totals. Criterion benchmark suites cover QuickJS cold startup, warm execution, four parallel engines and tool search; whole-file `ReadCache` hits, per-file invalidation and query generations; and frozen prompt-prefix assembly, canonical bytes, rendering, and drift.
- **Cache-write billing and prompt-cache metrics.** `[llm.pricing]` gains `cache_write_per_mtok`, and uncached, cache-read, and cache-write input are billed separately, falling back to `input_per_mtok` when it is unset. `workbee usage` shows cache writes and the prompt-cache hit rate per row and in total, and ACP `usage_update` `_meta` carries `cacheReadTokens`, `cacheWriteTokens`, and `promptCacheHitRate`.

### Changed

- **Stable prompt prefix across commits and explicit cache breakpoints.** `head_sha` moves out of the frozen repo summary into the dynamic task tail, so a commit no longer evicts the provider prompt cache of the whole swarm, and a stable `prompt_cache_key` is derived from the frozen prefix hash and repository root (`prompt_cache_key_mode = auto|off`). Explicit `cache_control` breakpoints are gated by `cache_control_mode = off|auto|anthropic_ephemeral`, `PrefixHashGuard` hashes the serialized system turn plus the frozen tool schema so prefix drift is detected instead of self-compared, and ACP carried history is rendered oldest-first with the new request last so a follow-up prompt shares a byte prefix with the previous one.
- **Bounded preset output and a per-file read cache.** `runPreset` stdout and stderr go through the session spill guard (one shared directory, sequence, and count across `execute_code` and preset output), returning a head/tail preview plus spill ids readable through `tools.readSpill`, with the preview capped at 8 KiB so one huge single-line output cannot flood the context; the `[code_mode]` spill defaults are unified with the spill module constants (6 KiB threshold, 25 preview lines). Whole-file text is cached per `(workspace, canonical path)` validated by its `(mtime_ns, size)` stamp and sliced in memory, and a write invalidates only that file plus the workspace's query generation, so other files and worktrees stay warm. Read-only presets (`rg`, `git status`/`diff`/`log`/`branch`/`show`/`rev-parse`, `ls`, `cat`, `head`, `tail`, `wc`, `fd`) no longer invalidate anything, while `publishPr` keeps a full workspace drop.
- **Lower broker overhead: one HTTP pool, a frozen tool schema, and full-duplex IPC.** One `reqwest::Client` connection pool is reused across every session of an `AgentLoopRunner`, the tool schema is parsed once per session into `Arc<[Value]>` and borrowed each turn instead of cloned, and the `sysinfo` RAM probe runs on the blocking pool so a Tokio worker never blocks. `BrokerClient` is now id-matched full-duplex IPC that dispatches per-connection requests concurrently, so `get_status(wait)` no longer blocks cancel or event reads on the same socket.
- **Calibrated context fill and three-layer compaction.** Context fill is measured from the provider's reported input tokens for the previous turn plus an incremental estimate, so long non-ASCII conversations are no longer misjudged by a bytes/4 estimate. Compaction is progressive: stale tool output is pruned into recoverable stubs first, older turns are folded into a structured hand-off summary written by the model (with a deterministic fallback), and the rebuilt prefix is marked as the next cache breakpoint. `max_compactions` caps compaction only when non-zero, and a window that cannot be reclaimed ends with `StopReason::ContextExhausted` (one final report turn) instead of a provider error.
- **Pooled QuickJS sandbox workers.** `execute_code` reuses one long-lived worker thread per `CodeModeEngine` (a persistent current-thread runtime and `LocalSet`, spawned lazily on the first call and joined when the engine drops) instead of creating an OS thread and Tokio runtime per call. Every run still builds a fresh `AsyncRuntime`/`AsyncContext` with the memory-limit, stack-size, interrupt-handler, and host-call guardrails; abandoned jobs are cancelled promptly instead of occupying the worker until their own timeout, and a dead worker is respawned on the next submit. Steady-state per-call latency drops from ~157 µs to ~122 µs (release, trivial script, A/B/A measured).
- **Broker agent loop split into responsibility modules.** The monolithic `agent.rs` is now `agent/{mod,compaction,host_tools,preset_runner,publish_pr,telemetry_sink}.rs`, so each concern lives in its own file, with the unit tests moved next to the code they cover. Public API and runtime behaviour are unchanged.

### Fixed

- **The summary turn keeps the tool schema.** It used to withdraw the schema and send `"tools": []`, which several OpenAI-compatible gateways reject with HTTP 400 right when the model was supposed to report back. It now keeps the frozen schema with `tool_choice: "none"` and only falls back to a request without `tools` when the endpoint rejects the hint with a 4xx. A `max_steps` turn that produced a summary is reported as `end_turn` (`[acp].graceful_max_steps_as_end_turn = false` opts out), while `_meta.telemetry` keeps the precise reason.
- **Prompt-cache hit rate no longer reports the broker LRU.** `cache.hitRate` was the broker RAM LRU rate, making every record look like a cold prompt cache, and read-cache inserts rejected by the byte budget were silent. `hitRate` is now the prompt-cache read ratio (`cacheRead / input`), with `promptCacheReadRatio` alongside, while `brokerReadCacheHitRate` and `brokerReadCacheRejections` come from the session's own counters.
- **`searchText` fallback matches ripgrep.** The Rust fallback reports the complete lines a multiline match spans without rg-only fields, counts lines on the match haystack so Unicode case folding cannot shift them, and accepts a single file as the search root, with unit tests for its result shapes and cache behaviour.

## 0.1.7 - 2026-12-07

### Added

- **Structured broker IPC events for tool lifecycles, thoughts, and token usage.** `workbee-broker` emits additive `toolCallStarted`, `toolCallFinished`, `agentThought`, and `usageUpdate` events (camelCase, protocol version unchanged) with bounded argument/result previews (`MAX_PREVIEW_CHARS`) and provider reasoning extraction (`reasoning_content`, `reasoning`, `thinking`).
- **Full ACP v1 structured session updates for T3 Code and ACP clients.** `workbee-acp` maps tool lifecycle events to `SessionUpdate::ToolCall` / `SessionUpdate::ToolCallUpdate`, status lines, step progress, compaction, policy/loop-breaker notices, and model reasoning to newline-terminated `SessionUpdate::AgentThoughtChunk`, and token/context usage to `SessionUpdate::UsageUpdate`.

### Changed

- **Clean assistant message stream in ACP.** `SessionUpdate::AgentMessageChunk` is now reserved for the final `status.summary` and `editor_delivery_report`, while information-free progress noise (such as `llm_response: stream completed`) and redundant `tool_result` / `tool_error` text lines are dropped.

## 0.1.6 - 2026-12-07

### Added

- **`tools.writeFile`, `tools.deleteFile`, and `tools.moveFile` for `editor` sessions.** `writeFile` creates or overwrites a file (creating missing parent directories) inside `scopePaths`; `deleteFile` removes a file inside `scopePaths`; `moveFile` moves or renames a file between two paths inside `scopePaths`.
- **Configurable `[permissions]`, `[code_mode]`, `[guardrails]`, `[presets]`, and `[rules].system_prompt_append` in `config.toml`.**
  - `[permissions]` exposes `allow_non_git_editor` (`true`), `allow_in_place_editor` (`true`), `allow_protected_branch_in_place` (`false`), `reuse_linked_worktree` (`true`), `default_editor_scope_to_cwd` (`true`), `allow_network` (`false`), `extra_sensitive_patterns` (`[]`), `allow_sensitive_patterns` (`[]`), `max_consecutive_policy_denies` (`5`), `search_tools_consumes_step` (`false`), and `free_search_tools_calls` (`8`).
  - `[code_mode]` configures `memory_limit_mb` (`64`), `max_script_bytes` (`65536`), `max_host_calls` (`64`), `timeout_secs` (`60`), `max_search_results` (`16`), `spill_threshold_bytes` (`24576`), `spill_preview_lines` (`60`), and `spill_read_max_lines` (`400`).
  - `[guardrails]` configures `loop_breaker_threshold` (`4`), `noop_threshold` (`3`), `max_compactions` (`16`), and `max_consecutive_preset_denies` (`5`).
  - `[presets]` makes all three profiles (`scout`, `editor`, `verifier`) configurable with practical defaults (`scout` defaults to `["rg", "git status", "git diff", "git log", "ls", "cat", "head", "tail", "wc"]`), alongside `allow_shell` (`false`) and `env_passthrough` (`[]`).
  - `[rules].system_prompt_append` appends operator instructions to the frozen system prefix across all sessions.
- **ACP embedded resources, `systemPrompt`, and `additionalDirectories`.** `initialize` advertises `embeddedContext`, `systemPrompt`, and `additionalDirectories` capabilities. `session/prompt` renders embedded text resources and degrades binary or image blocks cleanly, while `session/new` injects `systemPrompt` into the dynamic task section (preserving the frozen KV-cache prefix) and canonicalizes existing `additionalDirectories` as extra read-only workspace roots.
- **Wildcard `editor_allow = ["*"]` and `editor_allow_all` for downstream MCP servers.** `[mcp.servers.<name>]` can allow every tool on a server for `editor` sessions, discovered on demand via Code Mode `search_tools`.
- **Non-atomic `bee_spawn` batches by default.** `bee_spawn` validates and spawns each task independently so valid tasks still run while invalid or rejected tasks return per-entry errors; passing `atomic: true` restores all-or-nothing rollback.
- **`[storage.retention].kept_worktree_ttl_mins` (default `1440`; `0` never reclaims).** `keepWorktree` is persisted as a `<sessionId>.keep` sidecar so kept worktrees survive broker restarts, while `stale_worktree_ttl_mins` (`60`) now reclaims unmarked leftover worktrees only. ACP hand-off messages display the configured retention TTL (or note that kept worktrees remain until manually removed when set to `0`).

### Changed

- **`editor` is now the primary mode across ACP, MCP, and CLI.** `[acp]` defaults to `default_profile = "editor"`, `scope_to_cwd = true`, `keep_worktree = true`, and `reuse_linked_worktree = true`; MCP `bee_spawn` defaults `profile` to `"editor"` and `keepWorktree` to `true` for isolated worktrees; `workbee run` defaults `--profile` to `editor`. Registering a strictly read-only agent remains supported via `--default-profile scout --max-profile scout`.
- **Higher default execution and concurrency ceilings.** `[limits]` raises `max_io_concurrency` (`20` → `32`), `max_exec_concurrency` (`3` → `8`), `default_max_steps` (`16` → `48`), `scout_max_steps` (`10` → `24`), and `default_timeout_secs` (`180` → `600`), and `[rules].max_explicit_skills` increases from `2` to `8`. Built-in `[budgets]` scaling shifts from `1/4` (`quick`) and `1/2` (`standard`) to `1/3` (with an 8-step floor when the ceiling allows) and `2/3`.
- **No hard cap on downstream MCP servers.** Removed the 8-server limit on `[mcp.servers]`; Code Mode `search_tools` keeps model context bounded by returning matching signatures on demand.
- **Flexible workspace and worktree handling for `editor` sessions.** Non-git directories can be edited in place (`allow_non_git_editor = true`), linked Git worktrees on feature branches are reused by default across both ACP and MCP (`reuse_linked_worktree = true`), newly `git init`ed repositories with an unborn `HEAD` use `git worktree add --orphan`, and protected branches (`main`/`master`) remain isolated in a worktree unless `allow_protected_branch_in_place = true`.
- **Recoverable policy denials and paused QuickJS clock on downstream MCP I/O.** Single policy denials (such as a path outside `scopePaths` or a sensitive-path block) return a tool error so the worker can adjust and continue; the session stops with `policy_denied` only after `[permissions].max_consecutive_policy_denies` (default `5`) consecutive denials. Downstream MCP calls pause the QuickJS execution timer while waiting on I/O, matching `tools.runPreset` and `tools.publishPr`.
- **Per-session ceiling on free `search_tools` calls.** `search_tools` remains free by default (`[permissions].search_tools_consumes_step = false`), but only the first `[permissions].free_search_tools_calls` (`8`) calls per session are free; subsequent calls consume one step each so a model cannot search indefinitely.
- **Immediate cleanup for untouched kept worktrees.** When a kept `editor` worktree ends with `HEAD` unmoved and a clean working tree, the broker removes it before publishing the final status and stops reporting its `worktreePath`.

### Fixed

- **Real glob matching in `tools.listFiles`.** Glob patterns such as `src/**/*.rs` now match relative paths via `globset` instead of falling back to plain substring matching.
- **In-place Git `editor` sessions run from the checkout root.** When editing in place from a repository subdirectory, the session sets its working root to `git rev-parse --show-toplevel` so repo-relative `scopePaths` (including the default `cwd` scope) match writes accurately.
- **Escaped `cwd` globs in `--scope-to-cwd`.** Subdirectory names containing glob metacharacters (for example Next.js `app/[id]`) are automatically escaped instead of producing broken write scopes.
- **Unborn `HEAD` and root-commit diff reporting in ACP delivery.** `collect_changes` inspects `git status` or root-commit diffs cleanly on newly initialized repositories, and session finalization clears stale `worktreePath` entries when a worktree was already removed during cancellation.

### Security

- **`find` removed from default `scout` presets and dangerous primaries blocked.** `find` is no longer in `[presets].scout` by default; when an operator adds `find` to a preset allowlist, `-exec`, `-execdir`, `-ok`, `-okdir`, `-delete`, `-fprint`, `-fprint0`, `-fprintf`, and `-fls` are rejected even when passed after `--`.
- **Consistent `SensitivePathPolicy` across `runPreset`, `searchText`, `listFiles`, and `additionalDirectories`.** Path-like arguments to `tools.runPreset` and results from `tools.searchText` / `tools.listFiles` (across both the workspace and any `additional_directories`) are filtered by the same `SensitivePathPolicy` as `tools.readFile`.
- **Workspace-relative matching for directory sensitive patterns.** `extra_sensitive_patterns` and `allow_sensitive_patterns` containing `/` now match normalized workspace-relative paths across every root, preventing `./` prefixes or absolute paths from bypassing directory rules and allowing directory allow-patterns to take effect.
- **Regular-file-only `tools.moveFile` without overwrite.** `tools.moveFile` moves regular files only and refuses existing destination paths.
- **No symlink traversal in file walking and `searchText` fallback.** `tools.listFiles` and the Rust globset fallback for `tools.searchText` (when `rg` is missing) skip symlinks, matching `rg` defaults so a symlink cannot expose a sensitive target.

## 0.1.5 - 2026-12-06

### Added

- **`tools.publishPr` for `editor` sessions.** A worker can commit its worktree, push a feature branch, and open a pull request in one call, returning `commitSha`, `branchName`, `baseBranch`, `prUrl`, and `created`. It reuses an existing open PR for the branch, refuses `main`/`master`/`HEAD`, flag-like or malformed branch names, sensitive or local-only paths, and AI-tool trailers or work IDs in the commit message, title, or body. `git` and an authenticated `gh` are required on the broker host.
- **`tools.editFile`.** Exact-text replacement (or file creation) inside `scopePaths`, for edits that are awkward to express as a unified diff.
- **`tools.readSpill`.** Reads a line range from the current session's spilled output (200 lines per call), so a truncated tool result can be inspected without re-running the tool.
- **ACP branch selection.** `_meta.workbee.branchName` and the `<!-- workbee: {"branchName": ...} -->` directive choose the `editor` worktree branch (and the `tools.publishPr` push target). Names that are empty, flag-like, contain `..`, whitespace or control characters, or are `main`, `master`, or `HEAD` are rejected; a directive with such a name is ignored and reported.
- **`[acp] reuse_linked_worktree` / `--reuse-linked-worktree`.** An `editor` session whose `cwd` is an external linked git worktree (`.git` is a file) on a feature branch writes there in place instead of nesting a second worktree inside it. The external worktree is never deleted with the session, and `tools.publishPr` works from it.
- **`tools.publishPr` `branchName`.** The push target can be chosen per call; it must not be `main`, `master`, or `HEAD` (`baseBranch` may still be).
- **`[limits] preset_timeout_secs`** (default `300`). The ceiling for one `tools.runPreset` command, cut to the time left in the session. Existing `config.toml` files load unchanged.
- Bees see which presets they may run: the task message lists them in an `allowed_presets:` line and `search_tools` types the `tools.runPreset` `preset` argument as the union of the allowed names.

### Changed

- **Repeatable structured compaction.** A session above 75% of its context ceiling is compacted in up to 8 passes; each pass keeps the two most recent complete assistant/tool turns and summarizes dropped files, tool calls, errors, and notes. This replaces the previous single hash-only compaction and keeps long sessions working.
- **Faster, more reliable `tools.searchText`.** Searches use `rg --json` (2 MB per file cap), retry a regex error with `--fixed-strings`, and fall back to a Rust globset walk (20,000 files) when `rg` is missing; other `rg` failures surface as errors instead of an empty result.
- **Spill previews show the head and tail** with an omission marker, so the start and end of a large result are both visible.
- Session worktree branches are `workbee/<sessionId>`; external work or project ids no longer leak into a branch name that is pushed to a remote.

### Fixed

- **Rules and repo summary now reach the model.** The system message carried only the base system prompt; `.workbee/RULES.md` and the repo summary were hashed into the prefix but never sent. Both are now part of the system message.
- **`tools.applyPatch` hunk handling.** `@@` offsets, blank context lines, and drifted hunks are parsed correctly, and pure insertions (`@@ -0,0`, mid-file `@@ -N,0`) land at the right line.
- **Concurrent edits to one file no longer share a staging path**, so two `applyPatch` or `editFile` calls cannot overwrite each other's temporary file.
- `tools.runPreset` was cut off after at most 10 seconds (the `execute_code` sandbox budget, under a hardcoded 30-second preset cap), so `cargo check` or `cargo test` on a large workspace always timed out. Waiting for a preset no longer counts against the sandbox budget.
- A preset outside the allowlist (an empty name or a guess such as `__list__`) ended the whole session with `policy_denied`. It now returns an error listing the allowed presets and the model can retry; three such denials in a row still stop the session. Path, scope and sensitive-file denials still stop the session at once.

## 0.1.4 - 2026-12-06

### Added

- **`[llm]` and `[broker]` in `config.toml`.** The endpoint bees talk to (`base_url`, `model`), where its key comes from (`api_key_env`, a `0600` `api_key_file` that `doctor` warns about when others can read it, or an `api_key_command` such as a keychain lookup, run asynchronously with a 10 s timeout and cached for five minutes), timeouts, retries, optional `[llm.pricing]` and per-profile routing (`[llm.profiles.editor]`). `[broker]` sets the idle timeout, log level and log rotation. `WORKBEE_LLM_BASE_URL` and `WORKBEE_LLM_MODEL` still override the file.
- **`workbee status`.** An interactive tree of broker → caller → work item → bee: which orchestrator summoned each bee (client name from the ACP/MCP handshake, pid, the process that launched it, or a `bee_spawn.caller` label), what work it is on, and its state, steps, tokens and prompt. Cancel a bee or open a Mermaid page from the view; `--text`, `--mermaid`, `--html [--open]` and `--json` print the same tree.
- **Operator commands.** `workbee ps`, `run` (Ctrl+C cancels the bee, a second Ctrl+C detaches), `cancel`, `logs` (`-f` follows rotation), `broker status|start|stop|restart`, `config show|path|validate`, `worktrees list|diff|drop`, `transcripts list|show`, `usage` and `completions`.
- **Broker IPC.** `list_sessions` and `shutdown` methods, caller identity, prompt preview, model and repository on every session, and `version`, `configFingerprint`, endpoint summary, log path and daily token use in `broker_info`.
- **`[limits] daily_token_budget`.** A ceiling on admitting new bees: one is refused when today's (UTC) input + output tokens, plus today's average per bee for each bee still running and for the new one, would exceed the budget. Bees already running are never stopped, so the first wave of a day (no average yet) can overshoot by what that wave spends. The count survives broker restarts through `telemetry.jsonl` and its rotated backups.
- **ACP follow-ups keep context.** `[acp] carry_turns` (default `3`) replays earlier turns of the same session after the current request.
- **`doctor`** probes the LLM endpoint (key, reachability, model) and the running broker (version, configuration fingerprint), and prints `--json`. **`init`** writes `[llm]` from `--llm-*` flags or terminal prompts. **`gc`** gains `--dry-run` and `--json`.

### Changed

- Unknown keys in `config.toml` are rejected instead of silently ignored.
- The broker writes its log and panics to `<data_dir>/logs/broker.log`, and a broker that fails to start leaves the reason for the client that launched it instead of a bare startup timeout.
- Clients warn when the running broker loaded a different configuration than theirs (one broker serves every client and used to keep the first client's environment silently).
- LLM requests retry transport errors and HTTP 408/409/429/5xx with exponential backoff and `Retry-After`, and time out when the endpoint stays silent.
- `workbee gc` and `workbee worktrees drop` leave the worktrees and spills of sessions a running broker still owns alone, and refuse to delete anything when a broker holds its lock but cannot list its sessions.

### Removed

- The unshipped standalone `workbee-broker` binary; `workbee --broker` is the only daemon entry point.

## 0.1.3 - 2026-12-06

### Fixed

- **Overlapping LLM usage aliases.** `RawUsage` now deserializes each token usage key (`input`, `input_tokens`, `prompt_tokens`, `cacheRead`, `cache_read`, `cache_read_input_tokens`, `cacheWrite`, `cache_write`, `cache_creation_input_tokens`, `output`, `output_tokens`, `completion_tokens`) into independent fields before merging, preventing `duplicate field 'input'` errors when upstream proxies return multiple aliases together. Snake-case and camelCase `prompt_tokens_details` / `completion_tokens_details` are also parsed reliably.
- **Shared build caches in `runPreset`.** Added `SCCACHE_DIR` and `GOCACHE` to the sandbox environment allowlist and granted `Editor` sandboxes (macOS Seatbelt and Linux Landlock) write access to the broker-configured `build_cache_dir` when `share_build_caches = true`, while keeping `Scout` and `Verifier` strictly restricted.
- **New-file creation in `tools.applyPatch`.** `applyPatch` now treats `NotFound` as an empty base file, creates missing parent directories inside validated `scopePaths`, and skips leading unified diff file headers (`diff --git`, `index`, `---` / `+++`) before hunk application.

## 0.1.2 - 2026-12-06

### Added

- **`[acp]` in `config.toml`.** `default_profile`, `max_profile`, `scope_to_cwd` and `keep_worktree` set the ACP launch defaults in the config file. The launch flags and `WORKBEE_*` variables still work and override the file for one registration. `workbee init` writes the section.
- **`--keep-worktree` (`WORKBEE_KEEP_WORKTREE`).** Generic ACP clients that send no `_meta.workbee` can now keep the `editor` worktree after the turn instead of losing its changes. `_meta.workbee.keepWorktree` still wins when sent.
- **Plain-text hand-off for `editor` turns.** After each `editor` turn the agent sends a final message with the worktree path, branch, base and completed commit, and the changed files against the base, or says that the changes were discarded and how to keep them. Clients that ignore `_meta.telemetry` now see where the work is.

### Changed

- **Prompt directives no longer need to open the prompt.** The first `<!-- workbee: {...} -->` that opens a line outside fenced code blocks is parsed, so a directive still applies when an orchestrator prepends its own instructions. The non-escalation rules are unchanged.
- `--scope-to-cwd` accepts an optional value (`--scope-to-cwd=false`) so a registration can turn off a `config.toml` setting.

## 0.1.1 - 2026-12-05

### Added

- **ACP launch flags.** `--default-profile`, `--max-profile` and `--scope-to-cwd` (also `WORKBEE_DEFAULT_PROFILE`, `WORKBEE_MAX_PROFILE`, `WORKBEE_SCOPE_TO_CWD`). With them, one binary can be registered in a generic ACP client as separate `workbee-scout`, `workbee-verifier` and `workbee-editor` agents. A session with no flags and no `_meta.workbee` still starts as read-only `scout`.
- **Standard session config options.** `session/set_config_option` switches `profile` and `budget` (`quick`, `standard`, `deep`). It is capped by `--max-profile`, ordered `scout < verifier < editor`.
- **Execution budgets.** `quick`, `standard` and `deep` scale the `[limits]` ceilings to 1/4, 1/2 and the full ceiling. `[budgets.<name>]` in `config.toml` can override each one, still clamped to `[limits]`.
- **Prompt directives.** A leading `<!-- workbee: {...} -->` comment can attach `tags`, `workId` and `projectId`, which carry over to later turns. It can also request `skills` and narrow `scopePaths`, for that turn only. A directive can never change the profile or loosen a limit. Fields it may not set are ignored and reported in `ignoredDirectives`. The comment is stripped before the prompt reaches the model.
- **Tracking tags.** `bee_spawn`, `_meta.workbee` and prompt directives accept free-form `tags`. They are recorded in `telemetry.jsonl`, `bee_status` and the ACP `_meta.telemetry` summary, together with `sessionId`, `profile`, `worktreePath`, `baseCommit`, `completedCommit`, step, duration and token counts. `completedCommit` is set only when the worktree's `HEAD` moved; WorkBee never commits on its own.
- **Downstream MCP servers in Code Mode.** `[mcp.servers.<name>]` in `config.toml` lets workers call that stdio MCP server as `mcp.<name>.<tool>()`. `scout` sees read-only tools, `verifier` sees verification tools, and `editor` sees only the tools listed in `editor_allow`. Each server process starts with an empty environment, runs in the session workspace and is shut down when the session ends. Clients still cannot attach servers of their own.
- **Integration guide.** `docs/integration.md` covers registering WorkBee in T3 Code, config options, directives, one-way telemetry for external trackers, and downstream MCP servers.

### Fixed

- Cached `search_tools` results were not keyed by profile. Two in-place sessions with different profiles could replay each other's tool listing; the cache key now includes the profile and the MCP tools the session can see.
