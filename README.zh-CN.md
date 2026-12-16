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
    <a href="#工作蜂模式与安全边界">工作蜂模式</a> ·
    <a href="#快速开始">快速开始</a> ·
    <a href="#挂载-workbee">ACP 与 MCP</a> ·
    <a href="#配置说明">配置说明</a> ·
    <a href="docs/integration.md">集成指南</a>
  </p>
</div>

WorkBee 是挂在主 AI 编程代理（如 **Claude Code**、**Codex CLI**、**Cursor**、**OpenCode**、**Pi**、**Antigravity** 或 **T3 Code**）之下的平行工蜂执行层，而不是交互式聊天代理。它以单一 Rust 二进制文件同时提供 **ACP v1 代理**与 **Orchestrator MCP 服务器**，专为高并发子代理蜂群场景打造：在默认失败关闭（fail-closed）的操作系统沙箱中运行快速模型，兼顾确定性的 KV-Cache 上下文治理、主机资源上限与系统盘零堆积。

## 核心特性

- **单一可执行文件，双协议入口**：一个 `workbee` 二进制文件同时充当 ACP v1 stdio 代理（`workbee`）、Orchestrator MCP 服务器（`workbee mcp`）以及本地 Unix Domain Socket broker（`workbee --broker`），按需自重启拉起守护进程，避免多组件版本不一致。
- **默认失败关闭的 OS 沙箱**：在 macOS 使用 Seatbelt（`.sb`）、在 Linux 使用 Landlock 与 `rlimit` 隔离，搭配 `process_group(0)` 进程树清理、规范化路径与 `scopePaths` 边界检查；单只通用工作蜂通过 `readOnly` 开关切换模式（`readOnly: true` 时 OS 沙箱把仓库挂载为只读、只留 `session_tmp_dir` 可写、不创建 worktree 并拒绝写文件的工具；`readOnly: false` 则是完整的读 → 改 → 自验 → 发布闭环）。
- **嵌入式 Code Mode 沙箱**：仅向模型暴露两个固定工具（`search_tools` 与 `execute_code`），由 `rquickjs`（QuickJS-NG）执行，具备执行前预检、64 MiB 内存／60 秒超时／最多 64 次宿主调用上限、输出溢写机制，以及跨模式共享的 **21 个**内置宿主工具（只读工作蜂 **14 个**、可写工作蜂 **21 个**，关闭 `allowPublishPr` 时为 **20 个**）。
- **自主发布可写工作蜂成果**：可写工作蜂（`readOnly: false`）在独立、复用的 linked Git worktree 或就地工作区中工作，可创建、编辑、套用补丁、还原、移动与删除文件（`tools.writeFile`、`tools.editFile`、`tools.applyPatch`、`tools.gitRestore`、`tools.moveFile`、`tools.deleteFile`），检查溢写的输出（`tools.readSpill` 的行范围、尾部与字面／正则搜索），执行无状态的 `diagnostics` 结构化检查，并以 `tools.publishPr` 提交、推送特性分支并开启 Pull Request，全程受写入范围、受保护分支、机密路径与提交信息检查约束。只读工作蜂（`readOnly: true`）完全没有写入那一半：OS 沙箱把仓库挂载为只读、只留 `session_tmp_dir` 可写、不创建 worktree，并拒绝 `publishPr`。
- **Prompt Cache 上下文治理**：所有模式共用同一份冻结前缀 —— Block 1b 固定渲染全部内置工具签名（`runPreset` 为 `preset: string`），因此只读与可写工作蜂共用同一组 `prefix_hash` 与 `prompt_cache_key`（`[llm] prompt_cache_key_mode = "auto"`）；动态尾部 `User #1` 按稳定度从高到低排列（`allowed_presets`、`read_only`、排序后的 `[EXPLICIT_SKILLS]` 在前，`[REPO_HEAD]`、`worktree`、`work_id`、`session_id` 在后）；多轮滚动 `cache_control` 断点（总数 ≤ 4、自动去重）与 Compaction 的 `[CONTEXT_HANDOFF]` 锚点让长会话保持命中；Compaction 摘要请求保留冻结 tools schema（`tool_choice: "none"`，遇 4xx 自动回退为纯文本），并以 `[compaction].min_prune_reclaim_tokens`（默认 `4096`）批量剪除；Anthropic 的 `LlmUsage.input` 统一归一化为总输入 token，使 `prompt_cache_read_ratio` 精确落在 `[0, 1]`。同时让整个蜂群共用字节级一致的提示前缀（`.workbee/RULES.md` 上限 1,500 tokens），以 `blake3` Prefix Hash Guard 检测缓存漂移、用 Loop Breaker 拦截重复错误，并在 broker 内存中缓存只读调用。
- **主机保护与有界存储**：隔离 I/O（`max_io_concurrency = 32`）与本地重执行（`max_exec_concurrency = 8`）并发池，在内存承压时限制执行许可（`min_free_ram_ratio = 0.20`），写入前校验 macOS `/Volumes/` 挂载点，并通过 `workbee gc` 回收过期数据。

## 架构总览

### 1. 双协议入口与共享 Broker 拓扑

无论是 ACP v1 stdio、Orchestrator MCP 还是终端 CLI，所有客户端都连接到由 `broker.lock` 仲裁启动的单一本地 Unix Domain Socket 守护进程（`workbee --broker`），统一管控主机并发、内存压力与共享只读缓存。

```mermaid
flowchart TB
    subgraph Callers["主代理与操作者"]
        ACPClient["T3 Code / ACP 客户端"]
        MCPClient["Claude Code / Codex / Cursor / OpenCode / Pi"]
        CLI["终端操作者 (workbee run / status / ps)"]
    end

    subgraph Entrypoints["单一可执行文件 (workbee)"]
        ACP["workbee (ACP v1 stdio)"]
        MCP["workbee mcp (4 个固定工具)"]
        CMD["CLI 子命令"]
    end

    subgraph Broker["共享本地 Broker (workbee --broker · UDS + broker.lock)"]
        Pools["双并发信号量 (I/O <= 32 · Exec <= 8)"]
        RAM["内存压力闸门 (min_free_ram_ratio = 0.20)"]
        Cache["纯内存只读缓存"]
        WT["Git Worktree 与 GC 管理"]
    end

    subgraph Runtime["工蜂与外部服务"]
        Bees["工蜂群 (只读 · 可写)"]
        LLM["LLM 端点 (Magpie / Ollama / OpenAI / Anthropic / Gemini)"]
        Storage["有界数据目录 (telemetry.jsonl · transcripts · spills · worktrees)"]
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

### 2. 单只工蜂 Code Mode 与失败关闭沙箱流水线

每只工蜂加载字节级一致的固定提示词前缀以提升 KV-Cache 命中率，并仅向模型暴露 `search_tools` 与 `execute_code` 两个工具。JavaScript 在嵌入式 QuickJS-NG（`rquickjs`）中运行，再通过受 `scopePaths` 与 OS 沙箱约束的宿主桥接层访问工作区。

```mermaid
flowchart LR
    Prefix["固定提示词前缀 (.workbee/RULES.md <= 1,500 tokens + blake3 Hash Guard)"]
    Model["快速模型循环 (search_tools + execute_code)"]
    Breaker["Loop Breaker (重复错误熔断)"]
    JS["rquickjs Code Mode (预检 · 64 MiB · 60s · 64 次宿主调用 · 输出溢写)"]
    Bridge["宿主工具桥接 (21 个工具: readFiles · gitShow · gitRestore · editFile · diagnostics · runPreset · publishPr · ...)"]
    Sandbox["失败关闭 OS 沙箱 (macOS Seatbelt .sb / Linux Landlock + rlimit · process_group(0) · scopePaths)"]

    Prefix --> Model
    Model --> JS
    Model -. "重复失败" .-> Breaker
    JS --> Bridge
    Bridge --> Sandbox
    Sandbox -- "有界输出 / 溢写引用" --> JS
    JS -- "单步结果" --> Model
```

### 3. 并行蜂群与自主工作蜂生命周期

主代理通过 `bee_spawn`（或 ACP 会话）将互不重叠的 `scopePaths` 分发给多只工蜂，可写工蜂（`readOnly: false`）在独立 Git worktree 内改码并执行沙箱验证预设命令，最后由主代理通过 `bee_status(batchId)` 汇总精简摘要与两两 `git merge-tree` 冲突预演后再审查合并。

```mermaid
sequenceDiagram
    participant Orchestrator as 主代理
    participant Broker as WorkBee Broker
    participant ReadOnly as 只读工作蜂
    participant Worker as 可写工作蜂
    participant GitHub as 远程 Git / PR

    Orchestrator->>Broker: bee_spawn (并行批次 + 互不重叠 scopePaths)
    Broker->>ReadOnly: 分配 I/O 许可 (只读)
    Broker->>Worker: 分配独立 Git worktree + 执行许可
    ReadOnly-->>Broker: 精简探索结果 / 审查结论
    Worker->>Worker: 按 scopePaths 改文件 + OS 沙箱内 runPreset
    opt 启用 allowPublishPr
        Worker->>GitHub: tools.publishPr (范围、受保护分支与敏感路径检查 -> push + 创建 PR)
    end
    Worker-->>Broker: changedFiles, presetRuns, worktree 与分支
    Orchestrator->>Broker: bee_status (batchId)
    Broker-->>Orchestrator: 精简摘要 + 两两 mergeConflicts 演练结果
    Orchestrator->>GitHub: 独立审查并合并 PR
```

## 工作蜂模式与安全边界

同一只通用工作蜂可以跑两种模式 —— 同一个可执行文件、同一组 21 个内置宿主工具，以及统一的 `[presets].allow` 命令允许清单；`readOnly` 与 `budget`（`quick` | `standard` | `deep`）、`allowPublishPr`（布尔值）与 `scopePaths` 互为正交参数。

| 模式 | 文件系统权限 | 内置工具 | 命令执行 | Git Worktree | `tools.publishPr` | 网络出站 | 适用场景 |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| `readOnly: true`（ACP 通过 `--default-read-only`／`--require-read-only` 失败关闭） | 只读（OS 沙箱把仓库挂载为只读，只有 `session_tmp_dir` 可写） | **14**（读取、搜索、符号、只读 git 与 `gitShow`、`runPreset`、`diagnostics`） | `[presets].allow` 中不需要写入的命令 | 不创建 | 禁用 | 默认封锁 | 仓库盘点、符号搜索、影响分析、多角度 diff 审查 |
| `readOnly: false`（MCP 默认） | 读写（写入严格限定在 `scopePaths` 内） | **21**（只读工具＋受限写入、`gitRestore`、`publishPr`；关闭 `allowPublishPr` 时为 **20**） | `[presets].allow` 的构建／测试预设 | 隔离、复用 linked 或就地 | 可选（受 `[permissions]` 与 `allowPublishPr` 管控） | 沙箱内默认封锁；仅 `publishPr` 由 broker 代理 | 并行功能实现、重构、缺陷修复 |

**21 个内置宿主工具**：所有工具签名都会渲染进所有模式共用的冻结提示词前缀，因此切换允许清单或模式都不会移动缓存前缀（完整语义请参阅 [Code Mode Host Tools](docs/integration.md#code-mode-host-tools)）：

- **所有工作蜂（`readOnly: true` 与 `false` —— 14 个）**：`readFile`、`readFiles`、`searchText`、`getOutline`、`findSymbols`、`listFiles`、`readSkill`、`readSpill`（行范围、`tailLines` 与字面／正则的 `query` 搜索并附上下文）、`gitStatus`、`gitDiff`、`gitLog`、`gitShow`（只读的历史 commit diff 或 `rev` 当时的文件版本）、`runPreset`（统一的 `[presets].allow` 允许清单）与 `diagnostics`（`cargo`、`tsc`、`ruff`、`mypy`、`go`、`eslint`、`biome`、`gradle`、`mvn`、`swift` 的无状态结构化检查，在 OS 沙箱内受 `PresetAllowlist` 管控）。
- **仅可写工作蜂（`readOnly: false`，+7）**：`gitRestore`（在 `scopePaths` 内安全的单文件还原：只读 blob 读取 + 原子写入）、`applyPatch`、`editFile`、`writeFile`、`deleteFile`、`moveFile`，以及在 `allowPublishPr` 解析为 `true` 时的 `publishPr`。

**旧角色名仍可沿用，但每个都会输出弃用警告**：`scout` 与 `verifier` 对应 `readOnly: true`，`editor` 对应 `readOnly: false`。涵盖 MCP `bee_spawn.profile`、ACP 的 `profile` 配置项与 `--default-profile`／`--max-profile` 旗标、`[acp] default_profile`／`max_profile`、`[limits].scout_max_steps`、`[llm.profiles.*]`，以及旧的 `[presets].scout`／`editor`／`verifier` 清单。

## 快速开始

### 让你的 AI 代理帮你安装 WorkBee

如果你正在使用 **Claude Code**、**Codex CLI**、**Cursor**、**OpenCode**、**Antigravity** 或 **T3 Code**，直接复制粘贴以下提示词，即可让代理自动检测操作系统、安装 WorkBee、优先接入 Magpie 或现有 LLM 配置、运行 `doctor` 校验并完成连接：

````text
Install and configure WorkBee on this machine by following https://raw.githubusercontent.com/smile-minecraft/WorkBee/main/docs/agent-install.md:
1. Detect my OS (macOS, Linux, or Windows via WSL2; block WSL1 and tell me to upgrade) and install `workbee` (Homebrew on macOS, shell installer on Linux, or `install-wsl.ps1` on Windows).
2. Check for Magpie first (`magpie status` / `127.0.0.1:3425`): if present, install `magpie-agent-workbee` (`magpie plugin add npm:magpie-agent-workbee`, or `./integrations/magpie-agent-workbee` from a local checkout) and wire WorkBee to a Magpie model or `group/*` route; otherwise run `workbee init -y --json` for Ollama/LM Studio or ask me for my endpoint and env-var/file key reference (never paste plaintext API keys or run `sudo` silently).
3. Verify with `workbee doctor --json`, ask before editing my main-agent config via `workbee connect --write --install-skill` (or print `workbee connect --wsl` JSON on Windows), and run a quick `workbee run --read-only --json "Summarize this repository in 3 bullets"` smoke check.
````

完整代理规范与安全红线请参阅 [docs/agent-install.md](docs/agent-install.md)。

### 安装

WorkBee 在 [GitHub Releases](https://github.com/smile-minecraft/WorkBee/releases/latest) 发布 macOS（`aarch64-apple-darwin`、`x86_64-apple-darwin`）和 Linux（`x86_64-unknown-linux-gnu`、`aarch64-unknown-linux-gnu`、`x86_64-unknown-linux-musl`、`aarch64-unknown-linux-musl`）预编译二进制包，以及 `workbee-installer.sh`、`workbee.rb`、`install-wsl.ps1`（`v0.3.1` 起随版本附带）和 `sha256.sum`。Homebrew tap [`smile-minecraft/homebrew-tap`](https://github.com/smile-minecraft/homebrew-tap) 已上线并在 macOS arm64 真机验证通过；CI（`ubuntu-latest` 的 `installer-smoke`）也会自动实测 Linux tarball 与安装脚本（`--version`、`doctor --offline --json` 与无配置文件 ACP `initialize` 握手），同时运行 `windows-check`（含 `install-wsl.ps1` 模拟测试）与 `magpie-plugin-test`。

| 安装方式 | 命令 | 适用场景 |
| :--- | :--- | :--- |
| Homebrew（macOS / Linuxbrew） | `brew install smile-minecraft/tap/workbee` | 日常安装与 `brew upgrade workbee` |
| Shell 安装脚本（macOS / Linux） | `curl --proto '=https' --tlsv1.2 -LsSf https://github.com/smile-minecraft/WorkBee/releases/latest/download/workbee-installer.sh \| sh` | 未安装 Homebrew 的纯净 Linux 或 macOS 主机；安装到 `$CARGO_HOME/bin`（`~/.cargo/bin`），重跑即可升级 |
| Windows 10/11（WSL2） | `irm https://github.com/smile-minecraft/WorkBee/releases/latest/download/install-wsl.ps1 \| iex` | PowerShell 一键安装到 WSL2（`v0.3.1+` 随版本发布，或在 repo checkout 运行 `.\scripts\install-wsl.ps1`） |
| Cargo binstall（`v0.3.1+`） | `cargo binstall workbee` | 通过 `cargo-binstall` 下载 GitHub Release 预编译 `.tar.gz` |
| 从源码安装 | `cargo install --path crates/workbee-cli` | 从本地仓库编译安装（需要 Rust `>= 1.95`） |

> 发布产物由 `.github/workflows/release.yml` 生成，该工作流由 `cargo-dist`（`0.34.0`）根据 `dist-workspace.toml` 自动生成，CI 会通过 `dist generate --mode=ci --check` 校验配置一致性。为保持单一 `workbee` 可执行文件发布契约，`install-updater` 刻意保持关闭；升级请使用 `brew upgrade workbee` 或重新运行 `workbee-installer.sh`。

### 步骤 1 — 用 `workbee init`（或 Magpie）配置

```sh
workbee init                      # 终端：自动侦测 Magpie、Ollama、LM Studio 后询问
workbee init --preset local       # 本机 Ollama/LM Studio 模型，免费免密钥
workbee init --preset per-role \
  --llm-scout-model 便宜模型 --llm-editor-model 中档模型 --llm-verifier-model 严格模型
workbee doctor --json
```

`workbee init` 会写入 `~/.config/workbee/config.toml`（或 `WORKBEE_CONFIG` 指定的路径），并准备数据目录（默认 `~/.workbee`，也可通过 `WORKBEE_DATA_DIR` 或 `--data-dir` 指定；在 macOS 上，任何 `/Volumes/...` 路径都会先验证是否为真实挂载点，硬盘未挂载时直接失败，不会误写系统盘）。它会**优先侦测本地 Magpie 网关**（`127.0.0.1:3425/v1` 或 `WORKBEE_MAGPIE_URL`），再侦测 Ollama（`127.0.0.1:11434`）与 LM Studio（`127.0.0.1:1234`），将 Magpie 列表拆分为模型与 `group/*` 路由组，并报告哪些常见 API 密钥环境变量已设置——只看名称：密钥值永远不会被读取、打印或写入；`[llm]` 只记录密钥来源（`api_key_env`、`0600` 的 `api_key_file` 或 `api_key_command`）。预设组合：`local`、`cloud`（用 `--llm-*` 参数指定单一端点）、`per-role`（写入 `[llm.profiles.scout|editor|verifier]`——便宜的 scout、中档的 editor、严格的 verifier），以及 `custom`。非交互模式（`-y`）还支持 `--llm-protocol <openai_chat|openai_responses|anthropic_messages|google_gemini>`、`--llm-api-key-file <PATH>`、`--llm-scout-model`、`--llm-editor-model`、`--llm-verifier-model` 与 `--json`（依然没有明文密钥参数）。写入前，init 会对选定端点跑冒烟测试：一只最小工蜂必须成功完成一次真实的 `execute_code`（QuickJS `tools.*`）调用（`--skip-smoke-test` 可跳过实测）。在终端且省略 `--llm-*` 参数时会交互询问端点（检测到 Magpie 时优先推荐 `magpie plugin add npm:magpie-agent-workbee`）；在非终端未带 `-y` 则以明确错误结束。接着 `workbee doctor` 会验证平台（拦截 WSL1）、沙箱后端、`git`、`rg`、可执行文件、`config.toml`、`data_dir`、LLM 端点（含诊断离线 Magpie 网关；`--offline` 改报警告）与正在运行的 broker。

### Magpie Agent 插件（`magpie-agent-workbee`）

如果你使用 [Magpie](https://usemagpie.ai)，WorkBee 在 [`integrations/magpie-agent-workbee/`](integrations/magpie-agent-workbee/README.md) 内置了零依赖的描述文件插件：

```sh
magpie plugin add npm:magpie-agent-workbee          # 从 npm 安装
magpie plugin add ./integrations/magpie-agent-workbee # 从本地 repo checkout 安装
magpie workbee group/default                        # 或在 Magpie Agent 页面选择模型／路由组
magpie workbee disconnect                           # 按字节还原 config.toml
```

- **就地写入 TOML 与脱敏 `api_key`**：Magpie 0.4.0 直接将 `llm.base_url`、`llm.protocol`（`openai_chat`）、`llm.model` 与网关 `llm.api_key` 写入 `~/.config/workbee/config.toml`（不再需要 bridge 进程、`selection.json`、`state.json` 或 `magpie.key`），断开时按字节原样恢复。WorkBee 在 `Debug`、`config show`、`doctor` 与日志中一律屏蔽 `api_key`（环境变量 `WORKBEE_LLM_API_KEY` 仍优先于配置文件）；请保持 `config.toml` 为 `0600` 权限。
- **Magpie Library 同步（`~/.config/workbee/managed/`）**：Magpie 会将勾选的资源同步到 `managed/AGENTS.md`（去除标记注释后追加到冻结系统提示词末尾）、`managed/skills/`（通过符号链接优先加入 `[rules] skill_dirs`）与 `managed/mcp.json`（支持 stdio 与 streamable HTTP 服务器）。名称中的连字符等字符会自动规范化（如 `mc-asset` → `mc_asset`），且默认**仅向只读模式（`readOnly: true`）开放**；如需向可写工作蜂（`readOnly: false`）放行，请在 `config.toml` 添加 `[mcp.policy.<name>]`（例如 `editor_allow_all = true` 或 `editor_allow = ["tool_name"]`，键名沿用旧的 `editor` 前缀以保持向后兼容）。
- **会话请求头与重启 broker**：WorkBee 发出的 HTTP 请求会携带 `User-Agent: workbee/<版本>`，每次工蜂补全请求（含重试与压缩摘要）均附带 `X-Magpie-Session: <sessionId>`。在 Magpie 切换模型后，请等当前工蜂完成后运行 `workbee broker restart` 使新配置生效。
- **从 0.3.x 升级**：请先在 **0.3.x 仍在时**运行 `magpie workbee disconnect`（由旧版 bridge 还原 `[llm]` 并删除 `magpie.key`），确认 `workbee config validate` 通过后再安装 0.4.0 并重新连接。若已直接升级，手动清理步骤见[集成指南的 Magpie 章节](docs/integration.md#magpie-agent-plugin-magpie-agent-workbee)。

### 步骤 2 — 用 `workbee connect` 接入主代理

```sh
workbee connect                        # 预览：只打印目标，不写任何文件
workbee connect --write --install-skill
workbee connect --wsl                  # 在 WSL2 内运行：打印 Windows 侧 MCP／ACP 桥接 JSON
workbee connect --remove               # 撤销已加入的条目
```

`workbee connect` 会侦测本机的 Claude Code、Codex CLI 与 Cursor，并打印每个主代理需要加入的 MCP 配置与目标文件（`~/.claude.json`、`~/.codex/config.toml`、`~/.cursor/mcp.json`）；其他主代理（Gemini CLI、OpenCode、Pi、VS Code）会打印手动设置说明。只有 `--write` 才会动文件：写入前先备份原文件，且只新增 `workbee` 条目，其他设置字节不变。`--install-skill` 还会把 `workbee-swarm` 派工指南安装到主代理的 skill 目录——何时派工蜂、何时自己做，以及如何用 `bee_status` 收敛。在 Windows WSL2 环境下，`workbee connect --wsl [<DISTRO>]` 会直接输出通过 `wsl.exe` 调用 WSL 内绝对路径可执行文件的 Windows 侧 MCP 与 ACP 桥接 JSON（不经过 `bash -lc`，只打印不写文件）。

### 步骤 3 — 跑第一次 swarm

你的主代理现在能看到四个 orchestrator 工具（`bee_spawn`、`bee_status`、`bee_cancel`、`bee_broker_info`）。三个 60 秒可复现的模式：

1. **绘制陌生项目地图**——一次并行派出三只 只读工蜂（`readOnly: true`）（「画出程序入口」「画出测试版图」「画出构建与配置」），scopePaths 互不重叠，再等全部回来拼成一张地图。
2. **分头修不同模块**——每个模块一只 可写工蜂（`readOnly: false`），各自限定文件范围与分支；逐只审查 diff、重跑验证，再合并。
3. **多角度审查同一份 diff**——同一份 diff 让多只 只读工蜂（`readOnly: true`）以不同角度（正确性、安全性、测试）并行审查，最后由你综合得出结论。

在终端也能用 `workbee run "总结这个项目的结构"` 跑单只工蜂。

### 运维命令

| 命令 | 说明 |
| :--- | :--- |
| `workbee status` | 交互式 TUI 树状图：**broker → 召唤者 → 工作项 → bee**。每只 bee 由哪个 orchestrator 召唤（ACP/MCP 握手中的 client 名称、pid 及启动它的上层进程）、在哪个 `workId`/`projectId` 上工作，以及 profile、状态、步数、tokens 与 prompt。`c` 取消选中的 bee，`m` 打开 Mermaid 页面，`a` 切换是否显示已结束的 bee。`--text`、`--mermaid`、`--html [PATH] [--open]` 与 `--json` 可在非终端环境输出同一棵树；HTML 页面从 jsDelivr CDN 加载 Mermaid，离线时只显示图表源码和表格。不会启动 broker。 |
| `workbee ps [-a] [--json]` | 以表格列出相同的 bee。 |
| `workbee run "<task>" [--read-only --keep-worktree --scope 'src/**' --work-id W-1]` | 在终端直接运行一只 bee，把步骤流式输出到 stderr 并打印结果（`-` 表示从 stdin 读取任务），Ctrl-C 可取消。 |
| `workbee cancel <session>... [--cleanup]` | 取消正在运行的 bee。 |
| `workbee logs [-n 100] [-f]` | 打印守护进程日志 `<data_dir>/logs/broker.log`（按 `[broker] log_max_mb` 轮转）。 |
| `workbee broker status\|start\|stop\|restart [--force]` | 查看或控制共享的守护进程。bee 运行时 `stop` 会拒绝，除非 `--force` 取消它们；`restart` 会应用 `config.toml` 的修改。 |
| `workbee config show\|path\|validate` | 打印实际生效的配置、来源、环境变量覆盖与指纹；校验时拒绝未知字段。 |
| `workbee worktrees list\|diff <session>\|drop <session>` | 查看并删除 可写工蜂（`readOnly: false`）保留的 worktree（`diff` 包含未提交与新建的文件；bee 运行中时 `drop` 会拒绝）。 |
| `workbee transcripts list\|show <session> [--full]` | 阅读已保存的 session 对话记录。 |
| `workbee inspect <session> [--json]` | 逐步剖析单个 session 的 tokens、缓存命中、工具延迟与溢写记录。不会启动 broker。 |
| `workbee usage [--days 7] [--json]` | 从 `telemetry.jsonl` 统计每天、每个模型的 tokens，配置 `[llm.pricing]` 时附带费用估算。 |
| `workbee init [--preset local\|cloud\|per-role\|custom] [--llm-protocol P] [--llm-api-key-file PATH] [--llm-scout-model M --llm-editor-model M --llm-verifier-model M] [--skip-smoke-test] [--json] [-y]` | 配置（见上文步骤 1）：优先侦测 Magpie、Ollama 与 LM Studio，实测一次 `execute_code` 后写入 `config.toml`。 |
| `workbee connect [--write] [--remove] [--install-skill] [--wsl [<DISTRO>]]` | 接入（见上文步骤 2）：预览／写入／撤销 Claude Code、Codex CLI、Cursor 中的 `workbee` MCP 条目，或打印 Windows WSL2 桥接 JSON。 |
| `workbee doctor [--json] [--offline]` | 诊断（见上文步骤 1），含 Magpie 网关检查。 |
| `workbee gc [--dry-run] [--json]` | 回收过期 worktree、残留溢写文件与过期对话记录。正在运行的 broker 仍持有的 session 不会被动到。 |
| `workbee completions <bash\|zsh\|fish\|…>` | 打印 shell 补全脚本。 |
| `workbee` / `workbee mcp` / `workbee --broker` | 通过 stdio 提供 ACP v1（默认）、Orchestrator MCP 服务器，以及 broker 守护进程（通常按需自动启动）。 |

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

代理会返回 `agentInfo { name: "workbee", version }`，默认将每个会话设为读写模式（`readOnly: false`，默认 `scope_to_cwd = true`、`keep_worktree = true`、`reuse_linked_worktree = true`），写入受 `scopePaths`（默认为 `cwd`）与操作系统沙箱约束，按步通过 `session/update` 流式输出进度，并立即响应 `session/cancel`（如需注册严格只读的代理，请传入 `--require-read-only`）。通用 ACP 客户端的启动默认值写在 `config.toml` 的 `[acp]` 区段（`default_read_only`、`require_read_only`、`scope_to_cwd`、`keep_worktree`、`reuse_linked_worktree`），也可以用 `--default-read-only`、`--require-read-only`、`--scope-to-cwd`、`--keep-worktree`、`--reuse-linked-worktree`（或环境变量 `WORKBEE_DEFAULT_READ_ONLY`、`WORKBEE_REQUIRE_READ_ONLY`、`WORKBEE_SCOPE_TO_CWD`、`WORKBEE_KEEP_WORKTREE`、`WORKBEE_REUSE_LINKED_WORKTREE`）按注册覆盖，借此注册多个角色分身，借助 `session/set_config_option` 切换 `readOnly` 与 `budget`（`quick`、`standard`、`deep`），或在提示词中独占一行放置不具提权能力的 `<!-- workbee: {...} -->` 标记传递追踪字段与收窄写入范围（即使编排器在前面加入了自己的指令也有效）。每次可写工作蜂（`readOnly: false`）回合结束时，代理还会以纯文本报告改动所在位置：保留的 worktree、分支、commit 与变更文件；工蜂也可以通过 `tools.publishPr` 显式 commit、推送分支并创建 PR。`_meta.workbee` 支持 `readOnly`、`scopePaths`、`model`、`projectId`、`workId`、`tags`、`skills`、`useWorktree`、`keepWorktree`、`branchName`、`maxSteps`、`maxContextTokens` 与 `timeoutSecs`；所有上限均受 `config.toml` 约束，任何收窄都会记录在 `_meta.telemetry.clampedFields` 中返回。

完整的多分身注册示例（`workbee-scout` / `workbee-verifier` / `workbee-editor`）、单入口动态切换配置、前导标记收窄规则以及 ACP 与 `bee_spawn` MCP 的选用时机，请参阅英文[集成指南](docs/integration.md)。

### Claude Code / OpenCode / Codex / Pi（Orchestrator MCP）

编排代理通过四个 MCP 工具（`bee_spawn`、`bee_status`、`bee_cancel`、`bee_broker_info`）调度蜂群。每个 `bee_spawn` 任务用 `allowPublishPr` 决定工蜂能否自行发 PR：省略时默认为 `false`，MCP 的 可写工蜂（`readOnly: false`）只留下干净的 worktree 与分支，由编排方自行 commit、push 并开 PR（需要工蜂自行发 PR 时才设 `true`）；`config.toml` 的 `[permissions] allow_publish_pr = false` 是所有传输的硬上限，ACP 会话默认可发 PR，可用 `_meta.workbee.allowPublishPr`、session config option 或 prompt directive 收窄为关闭。收敛整批工蜂成果时，以 `batchId` 查询 `bee_status`：默认返回每只一行的 compact 摘要（由 broker 计算的 `changedFiles`、`presetRuns`、停止原因与 pairwise `mergeConflicts` 干跑结果），`sessionIds` 查询则保持 full 详细程度；任务可带可选的 `outputSchema`，让工蜂的最终回答成为通过验证的 JSON（`structuredOutput`）。配置 `workbee mcp`：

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

所有配置都在 `config.toml`（`~/.config/workbee/config.toml`，或 `WORKBEE_CONFIG`）。未知字段会被拒绝，拼写错误会直接报错，而不是被静默忽略。环境变量仍可作为单个进程的覆盖，`workbee config show` 会列出当前生效的覆盖。

```toml
[llm]
base_url = "http://127.0.0.1:4000/v1"   # OpenAI-compatible; without it bees report runner_unavailable
model = "fast-coder"
api_key_env = "MY_LLM_KEY"              # or api_key_file = "~/.config/workbee/llm.key"
                                        # or api_key_command = ["security", "find-generic-password", "-s", "llm", "-w"]
max_retries = 2                         # transport errors, 408/409/429 and 5xx, honouring Retry-After
stream_idle_timeout_secs = 120

[llm.profiles.editor]                   # 旧版角色路由（scout / verifier / editor），仍会解析并输出弃用警告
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
allow = ["rg", "git status", "git diff", "git log", "cargo test", "cargo clippy", "bun test"]  # 所有工作蜂共用同一份允许清单

[acp]
carry_turns = 3                         # earlier ACP turns replayed into a follow-up (0 = independent turns)
default_read_only = false               # 客户端既未指定 `readOnly` 也未带 `_meta.workbee` 时的默认模式
require_read_only = false               # 把本进程的每个会话固定为 `readOnly: true`，拒绝读写请求
```

- **一个守护进程，一份配置。** 所有客户端共享同一个 broker，而 broker 使用它启动时加载的配置，并报告该配置的指纹。客户端发现自己的配置不同会记录警告，`workbee status`、`workbee broker status` 与 `workbee doctor` 也会显示。修改 `config.toml` 后请运行 `workbee broker restart`。
- `WORKBEE_LLM_BASE_URL` 与 `WORKBEE_LLM_MODEL` 覆盖 `[llm] base_url`／`model`；`WORKBEE_DATA_DIR` 覆盖 `storage.data_dir`（都未设置时回退到 `~/.workbee`）；`WORKBEE_RUNTIME_DIR` 覆盖 `broker.sock` 与 `broker.lock` 所在的 `/tmp/workbee-<uid>`。
- `WORKBEE_DEFAULT_READ_ONLY`、`WORKBEE_REQUIRE_READ_ONLY`、`WORKBEE_SCOPE_TO_CWD`、`WORKBEE_KEEP_WORKTREE` 与 `WORKBEE_REUSE_LINKED_WORKTREE` 会覆盖 `config.toml` 中 `[acp]` 的 ACP 启动默认值（对应 `--default-read-only`、`--require-read-only`、`--scope-to-cwd`、`--keep-worktree`、`--reuse-linked-worktree`）。
- `config.toml` 中的 `[budgets.quick]`、`[budgets.standard]` 与 `[budgets.deep]` 可覆盖内置预算比例（`1/3` 且步数下限为 8、`2/3`、`1x`），且始终受 `[limits]` 夹限。
- `config.toml` 中的 `[mcp.servers.<name>]` 让工蜂能在 Code Mode 中以 `mcp.<name>.<tool>()` 调用该 stdio 或 streamable HTTP（`url`）MCP 服务器的工具，并按 `readOnly` 模式过滤（从 Magpie `managed/mcp.json` 导入的服务器通过 `[mcp.policy.<name>]` 控制可写工作蜂的权限）。只有本机管理员能声明或放行服务器，详见[下游 MCP 服务器](docs/integration.md#downstream-mcp-servers-in-code-mode-mcpservers)。
- 仓库根目录的 `.workbee/RULES.md` 用于提供简明且带哈希版本的工蜂规则（上限 1,500 tokens）。默认不会自动将 `AGENTS.md` 或 `skills/` 目录载入共享前缀。

## Workspace 结构

- `crates/workbee-core`：核心类型、`PolicyProfile`、配置／存储／GC、`RULES.md` 与 skill 加载器、冻结提示前缀、Prefix Hash Guard、Loop Breaker 以及 Telemetry/Transcript v1 Schema。
- `crates/workbee-sandbox`：macOS Seatbelt（`.sb`）和 Linux Landlock/`rlimit` 沙箱，支持 `process_group(0)` 进程树清理。
- `crates/workbee-codemode`：嵌入式 `rquickjs`（QuickJS-NG）沙箱、预检校验器、MCP（`rmcp`）桥接与工具索引。
- `crates/workbee-broker`：本地 Unix Domain Socket broker、双信号量限流、内存压力门控、纯内存只读缓存以及 Git worktree／GC 管理器。
- `crates/workbee-acp`：稳定的 ACP v1 代理实现、薄 stdio shim、`subagent_update` 流式输出以及可选的 `unstable_protocol_v2` 路由钩子。
- `crates/workbee-mcp`：轻量 Orchestrator MCP 服务器（`bee_spawn`、`bee_status`、`bee_cancel`、`bee_broker_info`）。
- `crates/workbee-cli`：单二进制入口（`workbee`、`workbee mcp`、`workbee --broker`、`workbee status`、`workbee run`、`workbee ps`、`workbee broker`、`workbee config`、`workbee init`、`workbee doctor`、`workbee gc`）。包名设为 `workbee` 以使 `cargo-dist` 发布名为 `workbee` 的可执行文件，目录名保留 `-cli` 后缀。

### 在 Windows 上：使用 WSL2

原生 Windows 可执行文件**尚未发布**：fail-closed 沙箱只有 macOS Seatbelt 与 Linux Landlock。在 Windows 上，请通过 PowerShell 一键脚本在 **WSL2 内**安装与运行 WorkBee（`install-wsl.ps1` 自 `v0.3.1` 起随 Release 附带，或在 repo checkout 运行 `.\scripts\install-wsl.ps1`）：

```powershell
# 在 PowerShell 运行（若尚未安装 WSL2，请先以管理员身份运行：wsl --install）
irm https://github.com/smile-minecraft/WorkBee/releases/latest/download/install-wsl.ps1 | iex
```

`install-wsl.ps1` 支持 `-Distro`、`-Version`、`-SkipDoctor` 与 `-NonInteractive`；它会拦截 WSL1 发行版（提示 `wsl --set-version <distro> 2`）、在不调用 `sudo` 的前提下检查 `curl` 与 `git`、在 WSL2 内安装 Linux 二进制，并验证 `workbee --version` 与 `workbee doctor --offline`。

若要把 **Windows 侧主代理**（Claude Code、Cursor、Codex、T3 Code）接入 WSL2 内的 WorkBee，请在 WSL2 内运行 `workbee connect --wsl [<DISTRO>]`。它会打印直接指向 WSL 内绝对可执行文件路径的 `wsl.exe` MCP 与 ACP 桥接 JSON（绝不经过 `bash -lc`，以免 `.bashrc` 输出破坏 stdio JSON-RPC；只打印不写文件）。若在 Windows 运行 Magpie 并让 WSL2 内的 WorkBee 连接，请开启 Magpie 的「Share on local network」，或在 `%USERPROFILE%\.wslconfig` 设置 `networkingMode=mirrored`。

`workbee doctor` 会先验证平台：WSL1 是阻断性失败（没有 namespaces，Landlock 无法运行）；WSL2 通过检查。

WSL2 内的限制：

- 工蜂只能通过 Linux 沙箱运行 presets，无法在 WSL2 内调用 Windows 可执行文件（`.exe`）。
- 数据目录与仓库请放在 WSL 原生文件系统（例如 `~/` 下）。位于 `/mnt/<drive>/` 的 git worktree 与文件 I/O 需要跨 9P 桥接，非常缓慢；`workbee doctor` 会在检测到数据目录或当前仓库位于该处时给出警告。
- 原生 Windows 支持列入后续版本；在那之前，WSL2 是 Windows 上的正式支持路径。

## 开发与测试

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build --release --bin workbee
```

`tests/swarm_stress.rs` 会直接驱动构建出的 `workbee` 二进制完成 CLI 冒烟测试，启动 20 个并发客户端验证单 broker 仲裁，断言 `max_exec_concurrency` 生效，验证 ACP 与 MCP 可无冲突共享同一 broker，并检查 `cargo-dist` 单一可执行文件打包契约。

## 许可证

本项目采用 MIT 或 Apache-2.0 双授权，您可任选其一：

- [Apache License, Version 2.0](LICENSE-APACHE)
- [MIT license](LICENSE-MIT)