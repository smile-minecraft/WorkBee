# Changelog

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
