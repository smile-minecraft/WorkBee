# WorkBee

Lightweight, single-binary Rust ACP / MCP swarm subagent harness designed for high-concurrency, fail-closed execution of fast models with strict context governance and zero system-disk buildup.

See [docs/workbee-v1-spec.md](docs/workbee-v1-spec.md) for the complete v1.0 engineering specification.

## Workspace Layout

- `crates/workbee-core`: Types, `PolicyProfile`, config/storage/GC, `RULES.md`/skill loader, frozen prompt prefix, Prefix Hash Guard, Loop Breaker, Telemetry/Transcript v1 schemas.
- `crates/workbee-sandbox`: macOS Seatbelt (`.sb`) and Linux Landlock/`rlimit` sandboxing with `process_group(0)` process-tree cleanup.
- `crates/workbee-codemode`: Embedded `rquickjs` (QuickJS-NG) sandbox, pre-flight checker, MCP (`rmcp`) bridge, and tool index.
- `crates/workbee-broker`: Local Unix Domain Socket broker, dual semaphores, RAM pressure gate, RAM-only read cache, Git worktree and GC manager.
- `crates/workbee-acp`: Stable ACP v1 agent implementation, thin stdio shim, `subagent_update` streaming, and v2 router hook.
- `crates/workbee-mcp`: Thin Orchestrator MCP server (`bee_spawn`, `bee_status`, `bee_cancel`, `bee_broker_info`).
- `crates/workbee-cli`: Single binary entrypoint (`workbee`, `workbee mcp`, `workbee --broker`, `workbee init`, `workbee doctor`, `workbee gc`). The crate is named `workbee` so cargo-dist releases an app called `workbee`; the directory keeps the `-cli` suffix for continuity.

## Install

WorkBee ships as **one executable**. That binary is both the client and the broker daemon: client
modes start the daemon by re-executing *themselves* with `--broker`, so there is no second program
to install, keep in sync, or find on `PATH`.

| Route | Command | When it fits |
| :--- | :--- | :--- |
| Homebrew (macOS / Linuxbrew) | `brew install smile-minecraft/tap/workbee` | Everyday installs and `brew upgrade` |
| Shell installer | `curl --proto '=https' --tlsv1.2 -LsSf https://github.com/smile-minecraft/WorkBee/releases/latest/download/workbee-installer.sh \| sh` | Clean Linux servers without Homebrew; installs into `$CARGO_HOME/bin` (or `~/.cargo/bin`) |
| Cargo Binstall | `cargo binstall workbee` | Existing Rust toolchain, prebuilt binary |
| From source | `cargo install --path crates/workbee-cli` | Tracking the latest changes |

> Release artifacts are produced by the `Release` workflow (`.github/workflows/release.yml`), which
> cargo-dist **generates** from `dist-workspace.toml` (cargo-dist 0.34.0) — it is not hand-written,
> and CI fails if the committed copy drifts from what `dist generate` produces. That workflow has
> **not** been run against a real tag yet, so treat the three package-manager routes as untested
> until the first release is cut. The formula (`workbee.rb`) is built and attached to the release,
> but it is not pushed to a tap: that needs a `HOMEBREW_TAP_TOKEN` secret this repository does not
> have, so `brew install smile-minecraft/tap/workbee` only works once someone publishes it.

## First run

```sh
# 1. Write ~/.config/workbee/config.toml and prepare the data directory.
#    Pinning the data directory to an external disk is recommended; the mount is verified before
#    anything is created, so an unmounted /Volumes/... path fails instead of filling the system disk.
workbee init --data-dir /Volumes/YourExternalDrive/WorkBeeData

# 2. Check what this host can actually do (sandbox backend, git, rg, config, data dir).
workbee doctor
```

`workbee doctor` exits non-zero when a check fails, so it is usable as a pre-flight step in scripts.
An unavailable OS sandbox is a hard failure: WorkBee is fail-closed by design.

### Operator commands

| Command | What it does |
| :--- | :--- |
| `workbee init [--data-dir <PATH>] [--force]` | Validates the data directory (including the macOS `/Volumes` mount check), then writes `config.toml`. An existing config is preserved unless `--force` is given. |
| `workbee doctor` | Runs live diagnostics: sandbox backend, `git`, `rg`, the executable, `config.toml`, and the data directory. |
| `workbee gc` | Reclaims stale worktrees, leaked spills, over-retention transcripts, and reports telemetry rotation state. Runs without a broker, so it works when the swarm is wedged. |

## Mounting WorkBee

### T3 Code (ACP agent)

T3 Code talks ACP v1 over stdio. Point a custom agent at `workbee` **with no arguments**:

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

The agent reports `agentInfo { name: "workbee", version }`, defaults every session to the
fail-closed `scout` profile, streams per-step `session/update` progress, and honours
`session/cancel` immediately. `_meta.workbee` accepts `profile`, `scopePaths`, `model`,
`projectId`, `workId`, `skills`, `useWorktree`, `keepWorktree`, `maxSteps`, `maxContextTokens`, and
`timeoutSecs`; every ceiling is clamped to `config.toml` and any narrowing is reported back in
`_meta.telemetry.clampedFields`.

### Claude Code / OpenCode / Codex / Pi (Orchestrator MCP)

Orchestrator agents dispatch swarms through four MCP tools (`bee_spawn`, `bee_status`,
`bee_cancel`, `bee_broker_info`). Use `workbee mcp`:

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

The MCP surface is deliberately fixed at those four tools: nothing that could edit configuration,
widen the sandbox, or open the network is exposed.

### Sharing one broker

Every client — ACP or MCP, in any number of processes — talks to the same daemon for a runtime
directory (`/tmp/workbee-<uid>` by default, or `WORKBEE_RUNTIME_DIR`). Start-up is arbitrated by
`broker.lock`, so 20 concurrent clients start exactly **one** broker. Two protocol faces can drive
the same broker at the same time without interfering.

Run `workbee --broker` explicitly only to pre-warm the daemon or to supervise it under a process
manager.

## Development

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build --release --bin workbee
```

`tests/swarm_stress.rs` drives the real `workbee` binary for the CLI smoke tests and starts 20
concurrent clients against one broker to assert that only one daemon is launched, that the exec pool
never exceeds `max_exec_concurrency`, and that ACP and MCP can share a broker.
