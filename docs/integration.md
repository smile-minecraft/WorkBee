# WorkBee Integration Guide

WorkBee is a standalone, zero-dependency Rust ACP v1 agent and Orchestrator MCP server. This guide covers registering WorkBee in generic ACP orchestrators (such as T3 Code), switching profiles and execution budgets via `session/set_config_option`, passing non-escalating per-task tracking data via prompt directives, choosing between ACP and Orchestrator MCP (`workbee mcp`), and integrating one-way telemetry with external work trackers such as SmileWork.

---

## Choosing Between ACP and Orchestrator MCP

One `workbee` binary exposes both protocol faces over stdio and routes both to the same local Unix Domain Socket resource broker (`workbee --broker`) per `WORKBEE_RUNTIME_DIR`.

| Surface | Invocation | When to use |
| :--- | :--- | :--- |
| **ACP v1** | `workbee [ACP flags]` | Interactive, single-task sessions inside a generic ACP orchestrator (such as T3 Code); switching `profile`/`budget` with `session/set_config_option`; scoping writes to `cwd` with `--scope-to-cwd`; passing `<!-- workbee: {...} -->` directives or `_meta.workbee`; streaming per-step `session/update` progress. |
| **Orchestrator MCP** | `workbee mcp` | Multi-agent swarm orchestration (`bee_spawn`, `bee_status`, `bee_cancel`, `bee_broker_info`) when you need to spawn a batch of parallel sessions in one call, set per-task `keepWorktree`, `branchName`, and `acceptance` criteria, block-wait with `bee_status` (`waitMode: "all"` or `"any"`), or cancel sessions and clean up worktrees with `bee_cancel`. |

---

## Registering WorkBee in T3 Code (ACP)

### ACP Launch Flags and Environment Variables

The following flags and environment variables apply **only in ACP mode** (running `workbee` with no subcommand):

| Flag | Environment variable | Default | Behaviour |
| :--- | :--- | :--- | :--- |
| `--default-profile <PROFILE>` | `WORKBEE_DEFAULT_PROFILE` | unset (`scout`) | Starting profile (`scout`, `verifier`, or `editor`) when `session/new` specifies neither `session/set_config_option` nor `_meta.workbee.profile`. Unset sessions fail closed to `scout`. |
| `--max-profile <PROFILE>` | `WORKBEE_MAX_PROFILE` | `editor` | Highest profile (`scout`, `verifier`, or `editor`) any session on this process may reach. Bounds `--default-profile`, `_meta.workbee.profile`, and `session/set_config_option`. |
| `--scope-to-cwd` | `WORKBEE_SCOPE_TO_CWD` | `false` | When truthy (`true`/`1`/`yes`; `false`/`0`/`no` disable it, any other value refuses to start), locks `editor` writes inside the isolated worktree to the session `cwd` subtree whenever `_meta.workbee.scopePaths` is omitted. |

Privilege order is `scout < verifier < editor`. If `--default-profile` exceeds `--max-profile`, `workbee` exits with a startup error before accepting ACP requests.

### Role-Based Registration (`workbee-scout`, `workbee-editor`, `workbee-verifier`)

Because generic ACP orchestrators do not send WorkBee-specific `_meta.workbee` fields, you can register the same `workbee` binary multiple times with different launch flags:

```json
{
  "agents": {
    "workbee-scout": {
      "command": "workbee",
      "args": ["--max-profile", "scout"],
      "env": {
        "WORKBEE_DATA_DIR": "/Volumes/YourExternalDrive/WorkBeeData"
      }
    },
    "workbee-verifier": {
      "command": "workbee",
      "args": ["--default-profile", "verifier", "--max-profile", "verifier"],
      "env": {
        "WORKBEE_DATA_DIR": "/Volumes/YourExternalDrive/WorkBeeData"
      }
    },
    "workbee-editor": {
      "command": "workbee",
      "args": ["--default-profile", "editor", "--scope-to-cwd"],
      "env": {
        "WORKBEE_DATA_DIR": "/Volumes/YourExternalDrive/WorkBeeData"
      }
    }
  }
}
```

The same roles can be configured via `env` (`WORKBEE_DEFAULT_PROFILE`, `WORKBEE_MAX_PROFILE`, `WORKBEE_SCOPE_TO_CWD`) instead of CLI `args`.

### Single Dynamic Registration (`session/set_config_option`)

If you prefer a single registration and want to switch roles and execution budgets per session via ACP `session/set_config_option`, register `workbee` with its default ceiling (`--max-profile` defaults to `editor`), optionally adding `--scope-to-cwd` so switching to `editor` locks writes to the session `cwd`:

```json
{
  "agents": {
    "workbee": {
      "command": "workbee",
      "args": ["--scope-to-cwd"],
      "env": {
        "WORKBEE_DATA_DIR": "/Volumes/YourExternalDrive/WorkBeeData"
      }
    }
  }
}
```

Each session still starts fail-closed in `scout`, and the client can switch `profile` up to `--max-profile` (or adjust `budget`) before starting a turn. Without `--scope-to-cwd` or `_meta.workbee.scopePaths`, `editor` starts with an empty write allowlist and denies all writes fail-closed.

### Profile Precedence and `--scope-to-cwd` Semantics

Effective profile resolution follows strict precedence:

1. `session/set_config_option` (`profile`)
2. `_meta.workbee.profile`
3. `--default-profile` / `WORKBEE_DEFAULT_PROFILE`
4. `scout` (fail-closed fallback)

Any source requesting a profile higher than `--max-profile` is rejected with an error.

When `--scope-to-cwd` is enabled:

- **Applies to `editor` without explicit `scopePaths`**: Both `cwd` and the repository root (`git rev-parse --show-toplevel`) are canonicalized. If `cwd` is the repository root, `scopePaths` is set to `["**"]`; if `cwd` is a subdirectory `<rel>`, `scopePaths` is set to `["<rel>/**"]`. `PolicyEngine` also canonicalizes write targets, blocking `..` traversal and symlinks pointing outside `cwd`.
- **Requires a Git repository for `editor`**: Entering `editor` with `--scope-to-cwd` when `cwd` is not inside a Git work tree (or when the relative `cwd` contains glob metacharacters `* ? [ ] { } !` or non-UTF-8 characters) fails with an explicit error.
- **Explicit `scopePaths` wins**: If `_meta.workbee.scopePaths` is supplied, `--scope-to-cwd` does not overwrite it.
- **`scout` and `verifier` are unaffected**: The cwd lock applies only to `editor`; `scout` and `verifier` keep whatever `scopePaths` the client sent (they never write inside the workspace) and do not require `cwd` to be inside a Git repository.

Over ACP, `editor` always runs inside an isolated Git worktree (`useWorktree: false` is rejected). `scout` and `verifier` never use worktrees; passing `useWorktree: true` or `keepWorktree: true` on `scout` or `verifier` is clamped to `false` and recorded in `_meta.telemetry.clampedFields`.

---

## Session Configuration Options and `[budgets]`

### `session/new` and `session/set_config_option`

The `session/new` response returns `configOptions` for two select options:

- **`profile`** (category `mode`): Lists only the profiles permitted by `--max-profile` (a subset of `scout`, `verifier`, `editor`).
- **`budget`**: Lists `quick`, `standard`, and `deep` (defaults to `deep`).

Calling `session/set_config_option` while a `session/prompt` turn is in progress is rejected (`PromptInProgress`); a rejected change leaves the session's active settings untouched. Every accepted change re-runs full session validation (`--max-profile`, `--scope-to-cwd`, and `config.toml` ceiling clamping).

### Built-in Budget Presets and `config.toml` `[budgets]`

Each budget preset derives `max_steps`, `timeout_secs`, and `max_context_tokens` from the active profile's `[limits]` ceilings in `config.toml`:

| `[limits]` ceiling | Built-in default | Applies to |
| :--- | :--- | :--- |
| `scout_max_steps` | `10` | `scout` |
| `default_max_steps` | `16` | `verifier`, `editor` |
| `default_timeout_secs` | `180` | all profiles |
| `max_context_tokens` | `32000` | all profiles |

Built-in budget scaling rounds up (`div_ceil`) and never drops below `1`:

- **`quick`**: `1/4` of each `[limits]` ceiling.
- **`standard`**: `1/2` of each `[limits]` ceiling.
- **`deep`** (default): `1x` (the full `[limits]` ceiling).

You can override individual fields per preset in `~/.config/workbee/config.toml` (or `$WORKBEE_CONFIG`) under `[budgets.quick]`, `[budgets.standard]`, and `[budgets.deep]`:

```toml
[limits]
scout_max_steps = 10
default_max_steps = 16
default_timeout_secs = 180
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
- **Always clamped to `[limits]`**: Any `[budgets.<name>]` override above the active profile's `[limits]` ceiling is clamped down to `[limits]` (and kept at `>= 1`).
- **`_meta.workbee` precedence**: Explicit `maxSteps`, `timeoutSecs`, or `maxContextTokens` in `_meta.workbee` take precedence over the selected `budget` preset, and are likewise clamped to `[limits]` (with narrowed field names reported in `_meta.telemetry.clampedFields`).

---

## Leading Prompt Directives (`<!-- workbee: {...} -->`)

Generic ACP orchestrators that cannot populate `_meta.workbee` can attach per-task tracking metadata or tighten `scopePaths` using a leading HTML comment at the very start of the prompt (optional leading whitespace is allowed; single-line or multi-line; total size up to **8 KiB / 8,192 bytes**, including `<!--` and `-->`):

```markdown
<!-- workbee: {
  "workId": "TASK-42",
  "projectId": "web-app",
  "tags": { "pr": "128", "team": "platform" },
  "skills": ["rust-idioms"],
  "scopePaths": ["src/auth"]
} -->
Investigate token refresh edge cases under src/auth and add unit tests.
```

### Parsing and Non-Escalation Rules

- **Parsed per turn and stripped**: WorkBee parses the directive at the start of every `session/prompt` turn and strips it before sending the prompt text to the model. A prompt that contains only the directive (with no remaining text) is rejected. Only the first leading directive is consumed.
- **Malformed or oversized comments stay plain text**: Invalid JSON, non-object JSON, unterminated `<!-- workbee: ...`, or directives exceeding 8 KiB are left untouched in the prompt as plain text, logged as warnings, and reported as `"directive: <reason>"` in `_meta.telemetry.ignoredDirectives`; they never abort the turn or grant permissions.
- **Allowed fields (5 only)**: `tags`, `workId`, `projectId`, `skills`, `scopePaths`.
- **Ignored fields**: Every other field—including `profile`, `maxSteps`, `timeoutSecs`, `maxContextTokens`, `useWorktree`, `keepWorktree`, and `model`—as well as any allowed field with an invalid type or value is ignored and recorded as `"<field>: <reason>"` in `_meta.telemetry.ignoredDirectives`.

### Persistence Across Turns

- **`tags`, `workId`, and `projectId` persist across turns**: Tracking fields set or updated by a directive remain active on subsequent turns of the same ACP session (`tags` are merged into the session's tag map and re-validated as a whole; an invalid `tags` update is ignored while preserving previously stored tags).
- **`skills` and `scopePaths` apply to the current turn only**: Subsequent turns without those fields revert to the session's base `skills` and `scopePaths`. Directive `skills` are appended (deduplicated) to the session's `skills` and checked against `rules.max_explicit_skills` in `config.toml` (default `2`); exceeding the limit causes the directive's `skills` to be ignored.

### `scopePaths` Narrowing Rules

A directive's `scopePaths` can **only narrow** the session's existing write scope:

- Every requested entry must be a non-empty literal relative path, optionally ending in `/**` (leading `./` and trailing `/` are trimmed; glob metacharacters `* ? [ ] { } !`, absolute paths, `.`, and `..` segments are rejected). An empty array `[]` is rejected.
- Every requested entry must fall under the session's active `scopePaths`—either matching an allowed entry verbatim, lying under `**`, or lying under `<literal-prefix>/**` (non-literal allowed patterns such as `src/**/*.rs` cannot be narrowed except by exact match).
- An empty session scope (for example an `editor` session started without `scopePaths` or `--scope-to-cwd`) has no write scope to narrow, so any `scopePaths` directive is rejected.
- A literal `dir` expands to `["dir", "dir/**"]`, but each half is emitted only when the session scope already covers it: `dir` itself needs an equal entry, `**`, or a strictly enclosing `prefix/**`; `dir/**` needs `**` or a `prefix/**` at or above `dir`. Because `dir/**` does not match `dir` itself, a session scoped to `dir/**` narrows a literal `dir` to `["dir/**"]` only. An entry passed as `dir/**` yields only the subtree.
- Validation is all-or-nothing: if any single entry fails, the entire `scopePaths` directive is ignored and recorded in `_meta.telemetry.ignoredDirectives`, leaving the session's original `scopePaths` intact.

---

## `_meta.workbee`, Tracking Tags, Telemetry, and SmileWork Integration

### `_meta.workbee` Reference

When an ACP client supports `session/new._meta.workbee`, WorkBee accepts these 12 fields (unknown keys are rejected so misspelled ceilings are never silently ignored):

| Field | Type | Notes |
| :--- | :--- | :--- |
| `profile` | `"scout" \| "verifier" \| "editor"` | Bounded by `--max-profile`; overridden by `session/set_config_option`. |
| `scopePaths` | `string[]` | Relative globs restricting `editor` writes; overrides `--scope-to-cwd`. |
| `model` | `string` | Optional model identifier override. |
| `projectId` | `string` | Optional external project identifier echoed to telemetry. |
| `workId` | `string` | Optional external work item identifier echoed to telemetry (and MCP branch naming). |
| `tags` | `Record<string, string>` | Opaque tracking tags forwarded verbatim to telemetry. |
| `skills` | `string[]` | Explicit skill names (capped by `rules.max_explicit_skills`, default `2`). |
| `useWorktree` | `boolean` | `false` is rejected for `editor` over ACP; `true` is clamped to `false` for `scout`/`verifier`. |
| `keepWorktree` | `boolean` | Whether to retain an `editor` worktree after the turn; clamped to `false` for `scout`/`verifier`. |
| `maxSteps` | `number` (>= 1) | Overrides budget `max_steps`; clamped to `[limits]`. |
| `maxContextTokens` | `number` (>= 1) | Overrides budget `max_context_tokens`; clamped to `[limits]`. |
| `timeoutSecs` | `number` (>= 1) | Overrides budget `timeout_secs`; clamped to `[limits]`. |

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

- `baseCommit` records the worktree's `HEAD` SHA when the worktree is created for an `editor` session (`None` outside a worktree).
- WorkBee **never auto-commits** uncommitted edits. `completedCommit` is populated **only** when the worktree's `HEAD` at session end differs from `baseCommit` (because a commit was created inside the worktree during the run); otherwise `completedCommit` is omitted.

**Live/response surfaces**:

- **MCP `bee_status`** echoes `sessionId`, `state`, `stopReason`, `profile`, `steps`, `maxSteps`, `createdAt`, `startedAt`, `endedAt`, `elapsedMs`, `queueWaitMs`, `worktreePath`, `branchName`, `baseCommit`, `completedCommit`, `summary`, `telemetrySummary` (including `tokens`), `cancelRequested`, plus `workId`, `projectId`, and `tags` (omitted when absent/empty).
- **ACP `session/prompt` `_meta.telemetry`** echoes `sessionId` (broker `sess_<ULID>`), `profile`, `stopReason`, `acpStopReason`, `steps`, `maxSteps`, `timeoutSecs`, `maxContextTokens`, `durationMs`, `execQueueWaitMs`, `ramThrottleMs`, `cacheHits`, `cacheMisses`, `tokens`, `budget`, `clampedFields`, `ignoredDirectives`, `mcpServers`, plus optional `workId`, `projectId`, `tags`, `baseCommit`, `completedCommit`, `worktreePath`, and `branchName`.

---

## Downstream MCP Servers in Code Mode (`[mcp.servers]`)

Workers call tools from inside the Code Mode sandbox. Besides the built-in `tools.*` functions, a script can call downstream MCP tools as `mcp.<server>.<tool>(args)` when the operator declares the server in `config.toml`. Nothing else can add a server: ACP `mcpServers`, `bee_spawn` arguments (rejected as unknown fields), and prompt directives have no way to attach one.

```toml
[mcp.servers.docs]
command = "/usr/local/bin/docs-mcp"   # stdio MCP server; resolved through PATH if not absolute
args = ["--stdio"]
env = { DOCS_REGION = "eu" }          # literal variables for the server
env_passthrough = ["DOCS_TOKEN"]      # copied from the broker environment when set
profiles = ["scout", "editor"]        # sessions that connect; omitted means all three
editor_allow = ["publish"]            # the only tools an editor session may call
connect_timeout_secs = 10             # 1-60, default 10

[mcp.servers.docs.tools]
lookup = "read_only"                  # read_only | verification | mutating
publish = "mutating"
```

Which tools a session sees depends on its profile:

| Profile | Callable MCP tools |
| --- | --- |
| `scout` | Tools classified `read_only` |
| `verifier` | Tools classified `verification` |
| `editor` | Only tools named in that server's `editor_allow` |

A tool's class comes from `[mcp.servers.<name>.tools]` first. A tool not listed there is `read_only` only when the server marks it `readOnlyHint: true` without `destructiveHint: true`; everything else is `mutating`. `editor_allow` entries must match the tool name the server reports exactly; they never match another server's tools or a different tool that maps to the same JavaScript name. Tool names that are not valid JavaScript identifiers are exposed with every other character replaced by `_` (`read-note` becomes `mcp.docs.read_note`), and when two tools on one server map to the same name, neither is exposed. `search_tools` lists only the tools the session may call, and a call to anything else fails. Every MCP call counts toward the 12 host calls allowed per `execute_code`, and each call is bounded by the 10-second sandbox timeout.

Lifecycle and process environment:

- Each session starts its own server processes when it begins and shuts them down when it ends. The processes are killed if the session is cancelled or times out.
- A server runs with the session's workspace as its working directory. Its environment starts empty and receives only `PATH`, `HOME`, `TMPDIR`, the `env_passthrough` variables, and `env`. The broker's LLM API key is not passed. Server stderr is discarded.
- If a server cannot start, finish the MCP handshake, or list its tools within `connect_timeout_secs` (or before the session deadline), the session runs without it and emits an `agentProgress` event with `phase: "mcp"` naming the skipped server.
- WorkBee validates the `[mcp]` table at startup and refuses to start on invalid server names, empty commands, unknown fields or tool classes, an empty `profiles` list, `editor_allow` on a server whose `profiles` excludes `editor`, or more than 8 servers.

Trust boundary: downstream servers run as ordinary host processes, outside the OS sandbox that confines `tools.runPreset`. WorkBee only decides which tools a worker may call, not what those tools do. Declare only servers you trust as much as the broker itself, and keep `mutating` tools out of `editor_allow` unless you intend workers to use them.

---

## Security Boundaries

- **Fail-closed default**: ACP sessions without `--default-profile`, `_meta.workbee.profile`, or `session/set_config_option` always start in read-only `scout`.
- **Client `mcpServers` are never proxied**: Any `mcpServers` entries passed in ACP `session/new` are counted in `_meta.telemetry.mcpServers` for observability only. The model still sees only `search_tools` and `execute_code`, and the only downstream MCP servers a worker can reach are those the operator declared under `[mcp.servers]`.
- **Non-escalating prompts**: `<!-- workbee: {...} -->` directives can only attach tracking metadata, request bounded explicit `skills`, or narrow an already non-empty `scopePaths`.
- **No extra disk state**: Telemetry and transcripts stay inside `<data_dir>` under existing retention limits.
