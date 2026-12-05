# WorkBee

[English](README.md) | [繁體中文](README.zh-TW.md) | 简体中文 | [日本語](README.ja.md) | [한국어](README.ko.md)

[![Latest Release](https://img.shields.io/github/v/release/smile-minecraft/WorkBee)](https://github.com/smile-minecraft/WorkBee/releases/latest)
[![CI](https://github.com/smile-minecraft/WorkBee/actions/workflows/ci.yml/badge.svg)](https://github.com/smile-minecraft/WorkBee/actions/workflows/ci.yml)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](#许可证)

WorkBee 是一个单可执行文件的轻量级 Rust ACP 代理与 Orchestrator MCP 服务器，专为高并发子代理蜂群场景设计。它在默认失败关闭（fail-closed）的操作系统沙箱中运行快速模型，并提供确定性的上下文治理、主机资源限制以及系统盘零堆积保障。

## 核心特性

- **单一可执行文件，双协议入口**：一个 `workbee` 二进制文件同时充当 ACP v1 stdio 代理（`workbee`）、Orchestrator MCP 服务器（`workbee mcp`）以及本地 Unix Domain Socket broker（`workbee --broker`），按需自重启拉起守护进程，避免多组件版本不一致。
- **失败关闭的 OS 沙箱**：在 macOS 使用 Seatbelt（`.sb`），在 Linux 使用 Landlock/`rlimit` 隔离，结合 `process_group(0)` 进程树清理、规范化路径与 `scopePaths` 边界校验，并提供三种内置配置文件（`scout`、`editor`、`verifier`）。
- **嵌入式 Code Mode 沙箱**：仅暴露两个固定代理工具（`search_tools` 与 `execute_code`），由 `rquickjs`（QuickJS-NG）驱动，包含预检校验、16 MiB / 10 秒 / 12 次宿主调用上限以及 6 KB 输出溢写机制。
- **KV-Cache 上下文治理**：保持蜂群间提示词前缀字节级一致（`.workbee/RULES.md` 上限 1,500 tokens），通过 `blake3` Prefix Hash Guard 检测漂移，借助 Loop Breaker 熔断重复错误，并在 broker 内存中缓存只读调用。
- **主机保护与有界存储**：隔离 I/O（`max_io_concurrency = 20`）与本地重执行（`max_exec_concurrency = 3`）并发池，在内存承压时限制执行许可（`min_free_ram_ratio = 0.20`），写入前校验 macOS `/Volumes/` 挂载点，并通过 `workbee gc` 回收过期数据。

## 快速开始

### 安装

WorkBee `v0.1.2` 已在 [GitHub Releases](https://github.com/smile-minecraft/WorkBee/releases/tag/v0.1.2) 发布，提供 macOS（`aarch64-apple-darwin`、`x86_64-apple-darwin`）和 Linux（`x86_64-unknown-linux-gnu`、`aarch64-unknown-linux-gnu`、`x86_64-unknown-linux-musl`、`aarch64-unknown-linux-musl`）预编译二进制包，以及 `workbee-installer.sh`、`workbee.rb` 和 `sha256.sum`。Homebrew tap [`smile-minecraft/homebrew-tap`](https://github.com/smile-minecraft/homebrew-tap) 也已上线。

> **验证状态说明**：目前已在 macOS arm64 真机验证通过 Homebrew 安装（`brew install smile-minecraft/tap/workbee`）与 `brew test`。Shell 安装脚本、Intel macOS（`x86_64-apple-darwin`）及 Linux 发布包均已随 `v0.1.2` 发布，但尚未在对应目标硬件上完成实机验证。

| 安装方式 | 命令 | 适用场景 |
| :--- | :--- | :--- |
| Homebrew（macOS / Linuxbrew） | `brew install smile-minecraft/tap/workbee` | 日常安装与 `brew upgrade`（已在 macOS arm64 验证通过） |
| Shell 安装脚本 | `curl --proto '=https' --tlsv1.2 -LsSf https://github.com/smile-minecraft/WorkBee/releases/latest/download/workbee-installer.sh \| sh` | 未安装 Homebrew 的纯净 Linux 或 macOS 主机；安装到 `$CARGO_HOME/bin`（或 `~/.cargo/bin`） |
| 从源码安装 | `cargo install --path crates/workbee-cli` | 从本地仓库编译安装（需要 Rust `>= 1.95`） |

> 发布产物由 `.github/workflows/release.yml` 生成，该工作流由 `cargo-dist`（`0.34.0`）根据 `dist-workspace.toml` 自动生成，CI 会通过 `dist generate --mode=ci --check` 校验配置一致性。每次发布均附带 `workbee.rb`，`smile-minecraft/homebrew-tap`（`Formula/workbee.rb`）会在发布后手动维护更新。

### 首次运行

```sh
workbee init --data-dir /Volumes/YourExternalDrive/WorkBeeData
workbee doctor
```

`workbee init` 会生成 `~/.config/workbee/config.toml`（或 `WORKBEE_CONFIG` 指定的路径）并初始化数据目录（默认为 `~/.workbee`，也可由 `WORKBEE_DATA_DIR` 或 `--data-dir` 指定）。建议将 `--data-dir` 固定到外接硬盘；在 macOS 上，写入前会校验 `/Volumes/...` 路径是否为真实挂载点，未挂载时将失败关闭，避免写入系统盘。

`workbee doctor` 会检查主机沙箱后端、`git`、`rg`、`workbee` 可执行文件、`config.toml` 和 `data_dir`。若阻断性检查失败将返回非零退出码，适合用作脚本前置检查。

### 运维命令

| 命令 | 作用 |
| :--- | :--- |
| `workbee` | 通过 stdio 提供 ACP v1 服务（未提供子命令时的默认模式）。 |
| `workbee mcp` | 通过 stdio 运行轻量 Orchestrator MCP 服务器。 |
| `workbee --broker` | 作为本地 Unix Domain Socket 资源 broker 守护进程运行（通常由客户端按需自动启动，仅在预热或进程监管时显式运行）。 |
| `workbee init [--data-dir <DATA_DIR>] [--force]` | 校验数据目录并写入 `config.toml`。除非指定 `--force`，否则保留现有配置文件。 |
| `workbee doctor` | 对沙箱后端、`git`、`rg`、可执行文件、`config.toml` 和数据目录执行实时诊断。 |
| `workbee gc` | 回收过期 worktree、残留溢写文件与过期会话记录，并报告遥测日志轮替状态；无需运行 broker。 |
| `workbee help [COMMAND]` | 打印 CLI 帮助（`-h` / `--help`）；`-V` / `--version` 打印版本号。 |

## 挂载 WorkBee

### T3 Code（ACP 代理）

T3 Code 通过 stdio 使用 ACP v1 协议。配置自定义代理指向不带参数的 `workbee`：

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

代理会返回 `agentInfo { name: "workbee", version }`，默认将每个会话设为失败关闭的 `scout` 配置，按步通过 `session/update` 流式输出进度，并立即响应 `session/cancel`。通用 ACP 客户端的启动默认值写在 `config.toml` 的 `[acp]` 区段（`default_profile`、`max_profile`、`scope_to_cwd`、`keep_worktree`），也可以用 `--default-profile`、`--max-profile`、`--scope-to-cwd`、`--keep-worktree`（或环境变量 `WORKBEE_DEFAULT_PROFILE`、`WORKBEE_MAX_PROFILE`、`WORKBEE_SCOPE_TO_CWD`、`WORKBEE_KEEP_WORKTREE`）按注册覆盖，借此注册多个角色分身，借助 `session/set_config_option` 切换 `profile` 与 `budget`（`quick`、`standard`、`deep`），或在提示词中独占一行放置不具提权能力的 `<!-- workbee: {...} -->` 标记传递追踪字段与收窄写入范围（即使编排器在前面加入了自己的指令也有效）。每次 `editor` 回合结束时，代理还会以纯文本报告改动所在位置：保留的 worktree、分支、commit 与变更文件。`_meta.workbee` 支持 `profile`、`scopePaths`、`model`、`projectId`、`workId`、`tags`、`skills`、`useWorktree`、`keepWorktree`、`maxSteps`、`maxContextTokens` 与 `timeoutSecs`；所有上限均受 `config.toml` 约束，任何收窄都会记录在 `_meta.telemetry.clampedFields` 中返回。

完整的多分身注册示例（`workbee-scout` / `workbee-verifier` / `workbee-editor`）、单入口动态切换配置、前导标记收窄规则以及 ACP 与 `bee_spawn` MCP 的选用时机，请参阅英文[集成指南](docs/integration.md)。

### Claude Code / OpenCode / Codex / Pi（Orchestrator MCP）

编排代理通过四个 MCP 工具（`bee_spawn`、`bee_status`、`bee_cancel`、`bee_broker_info`）调度蜂群。配置 `workbee mcp`：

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

MCP 接口刻意锁定为这四个工具，不暴露任何可修改 `config.toml`、放宽沙箱或开启网络的接口。

### 共享同一个 Broker

同一运行时目录（默认 `/tmp/workbee-<uid>`，或通过 `WORKBEE_RUNTIME_DIR` 指定）下的所有客户端——无论是 ACP 还是 MCP、无论多少个进程——都会共享同一个守护进程。启动过程由 `broker.lock` 仲裁，20 个并发客户端也只会拉起**一个** broker，两种协议入口可并发访问且互不干扰。

仅在需要预热守护进程或由进程管理器托管时，才需要显式运行 `workbee --broker`。

### 独立使用与外部工单系统对接

WorkBee 自身零外部依赖，不会读写任何外部工单系统数据库。SmileWork 等外部系统通过单向方式对接：调用方经由 `bee_spawn`、`_meta.workbee` 或 `<!-- workbee: {...} -->` 传入 `workId`、`projectId` 与 `tags`，WorkBee 原样写入 `<data_dir>/telemetry.jsonl`（`schemaVersion: 1`）、`bee_status` 与 `_meta.telemetry`（并在 worktree 产生新提交时记录 `completedCommit`），外部系统再只读导入 `telemetry.jsonl`。详情请参阅[集成指南](docs/integration.md)。

## 配置说明

- `WORKBEE_CONFIG` 覆盖默认配置文件路径（`~/.config/workbee/config.toml`）。
- `WORKBEE_DATA_DIR` 覆盖 `config.toml` 中的 `storage.data_dir`（两者均未设置时回退到 `~/.workbee`）。
- `WORKBEE_RUNTIME_DIR` 覆盖存放 `broker.sock` 和 `broker.lock` 的 `/tmp/workbee-<uid>`。
- `WORKBEE_DEFAULT_PROFILE`、`WORKBEE_MAX_PROFILE`、`WORKBEE_SCOPE_TO_CWD` 与 `WORKBEE_KEEP_WORKTREE` 会覆盖 `config.toml` 中 `[acp]` 的 ACP 启动默认值（对应 `--default-profile`、`--max-profile`、`--scope-to-cwd`、`--keep-worktree`）。
- `config.toml` 中的 `[budgets.quick]`、`[budgets.standard]` 与 `[budgets.deep]` 可覆盖内置预算比例（`1/4`、`1/2`、`1x`），且始终受 `[limits]` 夹限。
- `config.toml` 中的 `[mcp.servers.<name>]` 让工蜂能在 Code Mode 中以 `mcp.<name>.<tool>()` 调用该 stdio MCP 服务器的工具，并按角色过滤。只有本机管理员能声明服务器，详见[下游 MCP 服务器](docs/integration.md#downstream-mcp-servers-in-code-mode-mcpservers)。
- 仓库根目录的 `.workbee/RULES.md` 用于提供简明且带哈希版本的工蜂规则（上限 1,500 tokens）。默认不会自动将 `AGENTS.md` 或 `skills/` 目录载入共享前缀。

## Workspace 结构

- `crates/workbee-core`：核心类型、`PolicyProfile`、配置／存储／GC、`RULES.md` 与 skill 加载器、冻结提示前缀、Prefix Hash Guard、Loop Breaker 以及 Telemetry/Transcript v1 Schema。
- `crates/workbee-sandbox`：macOS Seatbelt（`.sb`）和 Linux Landlock/`rlimit` 沙箱，支持 `process_group(0)` 进程树清理。
- `crates/workbee-codemode`：嵌入式 `rquickjs`（QuickJS-NG）沙箱、预检校验器、MCP（`rmcp`）桥接与工具索引。
- `crates/workbee-broker`：本地 Unix Domain Socket broker、双信号量限流、内存压力门控、纯内存只读缓存以及 Git worktree／GC 管理器。
- `crates/workbee-acp`：稳定的 ACP v1 代理实现、薄 stdio shim、`subagent_update` 流式输出以及可选的 `unstable_protocol_v2` 路由钩子。
- `crates/workbee-mcp`：轻量 Orchestrator MCP 服务器（`bee_spawn`、`bee_status`、`bee_cancel`、`bee_broker_info`）。
- `crates/workbee-cli`：单二进制入口（`workbee`、`workbee mcp`、`workbee --broker`、`workbee init`、`workbee doctor`、`workbee gc`）。包名设为 `workbee` 以使 `cargo-dist` 发布名为 `workbee` 的可执行文件，目录名保留 `-cli` 后缀。

## 开发与测试

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build --release --bin workbee
```

`tests/swarm_stress.rs` 会直接驱动构建出的 `workbee` 二进制完成 CLI 冒烟测试，启动 20 个并发客户端验证单 broker 仲裁，断言 `max_exec_concurrency` 生效，验证 ACP 与 MCP 可无冲突共享同一 broker，并检查 `cargo-dist` 单一可执行文件打包契约。

## 许可证

采用 MIT OR Apache-2.0 双重许可。
