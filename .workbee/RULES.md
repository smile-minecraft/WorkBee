# WorkBee Project Rules

- Language: Rust 2024 edition Cargo workspace (`workbee-cli` produces the single `workbee` binary).
- Verify before finishing:
  - `cargo fmt --all -- --check`
  - `cargo clippy --workspace --all-targets -- -D warnings`
  - `cargo test --workspace`
- Authoritative specification: `.project-doc/workbee-v1-spec.md`.
- Safety & fail-closed boundaries:
  - Never create directories under `/Volumes/` without verifying mountpoints via `statfs`.
  - Never expose config mutation tools in `workbee mcp`.
  - All external commands run through `workbee-sandbox` with `process_group(0)` and `-pgid` `SIGKILL` cleanup.
  - Keep frozen prompt prefix deterministic (no timestamps, session IDs, worktree paths, or unstable map ordering).
  - Never commit `.env`, secrets, or internal task tracking IDs.
