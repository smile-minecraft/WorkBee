# WorkBee

English | [繁體中文](README.zh-TW.md) | [简体中文](README.zh-CN.md) | [日本語](README.ja.md) | [한국어](README.ko.md)

[![Latest Release](https://img.shields.io/github/v/release/smile-minecraft/WorkBee)](https://github.com/smile-minecraft/WorkBee/releases/latest)
[![CI](https://github.com/smile-minecraft/WorkBee/actions/workflows/ci.yml/badge.svg)](https://github.com/smile-minecraft/WorkBee/actions/workflows/ci.yml)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](#license)

WorkBee is a lightweight, single-binary Rust ACP agent and Orchestrator MCP server built for high-concurrency subagent swarms. It executes fast models inside fail-closed OS sandboxes with deterministic context governance, host resource limits, and zero system-disk buildup.

## Features

- **Single binary, dual protocol faces**: One `workbee` executable serves ACP v1 over stdio (`workbee`), the Orchestrator MCP server (`workbee mcp`), and the shared local Unix Domain Socket broker (`workbee --broker`) by re-executing itself on demand.
- **Fail-closed OS sandboxing**: Enforces macOS Seatbelt (`.sb`) and Linux Landlock/`rlimit` isolation with `process_group(0)` process-tree cleanup, canonicalized `scopePaths` boundaries, and three profiles (`scout`, `editor`, `verifier`).
- **Embedded Code Mode sandbox**: Exposes only two fixed agent tools (`search_tools` and `execute_code`) backed by `rquickjs` (QuickJS-NG), pre-flight validation, 16 MiB / 10s / 12-host-call caps, and 6 KB output spill.
- **KV-cache governance**: Keeps prompt prefixes deterministic across swarm sessions (`.workbee/RULES.md` capped at 1,500 tokens), detects drift with a `blake3` Prefix Hash Guard, trips on repeated errors via Loop Breaker, and serves read-only hits from broker RAM.
- **Host protection and bounded storage**: Separates I/O (`max_io_concurrency = 20`) and local heavy execution (`max_exec_concurrency = 3`) pools, throttles exec permits under RAM pressure (`min_free_ram_ratio = 0.20`), verifies macOS `/Volumes/` mountpoints before writing, and bounds retention with `workbee gc`.

## Quick Start

### Install

WorkBee `v0.1.3` is published on [GitHub Releases](https://github.com/smile-minecraft/WorkBee/releases/tag/v0.1.3) with prebuilt binaries for macOS (`aarch64-apple-darwin`, `x86_64-apple-darwin`) and Linux (`x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`, `x86_64-unknown-linux-musl`, `aarch64-unknown-linux-musl`), along with `workbee-installer.sh`, `workbee.rb`, and `sha256.sum`. The Homebrew tap [`smile-minecraft/homebrew-tap`](https://github.com/smile-minecraft/homebrew-tap) is live.

> **Verification status**: Homebrew installation (`brew install smile-minecraft/tap/workbee`) and `brew test` have been verified on macOS arm64. The shell installer, Intel macOS (`x86_64-apple-darwin`), and Linux release artifacts are published in `v0.1.3`, but have not yet been verified on target hardware.

| Route | Command | When it fits |
| :--- | :--- | :--- |
| Homebrew (macOS / Linuxbrew) | `brew install smile-minecraft/tap/workbee` | Everyday installs and `brew upgrade` (verified on macOS arm64) |
| Shell installer | `curl --proto '=https' --tlsv1.2 -LsSf https://github.com/smile-minecraft/WorkBee/releases/latest/download/workbee-installer.sh \| sh` | Clean Linux or macOS hosts without Homebrew; installs into `$CARGO_HOME/bin` (or `~/.cargo/bin`) |
| From source | `cargo install --path crates/workbee-cli` | Building locally from a checked-out repo (requires Rust `>= 1.95`) |

> Release artifacts are produced by `.github/workflows/release.yml`, which `cargo-dist` (`0.34.0`) generates from `dist-workspace.toml`. CI checks that the committed workflow stays in sync via `dist generate --mode=ci --check`. Each release attaches `workbee.rb`, and `smile-minecraft/homebrew-tap` (`Formula/workbee.rb`) is maintained manually after each release.

### First Run

```sh
workbee init --data-dir /Volumes/YourExternalDrive/WorkBeeData
workbee doctor
```

`workbee init` writes `~/.config/workbee/config.toml` (or the path in `WORKBEE_CONFIG`) and prepares the data directory (`~/.workbee` by default, or `WORKBEE_DATA_DIR` / `--data-dir`). Pinning `--data-dir` to an external drive is recommended; on macOS, any `/Volumes/...` path is verified as a real mountpoint before anything is written so an unmounted drive fails closed instead of writing to the system disk.

`workbee doctor` probes the host sandbox backend, `git`, `rg`, the `workbee` executable, `config.toml`, and `data_dir`. It exits non-zero when a blocking check fails, making it safe to use as a pre-flight check in scripts.

### Operator Commands

| Command | What it does |
| :--- | :--- |
| `workbee` | Serves ACP v1 over stdio (default mode when no subcommand is given). |
| `workbee mcp` | Runs the thin Orchestrator MCP server over stdio. |
| `workbee --broker` | Runs as the local Unix Domain Socket resource broker daemon (clients start this automatically unless pre-warmed or supervised). |
| `workbee init [--data-dir <DATA_DIR>] [--force]` | Validates the data directory and writes `config.toml`. Existing configs are preserved unless `--force` is given. |
| `workbee doctor` | Runs live diagnostics on the sandbox backend, `git`, `rg`, executable, `config.toml`, and data directory. |
| `workbee gc` | Reclaims stale worktrees, leaked spills, and expired transcripts, and reports telemetry rotation state without requiring a broker. |
| `workbee help [COMMAND]` | Prints CLI help (`-h` / `--help`); `-V` / `--version` prints the binary version. |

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

The agent reports `agentInfo { name: "workbee", version }`, defaults every session to the fail-closed `scout` profile, streams per-step `session/update` progress, and honours `session/cancel` immediately. Generic ACP clients get their launch defaults from the `[acp]` section of `config.toml` (`default_profile`, `max_profile`, `scope_to_cwd`, `keep_worktree`), which `--default-profile`, `--max-profile`, `--scope-to-cwd`, and `--keep-worktree` (or `WORKBEE_DEFAULT_PROFILE`, `WORKBEE_MAX_PROFILE`, `WORKBEE_SCOPE_TO_CWD`, `WORKBEE_KEEP_WORKTREE`) override per registration. They can switch `profile` and `budget` (`quick`, `standard`, `deep`) via `session/set_config_option`, and attach non-escalating per-task tracking and scope narrowing with a `<!-- workbee: {...} -->` prompt directive on its own line, even after an orchestrator's preamble. After each `editor` turn the agent also reports in plain text where the changes are: the kept worktree, branch, commits, and changed files. `_meta.workbee` accepts `profile`, `scopePaths`, `model`, `projectId`, `workId`, `tags`, `skills`, `useWorktree`, `keepWorktree`, `maxSteps`, `maxContextTokens`, and `timeoutSecs`; every ceiling is clamped to `config.toml` and any narrowing is reported back in `_meta.telemetry.clampedFields`.

See the [Integration Guide](docs/integration.md) for T3 Code multi-profile (`workbee-scout` / `workbee-verifier` / `workbee-editor`) and single-entry examples, directive narrowing rules, and when to choose ACP vs. `bee_spawn` MCP.

### Claude Code / OpenCode / Codex / Pi (Orchestrator MCP)

Orchestrator agents dispatch swarms through four MCP tools (`bee_spawn`, `bee_status`, `bee_cancel`, `bee_broker_info`). Configure `workbee mcp`:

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

- `WORKBEE_CONFIG` overrides the default config path (`~/.config/workbee/config.toml`).
- `WORKBEE_DATA_DIR` overrides `storage.data_dir` in `config.toml` (falling back to `~/.workbee` when neither is set).
- `WORKBEE_RUNTIME_DIR` overrides `/tmp/workbee-<uid>` for `broker.sock` and `broker.lock`.
- `WORKBEE_DEFAULT_PROFILE`, `WORKBEE_MAX_PROFILE`, `WORKBEE_SCOPE_TO_CWD`, and `WORKBEE_KEEP_WORKTREE` override the `[acp]` launch defaults in `config.toml` (same as `--default-profile`, `--max-profile`, `--scope-to-cwd`, `--keep-worktree`).
- `[budgets.quick]`, `[budgets.standard]`, and `[budgets.deep]` in `config.toml` override built-in `budget` scaling (`1/4`, `1/2`, `1x`), always clamped to `[limits]`.
- `[mcp.servers.<name>]` in `config.toml` lets workers call that stdio MCP server's tools from Code Mode as `mcp.<name>.<tool>()`, filtered by profile. Only the operator can declare servers; see [Downstream MCP Servers](docs/integration.md#downstream-mcp-servers-in-code-mode-mcpservers).
- `.workbee/RULES.md` at a repository root provides concise, hash-versioned worker rules (capped at 1,500 tokens). `AGENTS.md` and `skills/` directories are not auto-loaded into the shared prefix by default.

## Workspace Layout

- `crates/workbee-core`: Types, `PolicyProfile`, config/storage/GC, `RULES.md`/skill loader, frozen prompt prefix, Prefix Hash Guard, Loop Breaker, and Telemetry/Transcript v1 schemas.
- `crates/workbee-sandbox`: macOS Seatbelt (`.sb`) and Linux Landlock/`rlimit` sandboxing with `process_group(0)` process-tree cleanup.
- `crates/workbee-codemode`: Embedded `rquickjs` (QuickJS-NG) sandbox, pre-flight checker, MCP (`rmcp`) bridge, and tool index.
- `crates/workbee-broker`: Local Unix Domain Socket broker, dual semaphores, RAM pressure gate, RAM-only read cache, and Git worktree/GC manager.
- `crates/workbee-acp`: Stable ACP v1 agent implementation, thin stdio shim, `subagent_update` streaming, and optional `unstable_protocol_v2` router hook.
- `crates/workbee-mcp`: Thin Orchestrator MCP server (`bee_spawn`, `bee_status`, `bee_cancel`, `bee_broker_info`).
- `crates/workbee-cli`: Single binary entrypoint (`workbee`, `workbee mcp`, `workbee --broker`, `workbee init`, `workbee doctor`, `workbee gc`). The package is named `workbee` so `cargo-dist` publishes an executable called `workbee`, while the directory retains the `-cli` suffix.

## Development

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build --release --bin workbee
```

`tests/swarm_stress.rs` exercises the built `workbee` binary for CLI smoke tests, launches 20 concurrent clients against one broker to verify single-instance arbitration, asserts that `max_exec_concurrency` is enforced, checks that ACP and MCP share a broker cleanly, and validates the `cargo-dist` single-binary packaging contract.

## License

Licensed under MIT OR Apache-2.0.
