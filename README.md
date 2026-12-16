<div align="center">
  <img src="assets/workbee-color.svg" alt="WorkBee Logo" width="120" height="120" />
  <h1>WorkBee</h1>
  <p><strong>Lightweight single-binary Rust ACP/MCP subagent swarm harness with fail-closed OS sandboxes, QuickJS Code Mode, and KV-cache governance.</strong></p>
  <p>
    <a href="https://github.com/smile-minecraft/WorkBee/releases/latest"><img src="https://img.shields.io/github/v/release/smile-minecraft/WorkBee" alt="Latest Release" /></a>
    <a href="https://github.com/smile-minecraft/WorkBee/actions/workflows/ci.yml"><img src="https://github.com/smile-minecraft/WorkBee/actions/workflows/ci.yml/badge.svg" alt="CI" /></a>
    <a href="#license"><img src="https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg" alt="License: MIT OR Apache-2.0" /></a>
    <a href="https://www.rust-lang.org/"><img src="https://img.shields.io/badge/Rust-1.95%2B-orange.svg" alt="Rust 1.95+" /></a>
    <a href="llms.txt"><img src="https://img.shields.io/badge/llms.txt-ready-10b981.svg" alt="llms.txt" /></a>
  </p>
  <p>
    English | <a href="README.zh-TW.md">繁體中文</a> | <a href="README.zh-CN.md">简体中文</a> | <a href="README.ja.md">日本語</a> | <a href="README.ko.md">한국어</a>
  </p>
  <p>
    <a href="#architecture">Architecture</a> ·
    <a href="#worker-modes--safety-boundaries">Worker Modes</a> ·
    <a href="#quick-start">Quick Start</a> ·
    <a href="#mounting-workbee">ACP &amp; MCP</a> ·
    <a href="#configuration">Configuration</a> ·
    <a href="docs/integration.md">Integration Guide</a>
  </p>
</div>

WorkBee is the parallel worker-bee execution layer that runs under a main AI coding agent (such as **Claude Code**, **Codex CLI**, **Cursor**, **OpenCode**, **Pi**, **Antigravity**, or **T3 Code**), not an interactive chat agent of its own. Shipped as a single Rust binary, it serves both an **ACP v1 agent** and an **Orchestrator MCP server** built for high-concurrency subagent swarms — executing fast models inside fail-closed OS sandboxes with deterministic prompt-cache governance (one frozen prefix across modes, rolling `cache_control` breakpoints, compaction anchors), host resource ceilings, and zero system-disk buildup.

## Features

- **Single binary, dual protocol faces**: One `workbee` executable serves ACP v1 over stdio (`workbee`), the Orchestrator MCP server (`workbee mcp`), and the shared local Unix Domain Socket broker (`workbee --broker`) by re-executing itself on demand.
- **Fail-closed OS sandboxing**: Enforces macOS Seatbelt (`.sb`) and Linux Landlock/`rlimit` isolation with `process_group(0)` process-tree cleanup, canonicalized `scopePaths` boundaries, and one generic worker with a `readOnly` switch (`readOnly: true` mounts the repository read-only, creates no worktree, and refuses file-writing tools; `readOnly: false` is the full read → edit → self-verify → publish loop).
- **Embedded Code Mode sandbox**: Exposes only two fixed agent tools (`search_tools` and `execute_code`) backed by `rquickjs` (QuickJS-NG), pre-flight validation, 64 MiB / 60s / 64-host-call caps, output spill, and **20/21** built-in host tools (**14** for a read-only worker, **21** for a read-write worker, **20** when `allowPublishPr` is off).
- **Autonomous read-write publishing**: a read-write bee (`readOnly: false`) works in an isolated, reused linked, or in-place workspace, can create, edit, patch, restore, move, and delete files (`tools.writeFile`, `tools.editFile`, `tools.applyPatch`, `tools.gitRestore`, `tools.moveFile`, `tools.deleteFile`), inspect spilled output (`tools.readSpill` ranges, tail, and literal/regex search), run stateless structured diagnostics (`tools.diagnostics`), and commit, push a feature branch, and open a pull request with `tools.publishPr`, guarded by scope, protected-branch, secret-path, and commit-message checks. A read-only bee (`readOnly: true`) gets none of the write half: the OS sandbox mounts the repository read-only, only `session_tmp_dir` stays writable, no worktree is created, and `publishPr` is refused.
- **Prompt-cache governance**: One frozen prefix for every mode — Block 1b renders all built-in tool signatures, so a read-only and a read-write bee share the same `prefix_hash` and `prompt_cache_key` (`[llm] prompt_cache_key_mode = "auto"`); the dynamic `User #1` tail is ordered by stability (`allowed_presets`, `read_only`, sorted `[EXPLICIT_SKILLS]` first; `[REPO_HEAD]`, `worktree`, `work_id`, `session_id` last); rolling `cache_control` breakpoints (at most 4, de-duplicated) plus a compaction `[CONTEXT_HANDOFF]` anchor keep long sessions warm; compaction summaries keep the frozen tools schema (`tool_choice: "none"`, one plain-text retry on a 4xx) and prune in batches of at least `[compaction].min_prune_reclaim_tokens` tokens (default `4096`); Anthropic `LlmUsage.input` normalises to total prompt tokens so `prompt_cache_read_ratio` stays in `[0, 1]`. It also keeps `.workbee/RULES.md` capped at 1,500 tokens, detects drift with a `blake3` Prefix Hash Guard, trips on repeated errors via Loop Breaker, and serves read-only hits from broker RAM.
- **Host protection and bounded storage**: Separates I/O (`max_io_concurrency = 32`) and local heavy execution (`max_exec_concurrency = 8`) pools, throttles exec permits under RAM pressure (`min_free_ram_ratio = 0.20`), verifies macOS `/Volumes/` mountpoints before writing, and bounds retention with `workbee gc`.

## Architecture

### 1. Dual-Protocol & Shared Broker Topology

Every client face — ACP v1 stdio, Orchestrator MCP, or CLI — connects to one shared local Unix Domain Socket daemon (`workbee --broker`) arbitrated by `broker.lock`, enforcing host-wide concurrency, RAM pressure gates, and shared read caching.

```mermaid
flowchart TB
    subgraph Callers["Main Agents & Operators"]
        ACPClient["T3 Code / ACP Clients"]
        MCPClient["Claude Code / Codex / Cursor / OpenCode / Pi"]
        CLI["Terminal Operator (workbee run / status / ps)"]
    end

    subgraph Entrypoints["Single Binary (workbee)"]
        ACP["workbee (ACP v1 stdio)"]
        MCP["workbee mcp (4 fixed tools)"]
        CMD["CLI Subcommands"]
    end

    subgraph Broker["Shared Local Broker (workbee --broker · UDS + broker.lock)"]
        Pools["Dual Semaphores (I/O <= 32 · Exec <= 8)"]
        RAM["RAM Pressure Gate (min_free_ram_ratio = 0.20)"]
        Cache["RAM-Only Read Cache"]
        WT["Git Worktree & GC Manager"]
    end

    subgraph Runtime["Worker Bees & External Services"]
        Bees["Worker Bees (read-only · read-write)"]
        LLM["LLM Endpoint (Magpie / Ollama / OpenAI / Anthropic / Gemini)"]
        Storage["Bounded Data Dir (telemetry.jsonl · transcripts · spills · worktrees)"]
    end

    ACPClient --> ACP
    MCPClient --> MCP
    CLI --> CMD
    ACP --> Broker
    MCP --> Broker
    CMD --> Broker
    Pools --> Bees
    RAM --> Pools
    Cache --> Bees
    WT --> Bees
    Bees --> LLM
    Broker --> Storage
```

### 2. Single-Bee Code Mode & Fail-Closed Sandbox Pipeline

Each worker bee runs a deterministic prompt prefix for high KV-cache hit rates and exposes only `search_tools` and `execute_code` to the model. JavaScript runs inside embedded QuickJS-NG (`rquickjs`), bridging into host tools protected by canonicalized `scopePaths` and fail-closed OS sandboxing.

```mermaid
flowchart LR
    Prefix["Frozen Prompt Prefix (.workbee/RULES.md <= 1,500 tokens + blake3 Hash Guard)"]
    Model["Fast LLM Loop (search_tools + execute_code)"]
    Breaker["Loop Breaker (trips on repeated errors)"]
    JS["rquickjs Code Mode (Pre-flight · 64 MiB · 60s · 64 host calls · output spill)"]
    Bridge["Host Tool Bridge (21 tools: readFiles · gitShow · gitRestore · editFile · diagnostics · runPreset · publishPr · ...)"]
    Sandbox["Fail-Closed OS Sandbox (macOS Seatbelt .sb / Linux Landlock + rlimit · process_group(0) · scopePaths)"]

    Prefix --> Model
    Model --> JS
    Model -. "repeated failure" .-> Breaker
    JS --> Bridge
    Bridge --> Sandbox
    Sandbox -- "bounded output / spill ref" --> JS
    JS -- "step result" --> Model
```

### 3. Parallel Swarm & Autonomous Worker Lifecycle

An orchestrator fans out disjoint tasks via `bee_spawn` (or ACP sessions), lets read-write bees work in isolated Git worktrees with sandboxed preset verification, and collects compact summaries with pairwise `git merge-tree` conflict dry runs before reviewing and merging.

```mermaid
sequenceDiagram
    participant Orchestrator as Main Agent
    participant Broker as WorkBee Broker
    participant ReadOnly as Read-Only Bees
    participant Worker as Read-Write Bees
    participant GitHub as Remote Git / PR

    Orchestrator->>Broker: bee_spawn (parallel batch + disjoint scopePaths)
    Broker->>ReadOnly: Allocate I/O permits (readOnly: true)
    Broker->>Worker: Allocate isolated Git worktrees + exec permits
    ReadOnly-->>Broker: Compact findings / review verdicts
    Worker->>Worker: Edit scoped files + runPreset inside OS sandbox
    opt allowPublishPr enabled
        Worker->>GitHub: tools.publishPr (scope, branch & secret checks -> push + open PR)
    end
    Worker-->>Broker: changedFiles, presetRuns, worktree & branch
    Orchestrator->>Broker: bee_status (batchId)
    Broker-->>Orchestrator: Compact summary + pairwise mergeConflicts dry run
    Orchestrator->>GitHub: Independent review & merge PR
```

## Worker Modes & Safety Boundaries

One generic worker runs both modes — the same binary, the same 21 built-in host tools, and one unified `[presets].allow` command allowlist. `readOnly` is orthogonal to the other parameters: `budget` (`quick` | `standard` | `deep`), `allowPublishPr` (boolean), and `scopePaths`.

| Mode | Filesystem Access | Built-in Tools | Command Execution | Git Worktree | `tools.publishPr` | Network Egress | Typical Use Case |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| `readOnly: true` (ACP fail-closed option via `--default-read-only` / `--require-read-only`) | Read-only (the OS sandbox mounts the repository read-only; only `session_tmp_dir` is writable) | **14** (read, search, symbols, read-only git + `gitShow`, `runPreset`, `diagnostics`) | `[presets].allow` commands that need no write | None | Disabled | Blocked by default | Codebase mapping, symbol search, impact analysis, multi-angle diff review |
| `readOnly: false` (MCP default) | Read/write (writes strictly within `scopePaths`) | **21** (`readOnly` tools + scoped writes, `gitRestore`, `publishPr`; **20** if `allowPublishPr` is off) | `[presets].allow` build/test presets | Isolated, reused linked, or in-place | Optional (guarded by `[permissions]` & `allowPublishPr`) | Blocked by default in sandbox; broker-mediated only for `publishPr` | Parallel feature implementation, refactors, bugfixes |

**Built-in Host Tools (21)** — every signature is embedded directly in the frozen prompt prefix for every mode, so an allowlist or a mode switch never moves the cache prefix (see [Code Mode Host Tools](docs/integration.md#code-mode-host-tools) for full semantics):

- **All workers (`readOnly: true` and `false` — 14)**: `readFile`, `readFiles`, `searchText`, `getOutline`, `findSymbols`, `listFiles`, `readSkill`, `readSpill` (line ranges, `tailLines`, and literal/regex `query` search with context), `gitStatus`, `gitDiff`, `gitLog`, `gitShow` (read-only historical commit diff or file version at `rev`), `runPreset` (one shared `[presets].allow` allowlist), and `diagnostics` (stateless structured checks for `cargo`, `tsc`, `ruff`, `mypy`, `go`, `eslint`, `biome`, `gradle`, `mvn`, `swift` gated by `PresetAllowlist` inside the OS sandbox).
- **Read-write workers only (`readOnly: false`, +7)**: `gitRestore` (safe single-file restore inside `scopePaths` via read-only blob read + atomic write), `applyPatch`, `editFile`, `writeFile`, `deleteFile`, `moveFile`, and `publishPr` (when `allowPublishPr` resolves `true`).

**Legacy roles are still accepted, each with a deprecation warning**: `scout` and `verifier` map to `readOnly: true`, `editor` to `readOnly: false`. That covers MCP `bee_spawn.profile`, the ACP `profile` config option and `--default-profile` / `--max-profile` flags, `[acp] default_profile` / `max_profile`, `[limits].scout_max_steps`, `[llm.profiles.*]`, and the old `[presets].scout` / `editor` / `verifier` lists.

## Quick Start

### Let Your AI Agent Install WorkBee

Already inside **Claude Code**, **Codex CLI**, **Cursor**, **OpenCode**, **Antigravity**, or **T3 Code**? Copy and paste this prompt to let your agent detect your OS, install WorkBee, wire Magpie or your existing LLM setup, verify with `doctor`, and connect itself:

````text
Install and configure WorkBee on this machine by following https://raw.githubusercontent.com/smile-minecraft/WorkBee/main/docs/agent-install.md:
1. Detect my OS (macOS, Linux, or Windows via WSL2; block WSL1 and tell me to upgrade) and install `workbee` (Homebrew on macOS, shell installer on Linux, or `install-wsl.ps1` on Windows).
2. Check for Magpie first (`magpie status` / `127.0.0.1:3425`): if present, install `magpie-agent-workbee` (`magpie plugin add npm:magpie-agent-workbee`, or `./integrations/magpie-agent-workbee` from a local checkout) and wire WorkBee to a Magpie model or `group/*` route; otherwise run `workbee init -y --json` for Ollama/LM Studio or ask me for my endpoint and env-var/file key reference (never paste plaintext API keys or run `sudo` silently).
3. Verify with `workbee doctor --json`, ask before editing my main-agent config via `workbee connect --write --install-skill` (or print `workbee connect --wsl` JSON on Windows), and run a quick `workbee run --read-only --json "Summarize this repository in 3 bullets"` smoke check.
````

See [docs/agent-install.md](docs/agent-install.md) for the full agent specification and safety rules.

### Install

WorkBee ships on [GitHub Releases](https://github.com/smile-minecraft/WorkBee/releases/latest) with prebuilt binaries for macOS (`aarch64-apple-darwin`, `x86_64-apple-darwin`) and Linux (`x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`, `x86_64-unknown-linux-musl`, `aarch64-unknown-linux-musl`), plus `workbee-installer.sh`, `workbee.rb`, `install-wsl.ps1` (starting in `v0.3.1`), and `sha256.sum`. The Homebrew tap [`smile-minecraft/homebrew-tap`](https://github.com/smile-minecraft/homebrew-tap) is live, Homebrew (`macOS arm64`) is verified on hardware, and CI (`installer-smoke` on `ubuntu-latest`) automatically validates the Linux tarball and installer (`--version`, `doctor --offline --json`, and config-free ACP `initialize`), alongside `windows-check` (including `install-wsl.ps1` mock tests) and `magpie-plugin-test`.

| Route | Command | When it fits |
| :--- | :--- | :--- |
| Homebrew (macOS / Linuxbrew) | `brew install smile-minecraft/tap/workbee` | Everyday installs and `brew upgrade workbee` |
| Shell installer (macOS / Linux) | `curl --proto '=https' --tlsv1.2 -LsSf https://github.com/smile-minecraft/WorkBee/releases/latest/download/workbee-installer.sh \| sh` | Clean Linux or macOS hosts without Homebrew; installs into `$CARGO_HOME/bin` (`~/.cargo/bin`); re-run to upgrade |
| Windows 10/11 (WSL2) | `irm https://github.com/smile-minecraft/WorkBee/releases/latest/download/install-wsl.ps1 \| iex` | One-step PowerShell setup inside WSL2 (`v0.3.1+`, or `.\scripts\install-wsl.ps1` from a repo checkout) |
| Cargo binstall (`v0.3.1+`) | `cargo binstall workbee` | Prebuilt GitHub Release `.tar.gz` install via `cargo-binstall` |
| From source | `cargo install --path crates/workbee-cli` | Building locally from a checked-out repo (requires Rust `>= 1.95`) |

> Release artifacts are produced by `.github/workflows/release.yml`, which `cargo-dist` (`0.34.0`) generates from `dist-workspace.toml`. CI checks that the committed workflow stays in sync via `dist generate --mode=ci --check`. `install-updater` stays disabled so releases remain a single `workbee` executable; upgrade via `brew upgrade workbee` or by re-running `workbee-installer.sh`.

### Step 1 — Configure with `workbee init` (or Magpie)

```sh
workbee init                      # terminal: detects Magpie, Ollama, LM Studio, then asks
workbee init --preset local       # local Ollama/LM Studio models, free, no key
workbee init --preset per-role \
  --llm-scout-model cheap-model --llm-editor-model mid-model --llm-verifier-model strict-model
workbee doctor --json
```

`workbee init` writes `~/.config/workbee/config.toml` (or `$WORKBEE_CONFIG`) and prepares the data directory (`~/.workbee` by default, or `WORKBEE_DATA_DIR` / `--data-dir`; on macOS any `/Volumes/...` path is verified as a real mountpoint first, so an unmounted drive fails closed instead of writing to the system disk). It probes the local **Magpie** gateway (`127.0.0.1:3425/v1` or `WORKBEE_MAGPIE_URL`) first, ahead of Ollama (`127.0.0.1:11434`) and LM Studio (`127.0.0.1:1234`), splits Magpie entries into models and `group/*` route groups, and reports which common API-key environment variables are set — names only: a key value is never read, printed, or written; `[llm]` stores only where to find it (`api_key_env`, a `0600` `api_key_file`, or `api_key_command`). Presets: `local`, `cloud` (one endpoint from your `--llm-*` flags), `per-role` (writes the legacy `[llm.profiles.scout|editor|verifier]` routing — cheap scout, mid editor, strict verifier — still honoured with a deprecation warning), and `custom`. Non-interactive runs (`-y`) also support `--llm-protocol <openai_chat|openai_responses|anthropic_messages|google_gemini>`, `--llm-api-key-file <PATH>`, `--llm-scout-model`, `--llm-editor-model`, `--llm-verifier-model`, and `--json` (there is still no plaintext key flag). Before writing, init smoke-tests the selected endpoint: one minimal bee must complete a real `execute_code` (QuickJS `tools.*`) round-trip (`--skip-smoke-test` skips the test). On a terminal without `--llm-*` flags it asks for the endpoint (offering `magpie plugin add npm:magpie-agent-workbee` first when Magpie is running); on a non-terminal without `-y` it fails with a named remedy. `workbee doctor` then verifies the platform (blocking WSL1), sandbox backend, `git`, `rg`, executable, `config.toml`, `data_dir`, LLM endpoint (including diagnosing an offline Magpie gateway; `--offline` warns instead of failing), and the running broker.

### Magpie Agent Plugin (`magpie-agent-workbee`)

If you use [Magpie](https://usemagpie.ai), WorkBee includes a zero-dependency descriptor plugin in [`integrations/magpie-agent-workbee/`](integrations/magpie-agent-workbee/README.md):

```sh
magpie plugin add npm:magpie-agent-workbee          # from npm
magpie plugin add ./integrations/magpie-agent-workbee # from a local repository checkout
magpie workbee group/default                        # or pick a model on Magpie's Agents page
magpie workbee disconnect                           # restores config.toml byte-for-byte
```

- **In-place TOML sync & masked `api_key`**: Magpie 0.4.0 writes `llm.base_url`, `llm.protocol` (`openai_chat`), `llm.model`, and the gateway `llm.api_key` directly into `~/.config/workbee/config.toml` (no bridge process, `selection.json`, `state.json`, or `magpie.key`) and restores those bytes verbatim on disconnect. WorkBee masks `api_key` in `Debug`, `config show`, `doctor`, and logs (`WORKBEE_LLM_API_KEY` still overrides it); keep `config.toml` at `0600`.
- **Magpie Library sync (`~/.config/workbee/managed/`)**: Magpie writes `managed/AGENTS.md` (marker lines stripped, appended to the frozen system prompt), `managed/skills/` (symlinked and prepended to `[rules] skill_dirs`), and `managed/mcp.json` (stdio and streamable HTTP servers). Managed MCP names containing hyphens are normalized automatically (for example `mc-asset` → `mc_asset`), and managed servers expose tools **only to read-only sessions by default**. Grant read-write access in `config.toml` with `[mcp.policy.<name>]` (for example `editor_allow_all = true` or `editor_allow = ["tool_name"]`).
- **Session headers & broker restart**: WorkBee sends `User-Agent: workbee/<version>` on HTTP calls and attaches `X-Magpie-Session: <sessionId>` to every bee completion request. After syncing in Magpie, run `workbee broker restart` when no bees are active so the broker picks up the new model.
- **Upgrading from 0.3.x**: Disconnect **before** upgrading (`magpie workbee disconnect` while 0.3.x is still installed so the bridge restores `[llm]` and deletes `magpie.key`), verify `workbee config validate`, then install 0.4.0 and re-select your model. See [Magpie integration](docs/integration.md#magpie-agent-plugin-magpie-agent-workbee) for manual cleanup if you already upgraded.

### Step 2 — Connect your main agent with `workbee connect`

```sh
workbee connect                        # preview: prints targets, writes nothing
workbee connect --write --install-skill
workbee connect --wsl                  # inside WSL2: print Windows-side MCP/ACP bridge JSON
workbee connect --remove               # undo the entry again
```

`workbee connect` detects Claude Code, Codex CLI, and Cursor on this machine and prints the exact MCP entry and target file for each (`~/.claude.json`, `~/.codex/config.toml`, `~/.cursor/mcp.json`); other main agents (Gemini CLI, OpenCode, Pi, VS Code) get printed manual setup. Only `--write` touches files: it backs up the original first and adds only the `workbee` entry, leaving every other setting byte-identical. `--install-skill` additionally installs the `workbee-swarm` dispatch guide into the agent's skill directory — when to fan out bees, when to do the work yourself, and how to converge with `bee_status`. On Windows with WSL2, `workbee connect --wsl [<DISTRO>]` prints the Windows-side `wsl.exe` MCP and ACP JSON pointing directly at the absolute WSL binary path (never via `bash -lc`, print-only).

### Step 3 — Run your first swarm

Your main agent now sees the four orchestrator tools (`bee_spawn`, `bee_status`, `bee_cancel`, `bee_broker_info`). Three 60-second patterns:

1. **Map an unfamiliar repository** — spawn three read-only bees (`readOnly: true`) in one batch ("map the entry points", "map the tests", "map the build/config"), each with disjoint `scopePaths`, then wait for all of them and stitch the maps together.
2. **Fix different modules in parallel** — one read-write bee (`readOnly: false`) per module, each scoped to its own files and branch; review each diff, re-run its verification, then merge.
3. **Review one diff from several angles** — run read-only bees (`readOnly: true`) concurrently over the same diff with different lenses (correctness, security, tests), then synthesize one verdict yourself.

From the terminal, `workbee run "Summarise this repository"` runs a single bee the same way.

### Operator Commands

| Command | What it does |
| :--- | :--- |
| `workbee status` | Interactive TUI tree of **broker → caller → work item → bee**: which orchestrator (client name from the ACP/MCP handshake, pid, and the process that launched it) summoned each bee, the `workId`/`projectId` it works on, its profile, state, steps, tokens and prompt. `c` cancels the selected bee, `m` opens the Mermaid page, `a` toggles finished bees. `--text`, `--mermaid`, `--html [PATH] [--open]` and `--json` print the same tree without a terminal; the HTML page loads Mermaid from the jsDelivr CDN, so offline it shows the diagram source and the table only. Never starts a broker. |
| `workbee ps [-a] [--json]` | The same bees as a table. |
| `workbee run "<task>" [--read-only --keep-worktree --scope 'src/**' --work-id W-1]` | Runs one bee from the terminal, streams its steps to stderr and prints its result (`-` reads the task from stdin). Ctrl-C cancels it. |
| `workbee cancel <session>... [--cleanup]` | Cancels running bees. |
| `workbee logs [-n 100] [-f]` | Prints the daemon log, `<data_dir>/logs/broker.log` (rotated at `[broker] log_max_mb`). |
| `workbee broker status\|start\|stop\|restart [--force]` | Inspects or controls the shared daemon. `stop` refuses while bees run unless `--force` cancels them; `restart` applies `config.toml` changes. |
| `workbee config show\|path\|validate` | Prints the effective configuration with its source, environment overrides and fingerprint; validation rejects unknown keys. |
| `workbee worktrees list\|diff <session>\|drop <session>` | Reviews and removes worktrees kept by read-write bees (`diff` includes uncommitted and new files; `drop` refuses while the bee runs). |
| `workbee transcripts list\|show <session> [--full]` | Reads persisted session transcripts. |
| `workbee inspect <session> [--json]` | Profiles one session step by step (tokens, cache hits, tool latency, spills). Never starts a broker. |
| `workbee usage [--days 7] [--json]` | Tokens per day and model from `telemetry.jsonl`, with cost estimates when `[llm.pricing]` is set. |
| `workbee init [--preset local\|cloud\|per-role\|custom] [--llm-protocol P] [--llm-api-key-file PATH] [--llm-scout-model M --llm-editor-model M --llm-verifier-model M] [--skip-smoke-test] [--json] [-y]` | Setup (Step 1 above): probes Magpie, Ollama, and LM Studio, smoke-tests one real `execute_code` round-trip, then writes `config.toml`. |
| `workbee connect [--write] [--remove] [--install-skill] [--wsl [<DISTRO>]]` | Connect (Step 2 above): preview/apply/remove the `workbee` MCP entry in Claude Code, Codex CLI, and Cursor, or print Windows WSL2 bridge JSON. |
| `workbee doctor [--json] [--offline]` | Diagnostics (Step 1 above), including Magpie gateway checks. |
| `workbee gc [--dry-run] [--json]` | Reclaims stale worktrees, leaked spills and expired transcripts. Sessions a running broker still owns are left alone. |
| `workbee completions <bash\|zsh\|fish\|…>` | Prints a shell completion script. |
| `workbee` / `workbee mcp` / `workbee --broker` | ACP v1 over stdio (default), the Orchestrator MCP server, and the broker daemon (normally started on demand). |

## Mounting WorkBee

### T3 Code (ACP agent)

T3 Code communicates over ACP v1 stdio. Configure a custom agent pointing at `workbee` with no arguments:

```json
{
  "agents": {
    "workbee": {
      "command": "workbee",
      "args": []
    }
  }
}
```

The agent reports `agentInfo { name: "workbee", version }`, defaults sessions to a read-write worker (`default_read_only = false`, `require_read_only = false`, `scope_to_cwd = true`, `keep_worktree = true`, `reuse_linked_worktree = true`) with writes bounded by `scopePaths` (defaulting to `cwd`) and the OS sandbox, streams per-step `session/update` progress, and honours `session/cancel` immediately (pass `--require-read-only` for a strictly read-only agent). Generic ACP clients get their launch defaults from the `[acp]` section of `config.toml` (`default_read_only`, `require_read_only`, `scope_to_cwd`, `keep_worktree`, `reuse_linked_worktree`), which `--default-read-only`, `--require-read-only`, `--scope-to-cwd`, `--keep-worktree`, and `--reuse-linked-worktree` (or `WORKBEE_DEFAULT_READ_ONLY`, `WORKBEE_REQUIRE_READ_ONLY`, `WORKBEE_SCOPE_TO_CWD`, `WORKBEE_KEEP_WORKTREE`, `WORKBEE_REUSE_LINKED_WORKTREE`) override per registration. They can switch the boolean `readOnly` option and `budget` (`quick`, `standard`, `deep`) via `session/set_config_option`, and attach non-escalating per-task tracking and scope narrowing with a `<!-- workbee: {...} -->` prompt directive on its own line, even after an orchestrator's preamble. After each read-write turn the agent also reports in plain text where the changes are: the kept worktree, branch, commits, and changed files; a read-write worker can commit, push, and open a PR explicitly with `tools.publishPr`. `_meta.workbee` accepts `readOnly`, `scopePaths`, `model`, `projectId`, `workId`, `tags`, `skills`, `useWorktree`, `keepWorktree`, `branchName`, `maxSteps`, `maxContextTokens`, `timeoutSecs`, and `allowPublishPr` (default on over ACP, also switchable via the boolean session config option or narrowed off by a prompt directive, always under the `[permissions] allow_publish_pr` ceiling); every ceiling is clamped to `config.toml` and any narrowing is reported back in `_meta.telemetry.clampedFields`.

See the [Integration Guide](docs/integration.md) for T3 Code read-only registration (`workbee-readonly` via `--require-read-only`) and single-entry dynamic examples (`readOnly`, `budget`, `allowPublishPr`), directive narrowing rules, prompt-cache behavior, and when to choose ACP vs. `bee_spawn` MCP.

### Claude Code / OpenCode / Codex / Pi (Orchestrator MCP)

Orchestrator agents dispatch swarms through four MCP tools (`bee_spawn`, `bee_status`, `bee_cancel`, `bee_broker_info`). Each `bee_spawn` task picks its bee's mode with `readOnly` (`false` by default) and its publishing rights with `allowPublishPr`: omitted means `false`, so MCP read-write bees leave a clean worktree and branch for the orchestrator to commit, push, and open the PR itself (set `true` only when the bee should publish its own PR); `[permissions] allow_publish_pr = false` in `config.toml` caps every transport, and ACP sessions default to publishing with `_meta.workbee.allowPublishPr`, the session config option, or a prompt directive able to narrow it off. To collect a finished swarm, query `bee_status` by `batchId`: it defaults to a compact per-bee summary — broker-computed `changedFiles`, `presetRuns`, stop reason/detail, pairwise `mergeConflicts` dry runs — while `sessionIds` queries keep the full detail, and a task's optional `outputSchema` makes the bee's final answer validated JSON (`structuredOutput`). Configure `workbee mcp`:

```json
{
  "mcpServers": {
    "workbee": {
      "command": "workbee",
      "args": ["mcp"],
      "env": {
        "WORKBEE_DATA_DIR": "/Volumes/YourExternalDrive/WorkBeeData"
      }
    }
  }
}
```

The MCP surface is deliberately fixed at those four tools: nothing that could edit `config.toml`, widen the sandbox, or open the network is exposed.

### Sharing One Broker

Every client — ACP or MCP, across any number of processes — shares the same daemon per runtime directory (`/tmp/workbee-<uid>` by default, or `WORKBEE_RUNTIME_DIR`). Start-up is arbitrated by `broker.lock`, so 20 concurrent clients launch exactly **one** broker. Both protocol faces can drive the same broker concurrently without interfering.

Run `workbee --broker` explicitly only to pre-warm the daemon or supervise it under a process manager.

### Standalone & External Trackers

WorkBee runs standalone with zero external dependencies and never reads or writes any external tracker database. External systems such as SmileWork integrate one-way: callers pass `workId`, `projectId`, and opaque `tags` (`bee_spawn`, `_meta.workbee`, or `<!-- workbee: {...} -->`), WorkBee emits them verbatim alongside `completedCommit` into `<data_dir>/telemetry.jsonl` (`schemaVersion: 1`), `bee_status`, and `_meta.telemetry`, and the tracker ingests `telemetry.jsonl` read-only. Details are in the [Integration Guide](docs/integration.md).

## Configuration

Everything lives in `config.toml` (`~/.config/workbee/config.toml`, or `WORKBEE_CONFIG`). Unknown keys are rejected, so a typo fails loudly instead of being ignored. Environment variables remain available as per-process overrides, and `workbee config show` lists which ones are active.

```toml
[llm]
base_url = "http://127.0.0.1:4000/v1"   # OpenAI-compatible; without it bees report runner_unavailable
model = "fast-coder"
api_key_env = "MY_LLM_KEY"              # or api_key_file = "~/.config/workbee/llm.key"
                                        # or api_key_command = ["security", "find-generic-password", "-s", "llm", "-w"]
max_retries = 2                         # transport errors, 408/409/429 and 5xx, honouring Retry-After
stream_idle_timeout_secs = 120

[llm.profiles.editor]                   # legacy per-role routing (scout / verifier / editor); still honored with a deprecation warning
model = "strong-coder"

[llm.pricing]                           # optional, USD per million tokens, for `workbee usage`
input_per_mtok = 0.5
output_per_mtok = 1.5

[limits]
daily_token_budget = 5_000_000          # optional: admission ceiling; running bees count at today's average

[broker]
idle_timeout_secs = 300                 # 0 keeps the daemon alive
log_level = "info"
log_max_mb = 5

[presets]
allow = ["rg", "git status", "git diff", "git log", "cargo test", "cargo clippy", "bun test"]  # one allowlist shared by every worker

[acp]
carry_turns = 3                         # earlier ACP turns replayed into a follow-up (0 = independent turns)
default_read_only = false               # session mode when the client names neither `readOnly` nor `_meta.workbee`
require_read_only = false               # pin every session to `readOnly: true`; read-write requests are refused
```

- **One daemon, one configuration.** Every client shares one broker, and the broker uses the configuration it loaded at start. It reports a fingerprint of that configuration; a client whose own differs logs a warning, and `workbee status`, `workbee broker status` and `workbee doctor` show it. Run `workbee broker restart` after editing `config.toml`.
- `WORKBEE_LLM_BASE_URL` and `WORKBEE_LLM_MODEL` override `[llm] base_url` / `model`; `WORKBEE_DATA_DIR` overrides `storage.data_dir` (falling back to `~/.workbee`); `WORKBEE_RUNTIME_DIR` overrides `/tmp/workbee-<uid>` for `broker.sock` and `broker.lock`.
- `WORKBEE_DEFAULT_READ_ONLY`, `WORKBEE_REQUIRE_READ_ONLY`, `WORKBEE_SCOPE_TO_CWD`, `WORKBEE_KEEP_WORKTREE`, and `WORKBEE_REUSE_LINKED_WORKTREE` override the `[acp]` launch defaults (same as `--default-read-only`, `--require-read-only`, `--scope-to-cwd`, `--keep-worktree`, `--reuse-linked-worktree`). The legacy `WORKBEE_DEFAULT_PROFILE` / `WORKBEE_MAX_PROFILE` pair and `--default-profile` / `--max-profile` still map `scout`/`verifier` to read-only and `editor` to read-write, each with a deprecation warning.
- `[budgets.quick]`, `[budgets.standard]`, and `[budgets.deep]` override built-in `budget` scaling (`1/3` with an 8-step floor, `2/3`, `1x`), always clamped to `[limits]`.
- `[mcp.servers.<name>]` lets workers call that stdio or streamable HTTP (`url`) MCP server's tools from Code Mode as `mcp.<name>.<tool>()`, filtered by mode (and `[mcp.policy.<name>]` controls read-write access for servers imported from Magpie's `managed/mcp.json`). Only the operator can declare or allowlist servers; see [Downstream MCP Servers](docs/integration.md#downstream-mcp-servers-in-code-mode-mcpservers).
- `.workbee/RULES.md` at a repository root provides concise, hash-versioned worker rules (capped at 1,500 tokens). `AGENTS.md` and `skills/` directories are not auto-loaded into the shared prefix by default.

## Workspace Layout

- `crates/workbee-core`: Types, `PolicyProfile`, config/storage/GC, `RULES.md`/skill loader, frozen prompt prefix, Prefix Hash Guard, Loop Breaker, and Telemetry/Transcript v1 schemas.
- `crates/workbee-sandbox`: macOS Seatbelt (`.sb`) and Linux Landlock/`rlimit` sandboxing with `process_group(0)` process-tree cleanup.
- `crates/workbee-codemode`: Embedded `rquickjs` (QuickJS-NG) sandbox, pre-flight checker, MCP (`rmcp`) bridge, and tool index.
- `crates/workbee-broker`: Local Unix Domain Socket broker, dual semaphores, RAM pressure gate, RAM-only read cache, and Git worktree/GC manager.
- `crates/workbee-acp`: Stable ACP v1 agent implementation, thin stdio shim, `subagent_update` streaming, and optional `unstable_protocol_v2` router hook.
- `crates/workbee-mcp`: Thin Orchestrator MCP server (`bee_spawn`, `bee_status`, `bee_cancel`, `bee_broker_info`).
- `crates/workbee-cli`: Single binary entrypoint (`workbee`, `workbee mcp`, `workbee --broker`, `workbee status`, `workbee run`, `workbee ps`, `workbee broker`, `workbee config`, `workbee init`, `workbee doctor`, `workbee gc`). The package is named `workbee` so `cargo-dist` publishes an executable called `workbee`, while the directory retains the `-cli` suffix.

### On Windows: use WSL2

Native Windows binaries are not published yet: the fail-closed sandbox is macOS Seatbelt / Linux Landlock only. On Windows, install and run WorkBee **inside WSL2** with the one-step PowerShell installer (`install-wsl.ps1`, shipped with `v0.3.1+` releases, or `.\scripts\install-wsl.ps1` from a repo checkout):

```powershell
# In PowerShell (once, if WSL2 is not installed yet, run as administrator: wsl --install)
irm https://github.com/smile-minecraft/WorkBee/releases/latest/download/install-wsl.ps1 | iex
```

`install-wsl.ps1` supports `-Distro`, `-Version`, `-SkipDoctor`, and `-NonInteractive`; it blocks WSL1 distros (`wsl --set-version <distro> 2`), verifies `curl` and `git` without ever running `sudo`, installs the Linux binary inside WSL2, and runs `workbee --version` and `workbee doctor --offline`.

To wire a **Windows-side main agent** (Claude Code, Cursor, Codex, T3 Code) to WorkBee inside WSL2, run `workbee connect --wsl [<DISTRO>]` inside WSL2. It prints the MCP and ACP `wsl.exe` bridge JSON pointing directly at the absolute WSL binary path (never via `bash -lc`, so `.bashrc` output cannot break stdio JSON-RPC; print-only, writes nothing). If using Magpie on Windows with WorkBee in WSL2, enable **"Share on local network"** in Magpie or set `networkingMode=mirrored` in `%USERPROFILE%\.wslconfig`.

`workbee doctor` verifies the platform before anything else: WSL1 is a blocking failure (it has no namespaces, so Landlock cannot work); WSL2 passes.

Limitations inside WSL2:

- Bees run presets only through the Linux sandbox; they cannot launch Windows executables (`.exe`) from inside WSL2.
- Keep the data directory and your repositories on the WSL native filesystem (for example under `~/`). Worktrees and file I/O under `/mnt/<drive>/` cross the 9P bridge and are very slow; `workbee doctor` warns when the data directory or the current repository sits there.
- Native Windows support is planned for a later release; until then, WSL2 is the supported path on Windows.

## Development

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build --release --bin workbee
```

`tests/swarm_stress.rs` exercises the built `workbee` binary for CLI smoke tests, launches 20 concurrent clients against one broker to verify single-instance arbitration, asserts that `max_exec_concurrency` is enforced, checks that ACP and MCP share a broker cleanly, and validates the `cargo-dist` single-binary packaging contract.

## License

Licensed under either of

- [Apache License, Version 2.0](LICENSE-APACHE)
- [MIT license](LICENSE-MIT)

at your option.