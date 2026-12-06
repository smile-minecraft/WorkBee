# WorkBee Integration Guide

WorkBee is a standalone, zero-dependency Rust ACP v1 agent and Orchestrator MCP server. This guide covers registering WorkBee in generic ACP orchestrators (such as T3 Code), switching profiles and execution budgets via `session/set_config_option`, passing non-escalating per-task tracking data via prompt directives, choosing between ACP and Orchestrator MCP (`workbee mcp`), and integrating one-way telemetry with external work trackers such as SmileWork.

---

## Choosing Between ACP and Orchestrator MCP

One `workbee` binary exposes both protocol faces over stdio and routes both to the same local Unix Domain Socket resource broker (`workbee --broker`) per `WORKBEE_RUNTIME_DIR`.

| Surface | Invocation | When to use |
| :--- | :--- | :--- |
| **ACP v1** | `workbee [ACP flags]` | Interactive, single-task sessions inside a generic ACP orchestrator (such as T3 Code); switching `profile`/`budget` with `session/set_config_option`; scoping writes to `cwd` with `--scope-to-cwd`; passing `<!-- workbee: {...} -->` directives or `_meta.workbee`; streaming per-step `session/update` progress. |
| **Orchestrator MCP** | `workbee mcp` | Multi-agent swarm orchestration (`bee_spawn`, `bee_status`, `bee_cancel`, `bee_broker_info`) when you need to spawn a batch of parallel sessions in one call, set per-task `keepWorktree`, `branchName`, and `acceptance` criteria, block-wait with `bee_status` (`waitMode: "all"` or `"any"`), or cancel sessions and clean up worktrees with `bee_cancel`. |


### The LLM Endpoint Both Faces Share

Bees talk to the OpenAI-compatible endpoint in `[llm]` of `config.toml` (`base_url`, `model`, and where the key comes from: `api_key_env`, `api_key_file`, or `api_key_command`). `[llm.profiles.<profile>]` can route `scout`, `verifier`, or `editor` to another model or endpoint. Because every ACP and MCP process shares one broker, the endpoint belongs in `config.toml` rather than in each client registration's `env`: the broker reports a fingerprint of the configuration it loaded, clients with a different configuration log a warning, and `workbee broker restart` applies an edited file. `WORKBEE_LLM_BASE_URL` and `WORKBEE_LLM_MODEL` still override the file for the process that starts the broker.

### Who Summoned Which Bee

Every session records its caller, which `workbee status` (TUI, `--text`, `--mermaid`, `--html`, `--json`), `workbee ps`, and `list_sessions` report:

| Face | Caller name | Also recorded |
| :--- | :--- | :--- |
| ACP | `initialize.clientInfo.name` / `version` (for example `t3code`) | pid of the `workbee` ACP process and the process that launched it |
| MCP | `initialize.clientInfo.name` / `version` (for example `claude-code`), or the optional `bee_spawn.caller` label (64 printable characters) | pid of `workbee mcp` and the process that launched it |
| CLI | `workbee run --caller <label>` | pid of `workbee run` |

Bees are then grouped by the `workId` / `projectId` the caller attached. The caller is identity for operators only: it grants nothing and cannot change limits.
---

## Registering WorkBee in T3 Code (ACP)

### ACP Launch Defaults: `[acp]`, Flags, and Environment Variables

These settings apply **only in ACP mode** (running `workbee` with no subcommand). Each one can be set in three places, and the first one present wins:

1. the launch flag (for example `--keep-worktree`),
2. its environment variable (for example `WORKBEE_KEEP_WORKTREE`),
3. the `[acp]` section of `config.toml` (`~/.config/workbee/config.toml`, or the file named by `WORKBEE_CONFIG`).

| `[acp]` key | Flag | Environment variable | Default | Behaviour |
| :--- | :--- | :--- | :--- | :--- |
| `default_profile` | `--default-profile <PROFILE>` | `WORKBEE_DEFAULT_PROFILE` | `scout` | Starting profile (`scout`, `verifier`, or `editor`) when `session/new` specifies neither `session/set_config_option` nor `_meta.workbee.profile`. |
| `max_profile` | `--max-profile <PROFILE>` | `WORKBEE_MAX_PROFILE` | `editor` | Highest profile any session on this process may reach. Bounds the default profile, `_meta.workbee.profile`, and `session/set_config_option`. |
| `scope_to_cwd` | `--scope-to-cwd[=BOOL]` | `WORKBEE_SCOPE_TO_CWD` | `false` | Locks `editor` writes inside the isolated worktree to the session `cwd` subtree whenever `_meta.workbee.scopePaths` is omitted. |
| `keep_worktree` | `--keep-worktree[=BOOL]` | `WORKBEE_KEEP_WORKTREE` | `false` | Keeps the `editor` worktree after each turn so the caller can review and merge the changes. `_meta.workbee.keepWorktree`, when sent, still wins for that session. |
| `reuse_linked_worktree` | `--reuse-linked-worktree[=BOOL]` | `WORKBEE_REUSE_LINKED_WORKTREE` | `false` | Reuses an already linked Git worktree (`.git` is a file) on a feature branch instead of nesting a second worktree inside it. Only applies to `editor` sessions whose `cwd` qualifies; the main checkout, a detached `HEAD`, and `main`/`master` never do. |

A bare boolean flag means `true`; `--scope-to-cwd=false`, `--keep-worktree=false`, or `--reuse-linked-worktree=false` turns a setting from `config.toml` off for one registration. Boolean environment variables accept `true`/`1`/`yes` and `false`/`0`/`no`; any other value refuses to start.

Privilege order is `scout < verifier < editor`. If the resolved default profile exceeds the resolved max profile, `workbee` exits with a startup error before accepting ACP requests.

A complete `config.toml` for a machine whose generic ACP client should be able to edit files looks like this (`workbee init` writes the same sections with their defaults; only `[acp]` and `[presets]` differ here):

```toml
[limits]
max_io_concurrency = 20
max_exec_concurrency = 3
min_free_ram_ratio = 0.2
default_max_steps = 16
scout_max_steps = 10
default_timeout_secs = 180
# Ceiling for one tools.runPreset command (cargo check, cargo test, ...); also cut to the time left in the session.
preset_timeout_secs = 300
max_context_tokens = 32000

[rules]
rules_file = ".workbee/RULES.md"
rules_max_tokens = 1500
fallback_agents_md = false
skill_dirs = ["~/.claude/skills", ".claude/skills"]
max_explicit_skills = 2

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
# Kept editor worktrees are reclaimed after this many minutes; raise it if reviews take longer.
stale_worktree_ttl_mins = 240

[presets]
# Commands editor and verifier sessions may run. Empty lists mean "edit only, run nothing".
editor = ["git status", "git diff", "cargo test", "bun test"]
verifier = ["git status", "git diff", "cargo test", "bun test"]

[acp]
# Sessions still start read-only; the client switches to editor with session/set_config_option.
default_profile = "scout"
max_profile = "editor"
# Editor writes are allowed under the session cwd and survive the turn.
scope_to_cwd = true
keep_worktree = true
# Reuse a linked worktree the orchestrator already created (for example T3 Code's
# `isolation: "worktree"`) instead of nesting a second one inside it.
reuse_linked_worktree = false
```

With this file, a registration needs no flags or environment variables at all. Flags are only needed to make one registration differ from `config.toml`, as in the role-based example below.

### Where `editor` Changes End Up

Over ACP, `editor` runs in an isolated Git worktree under `<data_dir>/worktrees/`, never in the client's checkout, unless `--reuse-linked-worktree` reuses an existing linked worktree (see below). WorkBee never commits on its own; a worker can commit, push, and open a PR explicitly with `tools.publishPr` (see [Publishing an Editor Branch](#publishing-an-editor-branch-tools-publishpr)). After every `editor` turn the agent sends a final plain-text message, after the model's summary, so clients that ignore `_meta` still see the outcome:

```text
WorkBee editor result (changes are kept in a git worktree):
- worktree: /Volumes/YourExternalDrive/WorkBeeData/worktrees/sess_01J...
- branch: workbee/sess_01J...
- base commit: 80c058cfee70...
- completed commit: none (changes are not committed)
- changed files vs base (2; M modified, A added, D deleted, ? untracked):
  M src/auth.rs
  ? src/auth_tests.rs
Review, commit, or merge from that worktree; WorkBee reclaims it after 240 minutes.
```

The changed-file list covers commits the worker made, uncommitted edits, deletions, and untracked files (up to 50 lines). The same location is in `_meta.telemetry` (`worktreePath`, `branchName`, `baseCommit`, `completedCommit`). When the worktree is **not** kept, the message says so instead: the worktree was removed with the turn and its changes were discarded, with a pointer to `--keep-worktree` / `[acp] keep_worktree`.

The branch of a broker-managed worktree is `workbee/<sessionId>`; it carries no external work or project id, because it is pushed to a remote.

#### Reusing a Linked Worktree

Orchestrators such as T3 Code may create the Git worktree themselves (`isolation: "worktree"`) and start the ACP session with that worktree as `cwd`. With `--reuse-linked-worktree` (or `[acp] reuse_linked_worktree = true`), an `editor` session then writes in that worktree instead of nesting a second one inside it. Reuse requires all of:

- `cwd` is inside a linked worktree: `git rev-parse --show-toplevel` succeeds and `<toplevel>/.git` is a **file** (the main checkout has a `.git` directory and never qualifies);
- `HEAD` is attached to a branch (`git symbolic-ref --quiet --short HEAD`), not detached;
- the branch is not `main`, `master`, or `HEAD`.

`useWorktree: true` still forces a nested worktree, and any other `cwd` keeps the previous behaviour (an isolated worktree, or an error for `useWorktree: false`). In a reused worktree nothing is recorded as broker-managed: `worktreePath` is omitted, and `branchName` / `baseCommit` report the external branch and its `HEAD`. The external worktree is never deleted when the session finishes or is cancelled, so `_meta.workbee.branchName` (defaulting to the reused branch) is what `tools.publishPr` pushes.

### Publishing an Editor Branch (`tools.publishPr`)

An `editor` worker can turn its worktree into a pull request in one call:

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

- **Availability.** Only `editor` sessions, and only with a broker-managed worktree or a reused linked worktree; a session started with `useWorktree: false` cannot publish.
- **What it does.** It inspects `git status`, re-checks every already committed path against `scopePaths` and the sensitive/internal-path rules, commits remaining edits with `commitMessage`, pushes the branch, then returns an existing open PR for that branch or runs `gh pr create`.
- **Guards.** Branch names must not be `main`, `master`, or `HEAD`, and must be non-empty, non-flag-like, and free of `..`, whitespace, and control characters. The commit message, title, and body reject AI-tool trailers and work IDs. Paths such as `.env*`, keys, and local-only state are never pushed.
- **Requirements.** `git` and an authenticated `gh` must exist on the broker host, and the worktree must have a remote. The call runs on the host, **outside the OS sandbox**, and uses the network for `git push` and `gh`; presets remain sandboxed. A worker can therefore publish only a feature branch within its scope, never a protected branch.
- **Failure.** A missing `gh`, an unauthenticated session, a refused branch, or a path outside the scope returns an error naming the cause; the worker can fix it and retry.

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
      "args": ["--default-profile", "editor", "--scope-to-cwd", "--keep-worktree"],
      "env": {
        "WORKBEE_DATA_DIR": "/Volumes/YourExternalDrive/WorkBeeData"
      }
    }
  }
}
```

The same roles can be configured via `env` (`WORKBEE_DEFAULT_PROFILE`, `WORKBEE_MAX_PROFILE`, `WORKBEE_SCOPE_TO_CWD`, `WORKBEE_KEEP_WORKTREE`, `WORKBEE_REUSE_LINKED_WORKTREE`) instead of CLI `args`. If `[acp]` in `config.toml` already sets `scope_to_cwd` and `keep_worktree`, the editor entry only needs `--default-profile editor`.

### Single Dynamic Registration (`session/set_config_option`)

If you prefer a single registration and want to switch roles and execution budgets per session via ACP `session/set_config_option`, register `workbee` with its default ceiling (`max_profile` defaults to `editor`). Add `--scope-to-cwd` and `--keep-worktree` (or set them under `[acp]` in `config.toml`, and drop the `args`) so switching to `editor` can write under the session `cwd` and keeps the result:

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

Each session still starts fail-closed in `scout`, and the client can switch `profile` up to the max profile (or adjust `budget`) before starting a turn. Without `scope_to_cwd` or `_meta.workbee.scopePaths`, `editor` starts with an empty write allowlist and denies all writes fail-closed. Without `keep_worktree` (or `_meta.workbee.keepWorktree`), the editor's changes are discarded when the turn ends.

### Profile Precedence and `--scope-to-cwd` Semantics

Effective profile resolution follows strict precedence:

1. `session/set_config_option` (`profile`)
2. `_meta.workbee.profile`
3. `--default-profile` / `WORKBEE_DEFAULT_PROFILE` / `[acp] default_profile`
4. `scout` (fail-closed fallback)

Any source requesting a profile higher than `--max-profile` is rejected with an error.

When `--scope-to-cwd` is enabled:

- **Applies to `editor` without explicit `scopePaths`**: Both `cwd` and the repository root (`git rev-parse --show-toplevel`) are canonicalized. If `cwd` is the repository root, `scopePaths` is set to `["**"]`; if `cwd` is a subdirectory `<rel>`, `scopePaths` is set to `["<rel>/**"]`. `PolicyEngine` also canonicalizes write targets, blocking `..` traversal and symlinks pointing outside `cwd`.
- **Requires a Git repository for `editor`**: Entering `editor` with `--scope-to-cwd` when `cwd` is not inside a Git work tree (or when the relative `cwd` contains glob metacharacters `* ? [ ] { } !` or non-UTF-8 characters) fails with an explicit error.
- **Explicit `scopePaths` wins**: If `_meta.workbee.scopePaths` is supplied, `--scope-to-cwd` does not overwrite it.
- **`scout` and `verifier` are unaffected**: The cwd lock applies only to `editor`; `scout` and `verifier` keep whatever `scopePaths` the client sent (they never write inside the workspace) and do not require `cwd` to be inside a Git repository.

Over ACP, `editor` runs inside an isolated Git worktree (`useWorktree: false` is rejected), unless `--reuse-linked-worktree` reuses an existing linked worktree on a feature branch. `scout` and `verifier` never use worktrees; passing `useWorktree: true` or `keepWorktree: true` on `scout` or `verifier` is clamped to `false` and recorded in `_meta.telemetry.clampedFields`.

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
- **Ignored fields**: Every other field—including `profile`, `maxSteps`, `timeoutSecs`, `maxContextTokens`, `useWorktree`, `keepWorktree`, and `model`—as well as any allowed field with an invalid type or value is ignored and recorded as `"<field>: <reason>"` in `_meta.telemetry.ignoredDirectives`.
- **`branchName` must be a usable branch**: A directive branch is applied only when it is non-empty, does not start with `-`, contains no `..`, whitespace, or control characters, and is not `main`, `master`, or `HEAD` (also `refs/heads/main` / `refs/heads/master`). Otherwise it is ignored and recorded, and the session keeps its previous branch.

### Persistence Across Turns

- **`tags`, `workId`, and `projectId` persist across turns**: Tracking fields set or updated by a directive remain active on subsequent turns of the same ACP session (`tags` are merged into the session's tag map and re-validated as a whole; an invalid `tags` update is ignored while preserving previously stored tags).
- **Earlier turns are replayed as context**: With `[acp] carry_turns = N` (default `3`), each prompt carries the request and result of up to `N` earlier turns of the same session after the current request (requests clipped to 1,000 and results to 2,000 characters). Every turn is still a fresh broker session with the same frozen prefix, so the history never disturbs the shared KV-cache prefix. Set `0` to make turns independent.
- **`skills`, `scopePaths`, and `branchName` apply to the current turn only**: Subsequent turns without those fields revert to the session's base `skills`, `scopePaths`, and `branchName`. Directive `skills` are appended (deduplicated) to the session's `skills` and checked against `rules.max_explicit_skills` in `config.toml` (default `2`); exceeding the limit causes the directive's `skills` to be ignored.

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

When an ACP client supports `session/new._meta.workbee`, WorkBee accepts these 13 fields (unknown keys are rejected so misspelled ceilings are never silently ignored):

| Field | Type | Notes |
| :--- | :--- | :--- |
| `profile` | `"scout" \| "verifier" \| "editor"` | Bounded by `--max-profile`; overridden by `session/set_config_option`. |
| `scopePaths` | `string[]` | Relative globs restricting `editor` writes; overrides `--scope-to-cwd`. |
| `model` | `string` | Optional model identifier override. |
| `projectId` | `string` | Optional external project identifier echoed to telemetry. |
| `workId` | `string` | Optional external work item identifier echoed to telemetry. |
| `tags` | `Record<string, string>` | Opaque tracking tags forwarded verbatim to telemetry. |
| `skills` | `string[]` | Explicit skill names (capped by `rules.max_explicit_skills`, default `2`). |
| `useWorktree` | `boolean` | `false` is rejected for `editor` over ACP unless `--reuse-linked-worktree` reuses an existing linked worktree; `true` is clamped to `false` for `scout`/`verifier`. |
| `keepWorktree` | `boolean` | Whether to retain an `editor` worktree after the turn; clamped to `false` for `scout`/`verifier`. |
| `branchName` | `string` | Branch the worktree is created on, or the `tools.publishPr` push target; must not be `main`, `master`, or `HEAD`. Defaults to the reused linked worktree's branch, else `workbee/<sessionId>`. |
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
- WorkBee never commits by itself: `completedCommit` is populated **only** when the worktree's `HEAD` at session end differs from `baseCommit`, because the worker ran `git commit` or called `tools.publishPr` during the run; otherwise `completedCommit` is omitted.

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

## Code Mode Host Tools

`execute_code` exposes nine built-in host tools under `tools`, plus `mcp.<server>.<tool>()` for the downstream servers the operator declared in `[mcp.servers]`. `search_tools` returns only the tools the session's profile may call.

| Tool | Profiles | Purpose |
| :--- | :--- | :--- |
| `tools.readFile` | all | Read UTF-8 file content within the workspace, with an optional line range. |
| `tools.searchText` | all | Search with `rg --json`, a fixed-string retry, and a Rust globset fallback; 2 MB per file, 20,000-file fallback cap. |
| `tools.listFiles` | all | List workspace files, optionally filtered by path or glob. |
| `tools.readSkill` | all | Read an explicitly requested skill document. |
| `tools.readSpill` | all | Read up to 200 lines from the current session's spilled output. |
| `tools.runPreset` | all (profile allowlist) | Run an allowlisted command in the OS sandbox; `scout` has fixed read-only presets. |
| `tools.applyPatch` | `editor` | Apply a unified diff inside `scopePaths`, including new files. |
| `tools.editFile` | `editor` | Replace exact text or create a file inside `scopePaths`. |
| `tools.publishPr` | `editor` | Commit, push, and open a PR (see [Publishing an Editor Branch](#publishing-an-editor-branch-tools-publishpr)). |

Every call counts toward the 12-host-call and 10-second `execute_code` limits, except that a `tools.runPreset` or `tools.publishPr` wait is bounded by its own timeout and does not consume the JavaScript clock. `tools.publishPr` and downstream MCP servers run on the host outside the OS sandbox; every other command runs through `tools.runPreset` inside it.

## Command Presets (`tools.runPreset`)

A bee runs commands only through `tools.runPreset({ preset, args? })`, and `preset` must be one of the names its profile allows: the fixed read-only set for `scout` (`rg`, `git status`, `git diff`, `git log`), and `[presets].editor` or `[presets].verifier` from `config.toml` for the other two profiles. A bee never sees another profile's presets.

- **The bee is told the list up front.** The task message carries an `allowed_presets:` line, and the `tools.runPreset` signature returned by `search_tools` types `preset` as the union of the allowed names (`never` when the profile may run nothing).
- **A wrong name is recoverable.** A preset outside the allowlist fails that `execute_code` call with `tools.runPreset: preset '<name>' is not allowed for the <profile> profile; allowed presets: ...`, and the model gets another turn. The denial counts toward `guardrails.policyDenies`. After three such denials in a row with no successful tool call in between, the session stops with `stopReason: "policy_denied"`. Every other policy denial (a path outside the worktree, a write outside `scopePaths`, a sensitive file) still stops the session immediately.
- **Timeouts.** One preset may run for `[limits].preset_timeout_secs` (default `300`), or until the session's own timeout, whichever comes first. Time spent waiting for a preset does not count against the 10-second `execute_code` budget, which still bounds the JavaScript around it. A preset that runs out of time is killed and reported with `timedOut: true`.

---

## Security Boundaries

- **Fail-closed default**: ACP sessions without `--default-profile`, `_meta.workbee.profile`, or `session/set_config_option` always start in read-only `scout`.
- **Client `mcpServers` are never proxied**: Any `mcpServers` entries passed in ACP `session/new` are counted in `_meta.telemetry.mcpServers` for observability only. The model still sees only `search_tools` and `execute_code`, and the only downstream MCP servers a worker can reach are those the operator declared under `[mcp.servers]`.
- **Non-escalating prompts**: `<!-- workbee: {...} -->` directives can only attach tracking metadata, request bounded explicit `skills`, or narrow an already non-empty `scopePaths`.
- **Publishing egress**: `tools.publishPr` runs `git` and an authenticated `gh` on the broker host with network access, outside the OS sandbox. It is `editor`-only, requires a broker-managed or reused linked worktree, refuses `main`/`master`/`HEAD`, re-checks scope and sensitive paths, and rejects AI-tool trailers or work IDs in publish text.
- **No extra disk state**: Telemetry and transcripts stay inside `<data_dir>` under existing retention limits.
