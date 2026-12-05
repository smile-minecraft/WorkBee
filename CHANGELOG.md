# Changelog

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
