<div align="center">
  <img src="assets/workbee-color.svg" alt="WorkBee Logo" width="120" height="120" />
  <h1>WorkBee</h1>
  <p><strong>单可执行文件 Rust ACP/MCP 子代理蜂群执行层：内置默认失败关闭 OS 沙箱、QuickJS Code Mode 与 KV-Cache 治理。</strong></p>
  <p>
    <a href="https://github.com/smile-minecraft/WorkBee/releases/latest"><img src="https://img.shields.io/github/v/release/smile-minecraft/WorkBee" alt="Latest Release" /></a>
    <a href="https://github.com/smile-minecraft/WorkBee/actions/workflows/ci.yml"><img src="https://github.com/smile-minecraft/WorkBee/actions/workflows/ci.yml/badge.svg" alt="CI" /></a>
    <a href="#许可证"><img src="https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg" alt="License: MIT OR Apache-2.0" /></a>
    <a href="https://www.rust-lang.org/"><img src="https://img.shields.io/badge/Rust-1.95%2B-orange.svg" alt="Rust 1.95+" /></a>
    <a href="llms.txt"><img src="https://img.shields.io/badge/llms.txt-ready-10b981.svg" alt="llms.txt" /></a>
  </p>
  <p>
    <a href="README.md">English</a> | <a href="README.zh-TW.md">繁體中文</a> | 简体中文 | <a href="README.ja.md">日本語</a> | <a href="README.ko.md">한국어</a>
  </p>
  <p>
    <a href="#架构总览">架构总览</a> ·
    <a href="#工蜂模式与安全边界">工蜂模式</a> ·
    <a href="#快速开始">快速开始</a> ·
    <a href="#挂载-workbee">ACP 与 MCP</a> ·
    <a href="#配置说明">配置说明</a> ·
    <a href="docs/integration.md">集成指南</a>
  </p>
</div>

WorkBee 是挂在主 AI 编程代理（如 **Claude Code**、**Codex CLI**、**Cursor**、**OpenCode**、**Pi**、**Antigravity** 或 **T3 Code**）之下的平行工蜂执行层，而不是交互式聊天代理。它以单一 Rust 二进制文件同时提供 **ACP v1 代理**与 **Orchestrator MCP 服务器**，专为高并发子代理蜂群场景打造：在默认失败关闭（fail-closed）的操作系统沙箱中运行快速模型，兼顾确定性的 KV-Cache 上下文治理、主机资源上限与系统盘零堆积。

## 功能特色

- **单可执行文件，双协议入口**：仅需一个 `workbee` 可执行文件，即可同时提供 ACP v1 stdio 代理（`workbee`）、Orchestrator MCP 服务器（`workbee mcp`），并在需要时自我重执行拉起共享的本地 Unix Domain Socket broker（`workbee --broker`），免除多组件版本不一致的问题。
- **单一通用 Worker + `readOnly` 开关**：用单一通用工蜂配合布尔 `readOnly` 开关与正交参数（`budget`、`allowPublishPr`、`scopePaths`）取代原有的三角色（`scout` / `verifier` / `editor`）拆分，并将命令白名单统一收拢为 `[presets].allow`，同时对旧 `profile` 配置与 CLI 标志保持向后兼容。
- **默认失败关闭的 OS 沙箱**：在 macOS 上使用 Seatbelt（`.sb`）、在 Linux 上使用 Landlock 与 `rlimit` 隔离，结合 `process_group(0)` 进程树清理和规范化 `scopePaths` 边界检查（`readOnly: true` 将仓库锁定为只读、仅允许写入 `session_tmp_dir`、不创建 worktree 并强制禁用 `tools.publishPr`）。
- **内嵌 Code Mode 沙箱**：向模型暴露固定且仅有的两个工具（`search_tools` 与 `execute_code`），基于 `rquickjs`（QuickJS-NG）提供 pre-flight 校验、64 MiB / 60 秒 / 64 次主机调用上限、超长输出溢写（output spill）与 **21** 个内置主机工具（`readOnly: true` 提供 **14** 个、`readOnly: false` 且开启 `allowPublishPr` 提供 **21** 个、关闭 `allowPublishPr` 时为 **20** 个）。
- **自主读写与发布 PR 闭环**：`readOnly: false` 工蜂可在隔离、复用 linked 或原地工作区中运行，支持创建、编辑、修补、还原、移动和删除文件（`tools.writeFile`、`tools.editFile`、`tools.applyPatch`、`tools.gitRestore`、`tools.moveFile`、`tools.deleteFile`），通过 `tools.readSpill` 读取溢写片段或进行字面/正则检索，运行无状态结构化诊断（`tools.diagnostics`），并可在作用域、受保护分支、敏感路径与提交信息校验下通过 `tools.publishPr` 自动完成 commit、push 并创建 PR。
- **KV-Cache 治理与智能压缩**：跨整个蜂群冻结模式无关的共享前缀（`Block 1` + `Block 1b` + `Block 2` + `Block 3`，`.workbee/RULES.md` 上限 1,500 tokens）及单一 `blake3` `prefix_hash`；`User #1` 按稳定性由高到低排序；在 4-breakpoint 预算内自动安插多轮 rolling 与 `[CONTEXT_HANDOFF]` `cache_control` 断点；Layer 1 剪枝低于 `[compaction].min_prune_reclaim_tokens`（`4096`）时延后执行以避免破坏缓存；LLM 摘要阶段保留 `tools` 并携带 `tool_choice: "none"` 复用缓存；Anthropic 统计会将 `LlmUsage.input` 归一化为包含缓存读写的总输入量。
- **主机保护与有界存储**：分离 I/O（`max_io_concurrency = 32`）和本地重型执行（`max_exec_concurrency = 8`）并发池，在内存紧张时通过 `min_free_ram_ratio = 0.20` 限流，写入前校验 macOS `/Volumes/` 挂载点，并通过 `workbee gc` 定期回收过期数据。

## 架构总览

### 1. 双协议入口与共享 Broker 拓扑

所有客户端接口——包括 ACP v1 stdio、Orchestrator MCP 或 CLI——均通过 `broker.lock` 仲裁连接到同一个本地 Unix Domain Socket 守护进程（`workbee --broker`），统一协调全局并发度、内存压力闸门和共享只读缓存。

```mermaid
flowchart TB
    subgraph Callers["主代理与操作者"]
        ACPClient["T3 Code / ACP 客户端"]
        MCPClient["Claude Code / Codex / Cursor / OpenCode / Pi"]
        CLI["终端操作（workbee run / status / ps）"]
    end

    subgraph Entrypoints["单可执行文件（workbee）"]
        ACP["workbee（ACP v1 stdio）"]
        MCP["workbee mcp（4 个固定工具）"]
        CMD["CLI 子命令"]
    end

    subgraph Broker["共享本地 Broker（workbee --broker · UDS + broker.lock）"]
        Pools["双信号量（I/O <= 32 · Exec <= 8）"]
        RAM["内存压力闸门（min_free_ram_ratio = 0.20）"]
        Cache["纯内存只读缓存"]
        WT["Git Worktree 与 GC 管理"]
    end

    subgraph Runtime["通用工蜂与外部服务"]
        Bees["单一通用 Worker（readOnly: true | false）"]
        LLM["LLM 端点（Magpie / Ollama / OpenAI / Anthropic / Gemini）"]
        Storage["有界数据目录（telemetry.jsonl · transcripts · spills · worktrees）"]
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

### 2. 单一工蜂 Code Mode 与默认失败关闭沙箱管线

每只工蜂均共享同一份模式无关的冻结提示词前缀（`Block 1 + Block 1b + Block 2 + Block 3`）以保证极高的 KV-Cache 命中率，模型侧仅暴露 `search_tools` 和 `execute_code`。JavaScript 在内嵌 QuickJS-NG（`rquickjs`）中运行，再经过受 `readOnly`、规范化 `scopePaths` 和 OS 沙箱保护的主机桥接层调用实际工具。

```mermaid
flowchart LR
    Prefix["冻结提示词前缀（Block 1 + Block 1b + Block 2 + Block 3 · blake3 哈希守卫）"]
    Model["快速 LLM 循环（search_tools + execute_code · rolling cache_control）"]
    Breaker["循环熔断器（连续重复失败即中止）"]
    JS["rquickjs Code Mode（Pre-flight · 64 MiB · 60s · 64 次调用 · 输出溢写）"]
    Bridge["主机工具桥接（readOnly: true 14 · readOnly: false 21 · 关闭 PR 20）"]
    Sandbox["默认失败关闭 OS 沙箱（macOS Seatbelt .sb / Linux Landlock + rlimit · process_group(0) · scopePaths）"]

    Prefix --> Model
    Model --> JS
    Model -. "连续失败" .-> Breaker
    JS --> Bridge
    Bridge --> Sandbox
    Sandbox -- "有界输出 / spill 引用" --> JS
    JS -- "执行结果" --> Model
```

### 3. 平行蜂群与自主工蜂生命周期

主代理通过 `bee_spawn`（或 ACP 会话）分发互不重叠的子任务：`readOnly: true` 工蜂直接在只读沙箱中针对目标 `cwd` 执行探索或诊断而不创建 worktree；`readOnly: false` 工蜂则在独立 Git worktree 内编辑受限文件、运行沙箱验证并按需开立 PR，最终由主代理独立审阅并合并。

```mermaid
sequenceDiagram
    participant Orchestrator as 主代理
    participant Broker as WorkBee Broker
    participant RO as 只读工蜂（readOnly: true）
    participant RW as 读写工蜂（readOnly: false）
    participant GitHub as 远端 Git / PR

    Orchestrator->>Broker: bee_spawn（并行批次 + readOnly + 互不重叠 scopePaths）
    Broker->>RO: 分配 I/O 许可（只读 repo + session_tmp_dir，不建 worktree）
    Broker->>RW: 分配独立 Git worktree 与 exec 许可
    RO-->>Broker: 返回探索摘要 / 诊断结论
    RW->>RW: 在 OS 沙箱内编辑受限文件并执行 runPreset / diagnostics
    opt 开启 allowPublishPr
        RW->>GitHub: tools.publishPr（通过范围、分支与敏感文件校验后 push 并创建 PR）
    end
    RW-->>Broker: 返回 changedFiles、presetRuns、worktree 与分支
    Orchestrator->>Broker: bee_status（batchId）
    Broker-->>Orchestrator: 精简汇总 + 成对 mergeConflicts 空跑检测
    Orchestrator->>GitHub: 独立审阅并合并 PR
```

## 工蜂模式与安全边界

WorkBee 使用**单一通用 Worker**，通过布尔 `readOnly` 开关与三个正交参数（`budget`、`allowPublishPr`、`scopePaths`）进行控制：

| 模式 | 默认入口 | 文件系统权限 | 内置工具数量 | 命令执行 | Git Worktree | `tools.publishPr` | 网络出站 | 典型使用场景 |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| `readOnly: true` | ACP（`[acp].default_read_only = true`） | 只读 repo（仅 `session_tmp_dir` 可写；应用敏感路径策略） | **14**（12 项只读/搜索/Git 查看 + `runPreset` + `diagnostics`） | 统一 `[presets].allow`（拦截写入型 git preset） | 无 | 永远禁用 | 默认阻断（macOS 可选 `allow_loopback`） | 代码库梳理、符号检索、diff 审查、运行测试与 linter |
| `readOnly: false` | MCP `bee_spawn`（`readOnly` 默认 `false`） | 读写（严格限制在 `scopePaths` 内） | **21**（`14` + `6` 项受限写入 + `publishPr`；关闭 `allowPublishPr` 时为 **20**） | 统一 `[presets].allow` | 隔离、复用 linked 或原地修改 | 可选（受 `[permissions]` 与 `allowPublishPr` 约束） | 沙箱内阻断；仅 `publishPr` 经 broker 执行 | 并行功能实现、代码重构、缺陷修复 |

**内置主机工具（共 21 项）**——冻结提示词前缀的 Block 1b 会不分模式统一渲染所有内置工具签名，从而让整个蜂群共享同一个 KV-Cache 前缀哈希（完整参数说明见 [Code Mode Host Tools](docs/integration.md#code-mode-host-tools)）：

- **所有工蜂共用（`readOnly: true` 与 `readOnly: false` — 14 项）**：`readFile`、`readFiles`、`searchText`、`getOutline`、`findSymbols`、`listFiles`、`readSkill`、`readSpill`（支持行范围、`tailLines` 及带上下文的字面/正则 `query` 检索）、`gitStatus`、`gitDiff`、`gitLog`、`gitShow`（只读查看指定 `rev` 的 commit diff 或历史文件版本）、`runPreset`（统一 `[presets].allow` 白名单）以及 `diagnostics`（在 OS 沙箱内通过白名单执行 `cargo`、`tsc`、`ruff`、`mypy`、`go`、`eslint`、`biome`、`gradle`、`mvn`、`swift` 无状态结构化诊断）。
- **仅限读写模式（`readOnly: false` — +7 项，关闭 `publishPr` 时 +6 项）**：`gitRestore`（在 `scopePaths` 内通过只读读取历史 blob 并原子写回以安全恢复单文件）、`applyPatch`、`editFile`、`writeFile`、`deleteFile`、`moveFile` 与 `publishPr`（当 `allowPublishPr` 解析为 `true` 时可用）。

> **向后兼容说明**：旧版 `profile` 参数（`scout`、`verifier`、`editor`）、`[presets].scout|verifier|editor`、`[acp].default_profile|max_profile`、`[limits].scout_max_steps`、`[llm.profiles.*]` 以及 CLI `--default-profile` / `--max-profile` / `--profile` 仍保持兼容并输出弃用警告（`scout` / `verifier` 映射为 `readOnly: true`，`editor` 映射为 `readOnly: false`）；若在同一请求中传入互相冲突的 `readOnly` 与 `profile`，系统会直接报错拒绝。

## 快速开始

### 让你的 AI 代理帮你安装 WorkBee

如果你正在使用 **Claude Code**、**Codex CLI**、**Cursor**、**OpenCode**、**Antigravity** 或 **T3 Code**，直接复制下方提示词，即可让代理自动检测操作系统、安装 WorkBee、接入 Magpie 或现有 LLM 端点、运行 `doctor` 自检并完成自身挂载：

````text
请按照 https://raw.githubusercontent.com/smile-minecraft/WorkBee/main/docs/agent-install.md 的规范在本机安装并配置 WorkBee：
1. 检测我的操作系统（macOS、Linux 或 Windows WSL2；若为 WSL1 请拦截并提示升级）并安装 `workbee`（macOS 用 Homebrew、Linux 用 shell installer、Windows 用 `install-wsl.ps1`）。
2. 优先检查 Magpie（`magpie status` / `127.0.0.1:3425`）：若可用则安装 `magpie-agent-workbee`（`magpie plugin add npm:magpie-agent-workbee`，或本地仓库中的 `./integrations/magpie-agent-workbee`）并绑定 Magpie 模型或 `group/*` 路由；否则针对 Ollama/LM Studio 运行 `workbee init -y --json`，或向我询问端点与环境变量/密钥文件引用（严禁读取、打印或粘贴明文 API key，也不在未获同意时运行 `sudo`）。
3. 使用 `workbee doctor --json` 验证环境，修改主代理配置前先征得我同意再运行 `workbee connect --write --install-skill`（Windows 下打印 `workbee connect --wsl` JSON），最后执行 `workbee run --read-only --json "Summarize this repository in 3 bullets"` 完成冒烟测试。
````

完整指南与安全红线请参阅 [docs/agent-install.md](docs/agent-install.md)。

### 安装方式

WorkBee 在 [GitHub Releases](https://github.com/smile-minecraft/WorkBee/releases/latest) 发布 macOS（`aarch64-apple-darwin`、`x86_64-apple-darwin`）与 Linux（`x86_64-unknown-linux-gnu`、`aarch64-unknown-linux-gnu`、`x86_64-unknown-linux-musl`、`aarch64-unknown-linux-musl`）预编译二进制文件，以及 `workbee-installer.sh`、`workbee.rb`、`install-wsl.ps1`（`v0.3.1+`）与 `sha256.sum`。[`smile-minecraft/homebrew-tap`](https://github.com/smile-minecraft/homebrew-tap) 已上线并在 `macOS arm64` 实机验证；CI 中的 `installer-smoke`（`ubuntu-latest`）会自动校验 Linux tarball 与安装脚本（`--version`、`doctor --offline --json` 与免配置 ACP `initialize`），同时运行 `windows-check`（含 `install-wsl.ps1` mock 测试）与 `magpie-plugin-test`。

| 安装方式 | 命令 | 适用场景 |
| :--- | :--- | :--- |
| Homebrew（macOS / Linuxbrew） | `brew install smile-minecraft/tap/workbee` | 日常安装与 `brew upgrade workbee` 升级 |
| Shell 安装脚本（macOS / Linux） | `curl --proto '=https' --tlsv1.2 -LsSf https://github.com/smile-minecraft/WorkBee/releases/latest/download/workbee-installer.sh \| sh` | 无 Homebrew 的 Linux/macOS 环境；安装到 `$CARGO_HOME/bin`（`~/.cargo/bin`），升级时重跑即可 |
| Windows 10/11（WSL2） | `irm https://github.com/smile-minecraft/WorkBee/releases/latest/download/install-wsl.ps1 \| iex` | WSL2 一步式 PowerShell 安装（`v0.3.1+`，或在仓库中运行 `.\scripts\install-wsl.ps1`） |
| Cargo binstall（`v0.3.1+`） | `cargo binstall workbee` | 通过 `cargo-binstall` 下载 GitHub Release 预编译 `.tar.gz` |
| 从源码编译 | `cargo install --path crates/workbee-cli` | 在本地代码库构建（需 Rust `>= 1.95`） |

> 发行产物由 `dist-workspace.toml` 通过 `cargo-dist`（`0.34.0`）生成到 `.github/workflows/release.yml`，CI 通过 `dist generate --mode=ci --check` 保持工作流同步。`install-updater` 刻意关闭以维持单 `workbee` 二进制契约；请使用 `brew upgrade workbee` 或重跑 `workbee-installer.sh` 升级。

### 步骤 1 — 使用 `workbee init`（或 Magpie）初始化

```sh
workbee init                      # 交互终端：自动探测 Magpie、Ollama、LM Studio 后引导配置
workbee init --preset local       # 本地 Ollama / LM Studio 模型，免密钥
workbee init -y --preset cloud \
  --llm-base-url https://api.example.com/v1 --llm-model fast-coder --llm-api-key-env MY_LLM_KEY
workbee doctor --json
```

`workbee init` 会写入 `~/.config/workbee/config.toml`（或 `$WORKBEE_CONFIG`），生成统一的 `[llm]` 与 `[presets].allow` 配置，并准备数据目录（默认 `~/.workbee`，可通过 `WORKBEE_DATA_DIR` 或 `--data-dir` 覆盖；macOS 上若为 `/Volumes/...` 路径会先验证挂载点，防止外接盘未挂载时写入系统盘）。它会优先探测本地 **Magpie** 网关（`127.0.0.1:3425/v1` 或 `WORKBEE_MAGPIE_URL`），其次是 Ollama（`127.0.0.1:11434`）与 LM Studio（`127.0.0.1:1234`），将 Magpie 条目区分为模型与 `group/*` 路由组，并仅列出已配置的常见 API key 环境变量名——绝不读取、打印或写入密钥值；`[llm]` 仅保存定位方式（`api_key_env`、`0600` 权限 `api_key_file` 或 `api_key_command`）。预设包含 `local`、`cloud`（按 `--llm-*` 写入单一端点）与 `custom`（旧版 `per-role` 仍可兼容并给出弃用提示）；非交互模式（`-y`）支持 `--llm-protocol <openai_chat|openai_responses|anthropic_messages|google_gemini>`、`--llm-api-key-file <PATH>` 与 `--json`（同样不提供明文密钥参数）。写入前 `init` 会用最小工蜂执行一次真实 `execute_code`（QuickJS `tools.*`）冒烟测试（`--skip-smoke-test` 可跳过）。最后使用 `workbee doctor` 检查平台（拦截 WSL1）、沙箱后端、`git`、`rg`、可执行文件、`config.toml`（检测弃用配置键）、`data_dir`、LLM 端点（含离线 Magpie 诊断；`--offline` 降级为警告）以及运行中的 broker。

### Magpie Agent 插件（`magpie-agent-workbee`）

如果你使用 [Magpie](https://usemagpie.ai) 管理模型路由，WorkBee 内置零依赖描述插件 [`integrations/magpie-agent-workbee/`](integrations/magpie-agent-workbee/README.md)：

```sh
magpie plugin add npm:magpie-agent-workbee            # 从 npm 安装
magpie plugin add ./integrations/magpie-agent-workbee   # 从本地仓库安装
magpie workbee group/default                          # 或在 Magpie Agents 页面选择模型
magpie workbee disconnect                             # 按字节无损还原 config.toml
```

- **原地 TOML 写入与脱敏**：Magpie 直接把 `llm.base_url`、`llm.protocol`（`openai_chat`）、`llm.model` 与网关 `llm.api_key` 写入 `~/.config/workbee/config.toml`（不再需要额外 bridge 进程、`selection.json`、`state.json` 或 `magpie.key`），断开连接时按字节恢复。WorkBee 在 `Debug`、`config show`、`doctor` 与日志中对 `api_key` 脱敏（`WORKBEE_LLM_API_KEY` 依然具有最高优先级）；请保持 `config.toml` 权限为 `0600`。
- **Magpie Library 同步（`~/.config/workbee/managed/`）**：Magpie 会同步 `managed/AGENTS.md`（去除标记行后追加到冻结系统提示词）、`managed/skills/`（软链并置于 `[rules] skill_dirs` 最前端）以及 `managed/mcp.json`（支持 stdio 与 streamable HTTP 服务）。含连字符的托管 MCP 名称会自动规范化（如 `mc-asset` → `mc_asset`），默认仅开放 `read_only` / `verification` 工具并拦截 `mutating` 工具；若需为 `readOnly: false` 读写工蜂开放写入型 MCP 工具，可在 `config.toml` 添加 `[mcp.policy.<name>]`（如 `editor_allow_all = true` 或 `editor_allow = ["tool_name"]`）。
- **Session 请求头与重启生效**：WorkBee 在 HTTP 请求中携带 `User-Agent: workbee/<version>`，并在每次工蜂补全请求中附带 `X-Magpie-Session: <sessionId>`。在 Magpie 切换模型后，请在无活跃工蜂时执行 `workbee broker restart` 使新配置生效。
- **从 0.3.x 升级**：请先在 `0.3.x` 状态下运行 `magpie workbee disconnect` 还原 `[llm]` 并删除 `magpie.key`，确认 `workbee config validate` 通过后再升级到 `0.4.0+`。手动清理步骤见 [Magpie 集成文档](docs/integration.md#magpie-agent-plugin-magpie-agent-workbee)。

### 步骤 2 — 使用 `workbee connect` 接入主代理

```sh
workbee connect                        # 仅预览检测到的目标文件，不写入
workbee connect --write --install-skill
workbee connect --wsl                  # 在 WSL2 内运行：打印 Windows 端 MCP/ACP 桥接 JSON
workbee connect --remove               # 撤销已写入的配置项
```

`workbee connect` 会探测本机 Claude Code、Codex CLI 与 Cursor 并打印精确 MCP 条目与目标路径（`~/.claude.json`、`~/.codex/config.toml`、`~/.cursor/mcp.json`），其他主代理（Gemini CLI、OpenCode、Pi、VS Code）则打印手动配置。只有 `--write` 会修改文件（先备份为 `.bak`，仅增删 `workbee` 条目，其余内容逐字节不变）；`--install-skill` 会安装 `workbee-swarm` 调度指南技能。在 Windows + WSL2 场景下，`workbee connect --wsl [<DISTRO>]` 仅打印指向 WSL 二进制绝对路径的 `wsl.exe` MCP 与 ACP JSON（绝不通过 `bash -lc` 包装）。

### 步骤 3 — 运行首次 swarm

接入后，主代理可使用四个编排工具（`bee_spawn`、`bee_status`、`bee_cancel`、`bee_broker_info`）。三种开箱即用的 60 秒单 Worker 协作模式：

1. **并行测绘未知代码库**：一次性派发三只 `readOnly: true` 工蜂（“梳理入口点”、“梳理测试”、“梳理构建与配置”），全部完成后由主代理汇总。
2. **多模块并行修改**：按模块分别派发 `readOnly: false` 工蜂（`bee_spawn` 默认值），各自配置互不重叠的 `scopePaths` 与独立 worktree；审阅 diff 与 `presetRuns` 后再合并。
3. **多视角 diff 评审**：针对同一变更并行派发多只 `readOnly: true` 工蜂，借助 `diagnostics` 从正确性、安全性与测试覆盖率各自独立评审，最后由主代理统一拍板。

终端中直接运行 `workbee run --read-only "Summarize this repository"`（或省略 `--read-only` 执行读写任务）即可运行单只工蜂。

### 运维命令

| 命令 | 用途 |
| :--- | :--- |
| `workbee status` | 交互式 TUI 树状视图（**broker → caller → work item → bee**），展示调用方、pid、`workId`/`projectId`、模式、状态、步数、token 与提示词；支持 `--text`、`--mermaid`、`--html [PATH] [--open]` 与 `--json`（绝不自动拉起 broker）。 |
| `workbee ps [-a] [--json]` | 以表格列出运行中或历史工蜂。 |
| `workbee run "<task>" [--read-only --keep-worktree --scope 'src/**' --work-id W-1]` | 从终端运行单只工蜂，将步骤输出至 stderr 并打印最终结果（`-` 从 stdin 读取任务）；Ctrl-C 取消。 |
| `workbee cancel <session>... [--cleanup]` | 取消正在运行的工蜂会话。 |
| `workbee logs [-n 100] [-f]` | 查看守护进程日志 `<data_dir>/logs/broker.log`（按 `[broker] log_max_mb` 轮转）。 |
| `workbee broker status\|start\|stop\|restart [--force]` | 查看或控制共享守护进程；存在运行中工蜂时 `stop` 会拒绝除非加 `--force`；`restart` 应用新的 `config.toml`。 |
| `workbee config show\|path\|validate` | 输出当前生效配置、环境变量覆盖与配置指纹；`validate` 会拒绝未知键。 |
| `workbee worktrees list\|diff <session>\|drop <session>` | 查看或清理 `readOnly: false` 工蜂保留的 worktree（`diff` 包含未追踪文件；运行中拒绝 `drop`）。 |
| `workbee transcripts list\|show <session> [--full]` | 读取保存的会话记录。 |
| `workbee inspect <session> [--json]` | 逐步剖析单次会话的 token、缓存命中、工具耗时与溢写详情（不启动 broker）。 |
| `workbee usage [--days 7] [--json]` | 汇总 `telemetry.jsonl` 中的每日及分模型用量（配合 `[llm.pricing]` 估算成本）。 |
| `workbee bench [--model M] [--read-only] [--cases ...] [--json]` | 在隔离测试仓库上评测模型在 Code Mode、探索、编辑与合规边界上的表现。 |
| `workbee init [--preset local\|cloud\|custom] [--llm-protocol P] [--llm-api-key-file PATH] [--skip-smoke-test] [--json] [-y]` | 初始化配置（见步骤 1）：探测 Magpie/Ollama/LM Studio、冒烟测试 `execute_code` 并生成 `config.toml`。 |
| `workbee connect [--write] [--remove] [--install-skill] [--wsl [<DISTRO>]]` | 连接主代理（见步骤 2）：预览/写入/移除 MCP 配置，或打印 WSL2 桥接 JSON。 |
| `workbee doctor [--json] [--offline]` | 环境诊断（见步骤 1），包含 Magpie 网关检测与弃用配置告警。 |
| `workbee gc [--dry-run] [--json]` | 回收过期 worktree、残留 spill 与过期记录，并保护运行中 broker 持有的会话。 |
| `workbee completions <bash\|zsh\|fish\|…>` | 生成 shell 自动补全脚本。 |
| `workbee` / `workbee mcp` / `workbee --broker` | ACP v1 stdio 代理（默认）、Orchestrator MCP 服务器与本地 broker 守护进程。 |

## 挂载 WorkBee

### T3 Code（ACP 代理）

T3 Code 通过 ACP v1 stdio 通信。将自定义代理指向 `workbee`（若希望通用会话默认即可写入，传入 `--default-read-only=false`；若要强制只读，传入 `--require-read-only`）：

```json
{
  "agents": {
    "workbee": {
      "command": "workbee",
      "args": ["--default-read-only=false"]
    }
  }
}
```

代理会返回 `agentInfo { name: "workbee", version }`，通用 ACP 客户端默认采用失败关闭的 `readOnly = true`（`[acp].default_read_only = true`），切至 `readOnly = false` 时默认启用 `scope_to_cwd = true`、`keep_worktree = true` 与 `reuse_linked_worktree = true`，把写入限制在 `scopePaths` 与 OS 沙箱内，实时推送 `session/update` 进度并立即响应 `session/cancel`。所有 `[acp]` 启动默认值（`default_read_only`、`require_read_only`、`scope_to_cwd`、`keep_worktree`、`reuse_linked_worktree`）均可通过对应 CLI 标志或环境变量覆盖；客户端可通过 `session/set_config_option` 切换 `readOnly`、`budget`（`quick`、`standard`、`deep`）与 `allowPublishPr`，也可在独立行附加 `<!-- workbee: {...} -->` 指令传递追踪字段并收窄 `scopePaths`。每次读写轮次结束后，代理会附带纯文本交付摘要（worktree、分支、提交与变更文件列表）；`_meta.workbee` 支持 `readOnly`（及已弃用的 `profile`）、`scopePaths`、`model`、`projectId`、`workId`、`tags`、`skills`、`useWorktree`、`keepWorktree`、`branchName`、`maxSteps`、`maxContextTokens`、`timeoutSecs` 与 `allowPublishPr`，所有上限均向 `config.toml` 收敛并在 `_meta.telemetry.clampedFields` 中报告。

静态与动态 ACP 注册示例、Prompt Cache 优化细节、指令收窄规则与 ACP/MCP 选型建议请见 [集成指南](docs/integration.md)。

### Claude Code / OpenCode / Codex / Pi（Orchestrator MCP）

编排型主代理通过四个固定 MCP 工具（`bee_spawn`、`bee_status`、`bee_cancel`、`bee_broker_info`）调度蜂群。`bee_spawn` 的每个任务通过 `readOnly` 选择模式（默认 `false` 为读写工蜂；设为 `true` 则在只读沙箱中探索并可运行 `diagnostics`）与 `allowPublishPr`（省略默认 `false`，将分支留给主代理审阅合并；仅在需要工蜂自行开 PR 时设为 `true`），且 `[permissions] allow_publish_pr = false` 会在全局层面禁用发布。使用 `bee_status` 传入 `batchId` 查询批次结果时，默认返回精简摘要（包含 broker 计算的 `changedFiles`、`presetRuns`、`stopDetail` 与成对 `mergeConflicts` 空跑检查），配合 `outputSchema` 可强制最终输出通过 JSON Schema 校验（`structuredOutput`）。`workbee mcp` 配置示例：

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

MCP 接口刻意锁定在这四个工具，绝不暴露任何修改 `config.toml`、放宽沙箱或开启网络的能力。

### 共享同一个 Broker

在同一运行时目录（默认 `/tmp/workbee-<uid>`，可通过 `WORKBEE_RUNTIME_DIR` 覆盖）下，所有 ACP 与 MCP 客户端共用同一个守护进程。启动由 `broker.lock` 仲裁，即使 20 个客户端并发启动也只会拉起 **1** 个 broker，双协议可同时互不干扰地工作。仅在需要预热或托管监控时手动运行 `workbee --broker`。

### 独立使用与外部工单系统对接

WorkBee 完全独立运行，不依赖也不会读写任何外部工单数据库。像 SmileWork 这样的外部系统采用严格**单向集成**：调用方通过 `bee_spawn`、`_meta.workbee` 或 `<!-- workbee: {...} -->` 传入 `workId`、`projectId` 与 `tags`，WorkBee 将其原样连同 `completedCommit` 写入 `<data_dir>/telemetry.jsonl`（`schemaVersion: 1`）、`bee_status` 与 `_meta.telemetry`，外部系统再以只读方式消费 `telemetry.jsonl`。详情请见 [集成指南](docs/integration.md)。

## 配置说明

所有配置统一写入 `config.toml`（`~/.config/workbee/config.toml` 或 `$WORKBEE_CONFIG`），解析器会拒绝未知键，避免拼写错误被悄悄忽略。环境变量可用于单进程覆盖，运行 `workbee config show` 可查看生效来源与指纹。

```toml
[llm]
base_url = "http://127.0.0.1:4000/v1"   # OpenAI 兼容端点；未配置时会报告 runner_unavailable
model = "fast-coder"
api_key_env = "MY_LLM_KEY"              # 或 api_key_file = "~/.config/workbee/llm.key"
                                        # 或 api_key_command = ["security", "find-generic-password", "-s", "llm", "-w"]
max_retries = 2                         # 传输错误、408/409/429 与 5xx 自动重试并遵守 Retry-After
stream_idle_timeout_secs = 120
cache_control_mode = "auto"             # "auto" | "anthropic_ephemeral" | "off"

[llm.pricing]                           # 可选，每百万 tokens 美元单价，供 workbee usage 估算费用
input_per_mtok = 0.5
output_per_mtok = 1.5

[presets]
allow = [
  "rg", "git status", "git diff", "git log", "git branch", "git show", "git rev-parse",
  "ls", "cat", "head", "tail", "wc", "fd",
  "git add", "git commit", "cargo check", "cargo test", "cargo clippy", "cargo fmt",
  "bun test", "bun run", "npm test", "npm run", "pnpm test", "pnpm run", "pytest", "go test", "make",
]
allow_shell = false
env_passthrough = []

[limits]
default_max_steps = 128                 # 所有工蜂共享的单一步数上限（0 或 "unlimited" 表示不限）
daily_token_budget = 5_000_000          # 可选：每日 token 准入上限

[compaction]
min_prune_reclaim_tokens = 4096         # 低于该回收阈值时延后 Layer 1 剪枝以保护 KV 缓存（0 表示每轮都剪枝）

[broker]
idle_timeout_secs = 300                 # 0 表示常驻不自动退出
log_level = "info"
log_max_mb = 5

[acp]
default_read_only = true                # 通用 ACP 客户端默认采用失败关闭的只读模式
require_read_only = false               # 设为 true 可将整个 ACP 进程锁定为仅只读
carry_turns = 3                         # 后续轮次重放的前几轮上下文数量（0 表示每轮独立）
```

- **单守护进程、单份配置**：所有客户端共用同一个 broker；修改 `config.toml` 后请执行 `workbee broker restart` 使之生效。
- `WORKBEE_LLM_BASE_URL` 与 `WORKBEE_LLM_MODEL` 可覆盖 `[llm]` 端点与模型；`WORKBEE_DATA_DIR` 覆盖 `storage.data_dir`（默认 `~/.workbee`）；`WORKBEE_RUNTIME_DIR` 覆盖 `broker.sock` / `broker.lock` 目录。
- `WORKBEE_DEFAULT_READ_ONLY`、`WORKBEE_REQUIRE_READ_ONLY`、`WORKBEE_SCOPE_TO_CWD`、`WORKBEE_KEEP_WORKTREE` 与 `WORKBEE_REUSE_LINKED_WORKTREE` 可覆盖 `[acp]` 启动默认项（对应 `--default-read-only`、`--require-read-only`、`--scope-to-cwd`、`--keep-worktree`、`--reuse-linked-worktree`；旧标志 `--default-profile` / `--max-profile` 仍保持兼容并提示弃用）。
- `[budgets.quick]`、`[budgets.standard]` 与 `[budgets.deep]` 可覆盖内置预算比例（`1/3` 且步数下限 `8`、`2/3`、`1x`），且始终向 `[limits]` 收敛。
- `[mcp.servers.<name>]` 可把下游 stdio 或 streamable HTTP（`url`）MCP 工具以 `mcp.<name>.<tool>()` 接入 Code Mode（`readOnly: true` 仅可见 `read_only` 与 `verification` 工具；Magpie 导入的服务可通过 `[mcp.policy.<name>]` 授权读写模式访问），详见 [下游 MCP 服务器说明](docs/integration.md#downstream-mcp-servers-in-code-mode-mcpservers)。
- 仓库根目录下的 `.workbee/RULES.md` 提供带哈希版本的精简工蜂规范（上限 1,500 tokens）；默认不会自动将 `AGENTS.md` 或 `skills/` 装入共享前缀。
- 关于 Block 1b 共享前缀、`User #1` 稳定度排序、4-breakpoint `cache_control` 断点、`[CONTEXT_HANDOFF]` 锚点、`min_prune_reclaim_tokens` 与 Anthropic token 归一化，请查阅 [Prompt Cache 架构与上下文压缩](docs/integration.md#prompt-cache-architecture--context-compaction)。

## Workspace 结构

- `crates/workbee-core`：核心类型、`read_only` 边界与 `PolicyProfile` 兼容层、配置/存储/GC、`RULES.md` 与技能加载器、模式无关冻结前缀 `FrozenPrefix`、`User #1` `DynamicTaskPrompt`、Prefix Hash Guard、Loop Breaker 与 Telemetry/Transcript v1 Schema。
- `crates/workbee-sandbox`：macOS Seatbelt（`.sb`）与 Linux Landlock / `rlimit` 沙箱及 `process_group(0)` 进程树清理。
- `crates/workbee-codemode`：内嵌 `rquickjs`（QuickJS-NG）沙箱、pre-flight 校验器、MCP（`rmcp`）桥接与工具索引。
- `crates/workbee-broker`：本地 UDS broker、双信号量、内存压力闸门、纯内存只读缓存、Git worktree/GC 管理、支持 rolling `cache_control` 断点的 LLM 传输层与三层上下文压缩引擎。
- `crates/workbee-acp`：稳定 ACP v1 代理实现、轻量 stdio shim、`subagent_update` 流式传输与可选 `unstable_protocol_v2` 路由钩子。
- `crates/workbee-mcp`：精简 Orchestrator MCP 服务器（`bee_spawn`、`bee_status`、`bee_cancel`、`bee_broker_info`）。
- `crates/workbee-cli`：单可执行文件入口（`workbee`、`workbee mcp`、`workbee --broker`、`workbee status`、`workbee run`、`workbee ps`、`workbee broker`、`workbee config`、`workbee init`、`workbee doctor`、`workbee gc`、`workbee bench`）。包名定为 `workbee` 以让 `cargo-dist` 发布名为 `workbee` 的可执行文件，目录保留 `-cli` 后缀。

### 在 Windows 上：使用 WSL2

原生 Windows 二进制尚在规划中（默认失败关闭沙箱仅支持 macOS Seatbelt 与 Linux Landlock）。Windows 用户请使用一步式 PowerShell 安装脚本（`install-wsl.ps1`，随 `v0.3.1+` 发布，或在仓库中运行 `.\scripts\install-wsl.ps1`）在 **WSL2** 中安装并运行 WorkBee：

```powershell
# 在 PowerShell 运行（若尚未安装 WSL2，请先以管理员身份运行：wsl --install）
irm https://github.com/smile-minecraft/WorkBee/releases/latest/download/install-wsl.ps1 | iex
```

`install-wsl.ps1` 支持 `-Distro`、`-Version`、`-SkipDoctor` 与 `-NonInteractive`；它会拦截 WSL1（提示 `wsl --set-version <distro> 2`）、在不调用 `sudo` 的前提下检查 `curl` 与 `git`、在 WSL2 内安装 Linux 二进制并执行 `workbee --version` 与 `workbee doctor --offline`。

当主代理（Claude Code、Cursor、Codex、T3 Code）运行在 **Windows** 而 WorkBee 运行在 **WSL2** 内时，在 WSL2 中执行 `workbee connect --wsl [<DISTRO>]` 即可生成直接指向 WSL 二进制绝对路径的 `wsl.exe` 桥接 JSON（仅打印不写文件，绝不用 `bash -lc` 避免破坏 stdio JSON-RPC）。若在 Windows 使用 Magpie，请在 Magpie 开启 **“Share on local network”** 或在 `%USERPROFILE%\.wslconfig` 设置 `networkingMode=mirrored`。

WSL2 限制：

- 工蜂仅通过 Linux 沙箱运行 preset，无法从 WSL2 内部启动 Windows `.exe` 可执行文件。
- 请把数据目录和代码仓库放在 WSL 原生文件系统（如 `~/`），切勿放在 `/mnt/<drive>/` 下以免跨 9P 桥接导致 I/O 极慢（`workbee doctor` 会发出告警）。
- 原生 Windows 支持将在后续版本提供；在此之前 WSL2 为官方支持的 Windows 运行方式。

## 开发与测试

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build --release --bin workbee
```

`tests/swarm_stress.rs` 会对编译后的 `workbee` 可执行文件执行 CLI 冒烟测试、用 20 个并发客户端测试单 broker 仲裁、验证 `max_exec_concurrency` 上限及 ACP/MCP 共用 broker 稳定性，并校验 `cargo-dist` 单二进制打包契约。

## 许可证

本项目采用双重许可，可任选其一：

- [Apache License, Version 2.0](LICENSE-APACHE)
- [MIT license](LICENSE-MIT)
