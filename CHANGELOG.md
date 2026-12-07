# Changelog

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
