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
- `crates/workbee-cli`: Single binary entrypoint (`workbee`, `workbee mcp`, `workbee --broker`, `workbee init`, `workbee doctor`, `workbee gc`).

## Development

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```
