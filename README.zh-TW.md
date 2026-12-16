<div align="center">
  <img src="assets/workbee-color.svg" alt="WorkBee Logo" width="120" height="120" />
  <h1>WorkBee</h1>
  <p><strong>單一執行檔 Rust ACP/MCP 子代理蜂群執行層：內建預設失敗關閉 OS 沙箱、QuickJS Code Mode 與 KV-Cache 治理。</strong></p>
  <p>
    <a href="https://github.com/smile-minecraft/WorkBee/releases/latest"><img src="https://img.shields.io/github/v/release/smile-minecraft/WorkBee" alt="Latest Release" /></a>
    <a href="https://github.com/smile-minecraft/WorkBee/actions/workflows/ci.yml"><img src="https://github.com/smile-minecraft/WorkBee/actions/workflows/ci.yml/badge.svg" alt="CI" /></a>
    <a href="#授權條款"><img src="https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg" alt="License: MIT OR Apache-2.0" /></a>
    <a href="https://www.rust-lang.org/"><img src="https://img.shields.io/badge/Rust-1.95%2B-orange.svg" alt="Rust 1.95+" /></a>
    <a href="llms.txt"><img src="https://img.shields.io/badge/llms.txt-ready-10b981.svg" alt="llms.txt" /></a>
  </p>
  <p>
    <a href="README.md">English</a> | 繁體中文 | <a href="README.zh-CN.md">简体中文</a> | <a href="README.ja.md">日本語</a> | <a href="README.ko.md">한국어</a>
  </p>
  <p>
    <a href="#架構總覽">架構總覽</a> ·
    <a href="#工蜂模式與安全邊界">工蜂模式</a> ·
    <a href="#快速開始">快速開始</a> ·
    <a href="#掛載-workbee">ACP 與 MCP</a> ·
    <a href="#設定說明">設定說明</a> ·
    <a href="docs/integration.md">整合指南</a>
  </p>
</div>

WorkBee 是掛在主 AI 寫碼代理（如 **Claude Code**、**Codex CLI**、**Cursor**、**OpenCode**、**Pi**、**Antigravity** 或 **T3 Code**）底下的平行工蜂執行層，而不是互動式聊天代理。它以單一 Rust 執行檔同時提供 **ACP v1 代理**與 **Orchestrator MCP 伺服器**，專為高併發子代理蜂群打造：把快模型鎖進預設失敗關閉（fail-closed）的作業系統沙箱裡執行，兼顧確定性的 KV-Cache 上下文治理、主機資源上限與系統碟零堆積。

## 功能特色

- **單一執行檔，雙重協定入口**：只需一個 `workbee` 執行檔，即可同時提供 ACP v1 stdio 代理（`workbee`）、Orchestrator MCP 伺服器（`workbee mcp`），並在需要時自我重執行啟動共用的本機 Unix Domain Socket broker（`workbee --broker`），免去多程式版本不同步的困擾。
- **單一通用 Worker + `readOnly` 開關**：以單一通用工蜂搭配布林 `readOnly` 開關與正交參數（`budget`、`allowPublishPr`、`scopePaths`）取代舊有的三角色（`scout`／`verifier`／`editor`）切割，並整合為單一 `[presets].allow` 命令白名單，同時對舊 `profile` 設定與旗標維持向後相容。
- **預設失敗關閉的 OS 沙箱**：在 macOS 使用 Seatbelt（`.sb`）、在 Linux 使用 Landlock 與 `rlimit` 隔離，搭配 `process_group(0)` 行程樹清理與正規化 `scopePaths` 邊界檢查（`readOnly: true` 將 repo 鎖為唯讀、僅允許寫入 `session_tmp_dir`、不建立 worktree 並強制停用 `tools.publishPr`）。
- **內嵌 Code Mode 沙箱**：模型介面固定僅暴露兩個工具（`search_tools` 與 `execute_code`），底層採用 `rquickjs`（QuickJS-NG），並提供 pre-flight 檢查、64 MiB／60 秒／64 次主機呼叫上限、超長輸出溢寫（output spill）與 **21** 個內建主機工具（`readOnly: true` 提供 **14** 個、`readOnly: false` 且啟用 `allowPublishPr` 提供 **21** 個、關閉 `allowPublishPr` 則為 **20** 個）。
- **自主讀寫與發布 PR 閉環**：`readOnly: false` 工蜂可在獨立、複用 linked 或原地工作區中作業，支援建立、編輯、修補、還原、移動與刪除檔案（`tools.writeFile`、`tools.editFile`、`tools.applyPatch`、`tools.gitRestore`、`tools.moveFile`、`tools.deleteFile`），以 `tools.readSpill` 讀取溢寫片段或做關鍵字／正規搜尋，執行無狀態結構化診斷（`tools.diagnostics`），並能透過 `tools.publishPr` 在範圍、受保護分支、機密檔案與提交訊息守衛下自行 commit、push 與開立 PR。
- **KV-Cache 治理與智慧壓縮**：跨整個蜂群凍結完全無關模式的共享前綴（`Block 1` + `Block 1b` + `Block 2` + `Block 3`，`.workbee/RULES.md` 上限 1,500 tokens）與單一 `blake3` `prefix_hash`；`User #1` 依穩定度由最共享排到單次工作階段資訊；在 4-breakpoint 預算內安插多輪 rolling 與 `[CONTEXT_HANDOFF]` `cache_control` 斷點；Layer 1 剪枝低於 `[compaction].min_prune_reclaim_tokens`（`4096`）時自動延後以保護快取；LLM 摘要重構保留 `tools` 並以 `tool_choice: "none"` 複用快取；Anthropic 回報並將 `LlmUsage.input` 正規化為含快取讀寫的總輸入量。
- **主機保護與有界儲存**：將 I/O（`max_io_concurrency = 32`）與本機重型執行（`max_exec_concurrency = 8`）執行緒池分離，在記憶體吃緊時透過 `min_free_ram_ratio = 0.20` 節流，寫入前驗證 macOS `/Volumes/` 掛載點，並透過 `workbee gc` 定期回收過期資料。

## 架構總覽

### 1. 雙協定入口與共用 Broker 拓撲

所有用戶端介面——無論是 ACP v1 stdio、Orchestrator MCP 還是 CLI——都透過 `broker.lock` 仲裁連往同一個本機 Unix Domain Socket 背景服務（`workbee --broker`），統一管控主機併發數、記憶體壓力閘門與唯讀記憶體快取。

```mermaid
flowchart TB
    subgraph Callers["主代理與操作者"]
        ACPClient["T3 Code / ACP 用戶端"]
        MCPClient["Claude Code / Codex / Cursor / OpenCode / Pi"]
        CLI["終端機操作（workbee run / status / ps）"]
    end

    subgraph Entrypoints["單一執行檔（workbee）"]
        ACP["workbee（ACP v1 stdio）"]
        MCP["workbee mcp（4 個固定工具）"]
        CMD["CLI 子命令"]
    end

    subgraph Broker["共用本機 Broker（workbee --broker · UDS + broker.lock）"]
        Pools["雙重信號量（I/O <= 32 · Exec <= 8）"]
        RAM["記憶體壓力閘門（min_free_ram_ratio = 0.20）"]
        Cache["純記憶體唯讀快取"]
        WT["Git Worktree 與 GC 管理"]
    end

    subgraph Runtime["通用工蜂與外部服務"]
        Bees["單一通用 Worker（readOnly: true | false）"]
        LLM["LLM 端點（Magpie / Ollama / OpenAI / Anthropic / Gemini）"]
        Storage["有界資料目錄（telemetry.jsonl · transcripts · spills · worktrees）"]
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

### 2. 單一工蜂 Code Mode 與預設失敗關閉沙箱管線

每隻工蜂皆共享同一份無關模式的凍結提示詞前綴（`Block 1 + Block 1b + Block 2 + Block 3`）以維持高 KV-Cache 命中率，模型介面只露出 `search_tools` 與 `execute_code`。JavaScript 在內嵌 QuickJS-NG（`rquickjs`）內執行，再經由受 `readOnly`、正規化 `scopePaths` 與 OS 沙箱保護的主機橋接層存取實際工具。

```mermaid
flowchart LR
    Prefix["凍結提示詞前綴（Block 1 + Block 1b + Block 2 + Block 3 · blake3 雜湊守衛）"]
    Model["快速 LLM 迴圈（search_tools + execute_code · rolling cache_control）"]
    Breaker["迴圈熔斷器（連續重複失敗即中止）"]
    JS["rquickjs Code Mode（Pre-flight · 64 MiB · 60s · 64 次呼叫 · 輸出溢寫）"]
    Bridge["主機工具橋接（readOnly: true 14 · readOnly: false 21 · 關閉 PR 20）"]
    Sandbox["預設失敗關閉 OS 沙箱（macOS Seatbelt .sb / Linux Landlock + rlimit · process_group(0) · scopePaths）"]

    Prefix --> Model
    Model --> JS
    Model -. "連續失敗" .-> Breaker
    JS --> Bridge
    Bridge --> Sandbox
    Sandbox -- "有界輸出 / spill 參照" --> JS
    JS -- "執行結果" --> Model
```

### 3. 平行蜂群與自主工蜂生命週期

主代理透過 `bee_spawn`（或 ACP 工作階段）派發互不重疊的子任務：`readOnly: true` 工蜂直接在唯讀沙箱中對目標 `cwd` 進行探索或執行診斷而不建立 worktree；`readOnly: false` 工蜂則在獨立 Git worktree 內編輯受限檔案、執行沙箱驗證並可視設定開立 PR，最後由主代理獨立審查並合併。

```mermaid
sequenceDiagram
    participant Orchestrator as 主代理
    participant Broker as WorkBee Broker
    participant RO as 唯讀工蜂（readOnly: true）
    participant RW as 讀寫工蜂（readOnly: false）
    participant GitHub as 遠端 Git / PR

    Orchestrator->>Broker: bee_spawn（平行批次 + readOnly + 互不重疊 scopePaths）
    Broker->>RO: 分配 I/O 許可（唯讀 repo + session_tmp_dir，不建 worktree）
    Broker->>RW: 分配獨立 Git worktree 與 exec 許可
    RO-->>Broker: 回報探索摘要 / 診斷結論
    RW->>RW: 在 OS 沙箱內編輯受限檔案並執行 runPreset / diagnostics
    opt 啟用 allowPublishPr
        RW->>GitHub: tools.publishPr（通過範圍、分支與機密檢查後 push 並開 PR）
    end
    RW-->>Broker: 回報 changedFiles、presetRuns、worktree 與分支
    Orchestrator->>Broker: bee_status（batchId）
    Broker-->>Orchestrator: 精簡彙總 + 成對 mergeConflicts 空跑檢測
    Orchestrator->>GitHub: 獨立審查並合併 PR
```

## 工蜂模式與安全邊界

WorkBee 採用**單一通用 Worker**，由布林 `readOnly` 開關搭配三個正交參數（`budget`、`allowPublishPr`、`scopePaths`）控制：

| 模式 | 預設介面 | 檔案系統權限 | 內建工具數量 | 指令執行 | Git Worktree | `tools.publishPr` | 網路對外連線 | 典型用途 |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| `readOnly: true` | ACP（`[acp].default_read_only = true`） | 唯讀 repo（僅 `session_tmp_dir` 可寫；套用敏感路徑防護） | **14**（12 項唯讀／搜尋／Git 檢視 + `runPreset` + `diagnostics`） | 統一 `[presets].allow`（攔截寫入型 git preset） | 無 | 永遠停用 | 預設阻斷（macOS 可選 `allow_loopback`） | 程式碼導覽、符號搜尋、diff 審查、跑測試與 linter |
| `readOnly: false` | MCP `bee_spawn`（`readOnly` 預設 `false`） | 讀寫（嚴格限縮於 `scopePaths` 內） | **21**（`14` + `6` 項受限寫入 + `publishPr`；關閉 `allowPublishPr` 時為 **20**） | 統一 `[presets].allow` | 獨立、複用 linked 或原地修改 | 選配（受 `[permissions]` 與 `allowPublishPr` 雙重守衛） | 沙箱內阻斷；僅 `publishPr` 經由 broker 執行 | 平行功能實作、重構、錯誤修復 |

**內建主機工具（共 21 項）**——凍結提示詞前綴的 Block 1b 會不分模式統一渲染所有內建工具簽章，確保整個蜂群共用同一份 KV-Cache 前綴雜湊（完整參數語意請見 [Code Mode Host Tools](docs/integration.md#code-mode-host-tools)）：

- **所有工蜂共用（`readOnly: true` 與 `readOnly: false` — 14 項）**：`readFile`、`readFiles`、`searchText`、`getOutline`、`findSymbols`、`listFiles`、`readSkill`、`readSpill`（支援行號範圍、`tailLines` 以及帶上下文的字面／正規 `query` 搜尋）、`gitStatus`、`gitDiff`、`gitLog`、`gitShow`（唯讀檢視指定 `rev` 的 commit diff 或歷史檔案版本）、`runPreset`（統一 `[presets].allow` 白名單）與 `diagnostics`（在 OS 沙箱內依白名單執行 `cargo`、`tsc`、`ruff`、`mypy`、`go`、`eslint`、`biome`、`gradle`、`mvn`、`swift` 無狀態結構化診斷）。
- **僅限讀寫模式（`readOnly: false` — +7 項，未開 `publishPr` 時 +6 項）**：`gitRestore`（在 `scopePaths` 內從歷史 commit 唯讀讀出並原子寫回以安全還原單檔）、`applyPatch`、`editFile`、`writeFile`、`deleteFile`、`moveFile` 與 `publishPr`（當 `allowPublishPr` 解析為 `true` 時可用）。

> **向後相容說明**：舊版 `profile` 參數（`scout`、`verifier`、`editor`）、`[presets].scout|verifier|editor`、`[acp].default_profile|max_profile`、`[limits].scout_max_steps`、`[llm.profiles.*]` 以及 CLI `--default-profile`／`--max-profile`／`--profile` 皆持續相容並輸出棄用警告（`scout`／`verifier` 對應至 `readOnly: true`，`editor` 對應至 `readOnly: false`）；若在同一請求同時傳入相互矛盾的 `readOnly` 與 `profile`，系統會直接拒絕並回傳明確錯誤。

## 快速開始

### 讓你的 AI 代理幫你安裝 WorkBee

若你正在使用 **Claude Code**、**Codex CLI**、**Cursor**、**OpenCode**、**Antigravity** 或 **T3 Code**，直接貼上下列提示詞，就能讓你的主代理自動偵測作業系統、安裝 WorkBee、接上 Magpie 或現有 LLM 端點、用 `doctor` 驗證並完成自身掛載：

````text
請依照 https://raw.githubusercontent.com/smile-minecraft/WorkBee/main/docs/agent-install.md 的規範在本機安裝並設定 WorkBee：
1. 偵測我的作業系統（macOS、Linux 或 Windows WSL2；若偵測到 WSL1 請攔截並提示升級）並安裝 `workbee`（macOS 用 Homebrew、Linux 用 shell installer、Windows 用 `install-wsl.ps1`）。
2. 優先檢查 Magpie（`magpie status` / `127.0.0.1:3425`）：若有安裝則裝上 `magpie-agent-workbee`（`magpie plugin add npm:magpie-agent-workbee`，或本機 repo 的 `./integrations/magpie-agent-workbee`）並綁定 Magpie 模型或 `group/*` 路由；否則對 Ollama/LM Studio 執行 `workbee init -y --json`，或詢問我端點與環境變數／金鑰檔參考（絕不讀取、印出或貼上明文 API key，也不在未經同意下執行 `sudo`）。
3. 執行 `workbee doctor --json` 檢查環境，修改主代理設定前先徵求我的同意再執行 `workbee connect --write --install-skill`（Windows 則印出 `workbee connect --wsl` JSON），最後執行 `workbee run --read-only --json "Summarize this repository in 3 bullets"` 完成冒煙測試。
````

完整規範與安全紅線請參閱 [docs/agent-install.md](docs/agent-install.md)。

### 安裝方式

WorkBee 於 [GitHub Releases](https://github.com/smile-minecraft/WorkBee/releases/latest) 提供 macOS（`aarch64-apple-darwin`、`x86_64-apple-darwin`）與 Linux（`x86_64-unknown-linux-gnu`、`aarch64-unknown-linux-gnu`、`x86_64-unknown-linux-musl`、`aarch64-unknown-linux-musl`）預編譯二進位檔，以及 `workbee-installer.sh`、`workbee.rb`、`install-wsl.ps1`（`v0.3.1+`）與 `sha256.sum`。[`smile-minecraft/homebrew-tap`](https://github.com/smile-minecraft/homebrew-tap) 已上線並於 `macOS arm64` 實機驗證；CI 的 `installer-smoke`（`ubuntu-latest`）亦會自動驗證 Linux tarball 與安裝腳本（`--version`、`doctor --offline --json` 與免設定 ACP `initialize`），同時跑完 `windows-check`（含 `install-wsl.ps1` mock 測試）與 `magpie-plugin-test`。

| 安裝途徑 | 指令 | 適用情境 |
| :--- | :--- | :--- |
| Homebrew（macOS / Linuxbrew） | `brew install smile-minecraft/tap/workbee` | 日常安裝與 `brew upgrade workbee` 升級 |
| Shell 安裝腳本（macOS / Linux） | `curl --proto '=https' --tlsv1.2 -LsSf https://github.com/smile-minecraft/WorkBee/releases/latest/download/workbee-installer.sh \| sh` | 無 Homebrew 的乾淨 Linux／macOS 主機；裝入 `$CARGO_HOME/bin`（`~/.cargo/bin`），升級時重跑即可 |
| Windows 10/11（WSL2） | `irm https://github.com/smile-minecraft/WorkBee/releases/latest/download/install-wsl.ps1 \| iex` | WSL2 一鍵 PowerShell 安裝（`v0.3.1+`，或於 repo 執行 `.\scripts\install-wsl.ps1`） |
| Cargo binstall（`v0.3.1+`） | `cargo binstall workbee` | 透過 `cargo-binstall` 下載 GitHub Release 預編譯 `.tar.gz` |
| 從原始碼編譯 | `cargo install --path crates/workbee-cli` | 於本機 checkout 建置（需 Rust `>= 1.95`） |

> 釋出產物由 `dist-workspace.toml` 透過 `cargo-dist`（`0.34.0`）產生至 `.github/workflows/release.yml`，CI 會以 `dist generate --mode=ci --check` 驗證同步。`install-updater` 刻意停用以維持單一 `workbee` 執行檔契約；請使用 `brew upgrade workbee` 或重新執行 `workbee-installer.sh` 升級。

### 步驟 1 — 用 `workbee init`（或 Magpie）設定

```sh
workbee init                      # 互動終端機：自動偵測 Magpie、Ollama、LM Studio 後引導設定
workbee init --preset local       # 本機 Ollama / LM Studio 模型，免金鑰
workbee init -y --preset cloud \
  --llm-base-url https://api.example.com/v1 --llm-model fast-coder --llm-api-key-env MY_LLM_KEY
workbee doctor --json
```

`workbee init` 會寫入 `~/.config/workbee/config.toml`（或 `$WORKBEE_CONFIG`）並產生統一的 `[llm]` 與 `[presets].allow` 設定，同時準備資料目錄（預設 `~/.workbee`，可用 `WORKBEE_DATA_DIR` 或 `--data-dir` 覆寫；在 macOS 上若為 `/Volumes/...` 路徑會先驗證實際掛載點，避免外接硬碟未掛載時寫進系統碟）。執行時會優先探測本機 **Magpie** 閘道（`127.0.0.1:3425/v1` 或 `WORKBEE_MAGPIE_URL`），其次是 Ollama（`127.0.0.1:11434`）與 LM Studio（`127.0.0.1:1234`），將 Magpie 選項分類為模型與 `group/*` 路由群組，並僅列出已設定的常見 API key 環境變數「名稱」——絕不讀取、印出或寫入任何金鑰值；`[llm]` 只記錄金鑰來源（`api_key_env`、`0600` 權限的 `api_key_file` 或 `api_key_command`）。內建預設組包含 `local`、`cloud`（依 `--llm-*` 寫入單一端點）與 `custom`（舊版 `per-role` 仍可相容但會觸發棄用警告）；非互動模式（`-y`）支援 `--llm-protocol <openai_chat|openai_responses|anthropic_messages|google_gemini>`、`--llm-api-key-file <PATH>` 與 `--json`（同樣不提供明文金鑰旗標）。寫入設定前，`init` 會先用一隻最小工蜂執行一次真實的 `execute_code`（QuickJS `tools.*`）冒煙測試（加 `--skip-smoke-test` 可略過）。最後建議以 `workbee doctor` 驗證作業系統（阻斷 WSL1）、沙箱後端、`git`、`rg`、執行檔、`config.toml`（檢查是否有已棄用的設定鍵）、`data_dir`、LLM 端點（含診斷離線 Magpie 閘道；`--offline` 改為警告）與執行中的 broker。

### Magpie Agent 插件（`magpie-agent-workbee`）

若你透過 [Magpie](https://usemagpie.ai) 管理模型路由，WorkBee 隨附零外部依賴的描述符插件 [`integrations/magpie-agent-workbee/`](integrations/magpie-agent-workbee/README.md)：

```sh
magpie plugin add npm:magpie-agent-workbee            # 從 npm 安裝
magpie plugin add ./integrations/magpie-agent-workbee   # 從本機 repo checkout 安裝
magpie workbee group/default                          # 或於 Magpie Agents 頁面挑選模型
magpie workbee disconnect                             # 逐位元組還原 config.toml
```

- **原地 TOML 寫入與遮罩保護**：Magpie 會直接將 `llm.base_url`、`llm.protocol`（`openai_chat`）、`llm.model` 與閘道 `llm.api_key` 寫入 `~/.config/workbee/config.toml`（不再需要額外 bridge 行程、`selection.json`、`state.json` 或 `magpie.key`），中斷連接時會逐位元組還原原設定。WorkBee 會在 `Debug`、`config show`、`doctor` 與日誌中遮罩 `api_key`（環境變數 `WORKBEE_LLM_API_KEY` 仍具有最高覆寫權）；請保持 `config.toml` 為 `0600`。
- **Magpie Library 同步（`~/.config/workbee/managed/`）**：Magpie 會同步 `managed/AGENTS.md`（去除標記行後附加至凍結系統提示詞）、`managed/skills/`（符號連結並置於 `[rules] skill_dirs` 最前順位）與 `managed/mcp.json`（支援 stdio 與 streamable HTTP 伺服器）。含連字號的託管 MCP 名稱會自動正規化（如 `mc-asset` → `mc_asset`），預設僅開放 `read_only`／`verification` 工具並阻斷 `mutating` 工具；若需授權 `readOnly: false` 讀寫工蜂使用寫入型 MCP 工具，可在 `config.toml` 加上 `[mcp.policy.<name>]`（如 `editor_allow_all = true` 或 `editor_allow = ["tool_name"]`）。
- **Session 標頭與重啟生效**：WorkBee 在 HTTP 請求會帶上 `User-Agent: workbee/<version>`，並於每次工蜂補全請求附上 `X-Magpie-Session: <sessionId>`。於 Magpie 切換模型後，請在無執行中工蜂時執行 `workbee broker restart` 套用新設定。
- **從 0.3.x 升級**：請先在仍為 `0.3.x` 時執行 `magpie workbee disconnect` 讓舊版 bridge 還原 `[llm]` 並移除 `magpie.key`，確認 `workbee config validate` 通過後再升級至 `0.4.0+`。手動清理步驟見 [Magpie 整合說明](docs/integration.md#magpie-agent-plugin-magpie-agent-workbee)。

### 步驟 2 — 用 `workbee connect` 接上主代理

```sh
workbee connect                        # 僅預覽偵測到的目標檔，不寫入
workbee connect --write --install-skill
workbee connect --wsl                  # 於 WSL2 內執行：印出 Windows 端 MCP/ACP 橋接 JSON
workbee connect --remove               # 移除已加入的設定項目
```

`workbee connect` 會偵測本機的 Claude Code、Codex CLI 與 Cursor 並印出對應的 MCP 設定與目標檔案（`~/.claude.json`、`~/.codex/config.toml`、`~/.cursor/mcp.json`），其餘主代理（Gemini CLI、OpenCode、Pi、VS Code）則印出手動設定片段。只有加上 `--write` 才會修改檔案（先建立 `.bak` 備份，且僅寫入 `workbee` 項目，其餘設定逐位元組不變）；`--install-skill` 會將 `workbee-swarm` 派遣指南安裝至偵測到的代理技能目錄。Windows + WSL2 環境下，`workbee connect --wsl [<DISTRO>]` 僅作純文字輸出，產生直接指向 WSL 絕對執行檔路徑的 `wsl.exe` MCP 與 ACP JSON（絕不透過 `bash -lc` 包裝）。

### 步驟 3 — 跑第一次 swarm

接上後主代理即可呼叫四個協調工具（`bee_spawn`、`bee_status`、`bee_cancel`、`bee_broker_info`）。三種立即可用的 60 秒單一通用 Worker 派工模式：

1. **平行測繪陌生程式碼庫**：一次派發三隻 `readOnly: true` 工蜂（「梳理入口點」、「盤點測試」、「分析建置與設定」），等待全數回報後由主代理整併。
2. **多模組平行修改**：為各模組各派一隻 `readOnly: false` 工蜂（`bee_spawn` 預設值），各自搭配互不重疊的 `scopePaths` 與獨立 worktree；檢視 diff 與 `presetRuns` 後由主代理合併。
3. **多視角 diff 審查**：針對同一份變更平行派發多隻 `readOnly: true` 工蜂，透過 `diagnostics` 分別從正確性、安全性與測試覆蓋率切入審查，再由主代理匯總結論。

在終端機直接執行 `workbee run --read-only "Summarize this repository"`（或省略 `--read-only` 跑讀寫模式）即可測試單一工蜂。

### 維運指令

| 指令 | 說明 |
| :--- | :--- |
| `workbee status` | 互動式 TUI 樹狀檢視（**broker → caller → work item → bee**），顯示主代理來源、pid、`workId`/`projectId`、模式、狀態、步數、token 與提示詞；支援 `--text`、`--mermaid`、`--html [PATH] [--open]` 與 `--json`（絕不主動啟動 broker）。 |
| `workbee ps [-a] [--json]` | 以表格列出執行中或歷史工蜂。 |
| `workbee run "<task>" [--read-only --keep-worktree --scope 'src/**' --work-id W-1]` | 從終端機執行單一工蜂，即時輸出步驟至 stderr 並印出結果（`-` 從 stdin 讀取任務）；Ctrl-C 取消。 |
| `workbee cancel <session>... [--cleanup]` | 取消執行中的工蜂工作階段。 |
| `workbee logs [-n 100] [-f]` | 檢視 broker 日誌 `<data_dir>/logs/broker.log`（依 `[broker] log_max_mb` 輪替）。 |
| `workbee broker status\|start\|stop\|restart [--force]` | 檢視或控制共用 daemon；有執行中工蜂時 `stop` 會拒絕除非加 `--force`；`restart` 套用新的 `config.toml`。 |
| `workbee config show\|path\|validate` | 顯示實際生效設定、環境變數覆寫與指紋；`validate` 會拒絕未知欄位。 |
| `workbee worktrees list\|diff <session>\|drop <session>` | 檢視或清理 `readOnly: false` 工蜂保留的 worktree（`diff` 含未追蹤新檔；執行中拒絕 `drop`）。 |
| `workbee transcripts list\|show <session> [--full]` | 讀取保留的工作階段對話紀錄。 |
| `workbee inspect <session> [--json]` | 逐步剖析單一工作階段的 token、快取命中、工具耗時與溢寫狀況（不啟動 broker）。 |
| `workbee usage [--days 7] [--json]` | 彙整 `telemetry.jsonl` 的每日與各模型用量（搭配 `[llm.pricing]` 計算費用估算）。 |
| `workbee bench [--model M] [--read-only] [--cases ...] [--json]` | 在隔離測試 repo 上實測模型在 Code Mode、探索、修改與合規邊界的表現。 |
| `workbee init [--preset local\|cloud\|custom] [--llm-protocol P] [--llm-api-key-file PATH] [--skip-smoke-test] [--json] [-y]` | 初始化設定（見步驟 1）：探測 Magpie／Ollama／LM Studio、冒煙測試 `execute_code` 並寫入 `config.toml`。 |
| `workbee connect [--write] [--remove] [--install-skill] [--wsl [<DISTRO>]]` | 連接主代理（見步驟 2）：預覽／寫入／移除 MCP 設定，或輸出 WSL2 橋接 JSON。 |
| `workbee doctor [--json] [--offline]` | 系統診斷（見步驟 1），涵蓋沙箱、Magpie 閘道與棄用設定警告。 |
| `workbee gc [--dry-run] [--json]` | 回收逾期 worktree、殘留 spill 與過期逐字稿，並保留執行中 broker 持有的工作階段。 |
| `workbee completions <bash\|zsh\|fish\|…>` | 輸出 shell 自動補全腳本。 |
| `workbee` / `workbee mcp` / `workbee --broker` | ACP v1 stdio 代理（預設）、Orchestrator MCP 伺服器與本機 broker daemon。 |

## 掛載 WorkBee

### T3 Code（ACP 代理）

T3 Code 透過 ACP v1 stdio 溝通。將自訂代理指向 `workbee`（若希望通用工作階段預設即可寫入，傳入 `--default-read-only=false`；若要鎖定僅唯讀，傳入 `--require-read-only`）：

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

代理會回報 `agentInfo { name: "workbee", version }`，一般 ACP 用戶端預設採預設失敗關閉的 `readOnly = true`（`[acp].default_read_only = true`），切換為 `readOnly = false` 時則預設啟用 `scope_to_cwd = true`、`keep_worktree = true` 與 `reuse_linked_worktree = true`，將寫入鎖定在 `scopePaths` 與 OS 沙箱之內，串流推送 `session/update` 進度並即時回應 `session/cancel`。所有 `[acp]` 啟動預設值（`default_read_only`、`require_read_only`、`scope_to_cwd`、`keep_worktree`、`reuse_linked_worktree`）皆可透過對應 CLI 旗標（`--default-read-only`／`--read-only`、`--require-read-only`、`--scope-to-cwd`、`--keep-worktree`、`--reuse-linked-worktree`）或環境變數覆寫；用戶端也可透過 `session/set_config_option` 切換 `readOnly`、`budget`（`quick`、`standard`、`deep`）與 `allowPublishPr`，或以單行 `<!-- workbee: {...} -->` 提示詞指令附加追蹤資訊與縮小 `scopePaths`。每次讀寫回合結束後，代理會附帶純文字交付報告（保留的 worktree、分支、commit 與變更檔清單）；`_meta.workbee` 支援 `readOnly`（以及棄用的 `profile`）、`scopePaths`、`model`、`projectId`、`workId`、`tags`、`skills`、`useWorktree`、`keepWorktree`、`branchName`、`maxSteps`、`maxContextTokens`、`timeoutSecs` 與 `allowPublishPr`，且所有上限皆向 `config.toml` 收斂並透過 `_meta.telemetry.clampedFields` 回報。

靜態與動態 ACP 註冊範例、Prompt Cache 機制細節、指令限縮規則與 ACP／MCP 選型建議請見 [整合指南](docs/integration.md)。

### Claude Code / OpenCode / Codex / Pi（Orchestrator MCP）

協調型主代理透過四個固定 MCP 工具（`bee_spawn`、`bee_status`、`bee_cancel`、`bee_broker_info`）調度蜂群。`bee_spawn` 的每個任務透過 `readOnly` 決定模式（預設 `false` 為讀寫工蜂；設 `true` 則在唯讀沙箱中探索並可執行 `diagnostics`）與 `allowPublishPr`（省略時預設 `false`，將分支留給主代理自行審核合併；僅當要由工蜂直接開 PR 時設為 `true`），而 `[permissions] allow_publish_pr = false` 可從全域關閉發布能力。透過 `bee_status` 搭配 `batchId` 收集批次結果時，預設回傳精簡摘要（包含 broker 實測的 `changedFiles`、`presetRuns`、`stopDetail` 與成對 `mergeConflicts` 空跑檢測），搭配 `outputSchema` 可強制最終輸出符合 JSON Schema（`structuredOutput`）。`workbee mcp` 設定範例：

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

MCP 介面刻意鎖定在這四個工具，不開放任何修改 `config.toml`、放寬沙箱或開啟對外網路的管道。

### 共用同一個 Broker

同一台主機在相同的執行時期目錄（預設 `/tmp/workbee-<uid>`，可用 `WORKBEE_RUNTIME_DIR` 覆寫）下，無論 ACP 或 MCP 用戶端都共用單一 daemon。透過 `broker.lock` 仲裁啟動，即使同時開啟 20 個用戶端也只會拉起 **1** 個 broker，且兩種協定可同時並存互不干擾。僅需在預熱或行程監管時才手動執行 `workbee --broker`。

### 獨立使用與外部工單系統對接

WorkBee 完全獨立運作，不依賴也不會讀寫任何外部工單資料庫。像 SmileWork 這類外部系統僅採**單向整合**：呼叫端透過 `bee_spawn`、`_meta.workbee` 或 `<!-- workbee: {...} -->` 傳入 `workId`、`projectId` 與 `tags`，WorkBee 原封不動連同 `completedCommit` 寫入 `<data_dir>/telemetry.jsonl`（`schemaVersion: 1`）、`bee_status` 與 `_meta.telemetry`，外部系統再唯讀讀取 `telemetry.jsonl`。詳見 [整合指南](docs/integration.md)。

## 設定說明

所有組態集中於 `config.toml`（`~/.config/workbee/config.toml` 或 `$WORKBEE_CONFIG`），解析採嚴格模式拒絕未知鍵名，防止拼寫錯誤被靜默忽略。環境變數仍可作單次行程覆寫，並可透過 `workbee config show` 檢視實際生效來源與指紋。

```toml
[llm]
base_url = "http://127.0.0.1:4000/v1"   # OpenAI 相容端點；未設定時會回報 runner_unavailable
model = "fast-coder"
api_key_env = "MY_LLM_KEY"              # 或 api_key_file = "~/.config/workbee/llm.key"
                                        # 或 api_key_command = ["security", "find-generic-password", "-s", "llm", "-w"]
max_retries = 2                         # 傳輸錯誤、408/409/429 與 5xx 自動重試並遵守 Retry-After
stream_idle_timeout_secs = 120
cache_control_mode = "auto"             # "auto" | "anthropic_ephemeral" | "off"

[llm.pricing]                           # 選配，每百萬 tokens 美金單價，供 workbee usage 估算成本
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
default_max_steps = 128                 # 所有工蜂共用的步數上限（0 或 "unlimited" 代表不限）
daily_token_budget = 5_000_000          # 選配：每日總 token 准入上限

[compaction]
min_prune_reclaim_tokens = 4096         # 低於此回收門檻時延後 Layer 1 剪枝以保護 KV cache（0 代表每輪皆剪枝）

[broker]
idle_timeout_secs = 300                 # 0 表示常駐不自動結束
log_level = "info"
log_max_mb = 5

[acp]
default_read_only = true                # 通用 ACP 用戶端預設採失敗關閉的唯讀模式
require_read_only = false               # 設為 true 則將整個 ACP 行程鎖定為僅限唯讀
carry_turns = 3                         # 後續回合重播的前幾輪上下文數量（0 代表各回合獨立）
```

- **單一 Daemon、單一組態**：所有用戶端共用同一個 broker，修改 `config.toml` 後請執行 `workbee broker restart` 套用新設定。
- `WORKBEE_LLM_BASE_URL` 與 `WORKBEE_LLM_MODEL` 可覆寫 `[llm]` 端點與模型；`WORKBEE_DATA_DIR` 覆寫 `storage.data_dir`（預設 `~/.workbee`）；`WORKBEE_RUNTIME_DIR` 覆寫 `broker.sock`／`broker.lock` 所在目錄。
- `WORKBEE_DEFAULT_READ_ONLY`、`WORKBEE_REQUIRE_READ_ONLY`、`WORKBEE_SCOPE_TO_CWD`、`WORKBEE_KEEP_WORKTREE` 與 `WORKBEE_REUSE_LINKED_WORKTREE` 可覆寫 `[acp]` 啟動預設（對應 `--default-read-only`、`--require-read-only`、`--scope-to-cwd`、`--keep-worktree`、`--reuse-linked-worktree`；舊旗標 `--default-profile`／`--max-profile` 仍維持相容並提示棄用）。
- `[budgets.quick]`、`[budgets.standard]` 與 `[budgets.deep]` 可覆寫內建預算比例（`1/3` 且步數下限 `8`、`2/3`、`1x`），並一律向 `[limits]` 收斂。
- `[mcp.servers.<name>]` 可將外部 stdio 或 streamable HTTP（`url`）MCP 工具以 `mcp.<name>.<tool>()` 掛入 Code Mode（`readOnly: true` 僅可見 `read_only` 與 `verification` 工具；Magpie 匯入的伺服器則透過 `[mcp.policy.<name>]` 授權讀寫模式存取），詳見 [下游 MCP 伺服器說明](docs/integration.md#downstream-mcp-servers-in-code-mode-mcpservers)。
- 專案根目錄的 `.workbee/RULES.md` 提供精簡且含雜湊版本的工蜂規範（上限 1,500 tokens）；預設不會自動將 `AGENTS.md` 或 `skills/` 全量載入共享前綴。
- 關於 Block 1b 共享前綴、`User #1` 穩定度排序、4-breakpoint `cache_control` 斷點、`[CONTEXT_HANDOFF]` 錨點、`min_prune_reclaim_tokens` 與 Anthropic token 正規化，請詳閱 [Prompt Cache 架構與上下文壓縮](docs/integration.md#prompt-cache-architecture--context-compaction)。

## Workspace 結構

- `crates/workbee-core`：核心型別、`read_only` 邊界與 `PolicyProfile` 相容層、設定／儲存／GC、`RULES.md` 與技能載入器、跨模式凍結前綴 `FrozenPrefix`、`User #1` `DynamicTaskPrompt`、Prefix Hash Guard、Loop Breaker 與 Telemetry／Transcript v1 Schema。
- `crates/workbee-sandbox`：macOS Seatbelt（`.sb`）與 Linux Landlock／`rlimit` 沙箱，含 `process_group(0)` 行程樹清理。
- `crates/workbee-codemode`：內嵌 `rquickjs`（QuickJS-NG）沙箱、pre-flight 檢查器、MCP（`rmcp`）橋接層與工具索引。
- `crates/workbee-broker`：本機 UDS broker、雙重信號量、記憶體壓力閘門、純記憶體唯讀快取、Git worktree／GC 管理、支援 rolling `cache_control` 斷點的 LLM 傳輸層與三層上下文壓縮引擎。
- `crates/workbee-acp`：穩定 ACP v1 代理實作、精簡 stdio shim、`subagent_update` 串流與選配 `unstable_protocol_v2` 路由掛鉤。
- `crates/workbee-mcp`：精簡 Orchestrator MCP 伺服器（`bee_spawn`、`bee_status`、`bee_cancel`、`bee_broker_info`）。
- `crates/workbee-cli`：單一執行檔入口（`workbee`、`workbee mcp`、`workbee --broker`、`workbee status`、`workbee run`、`workbee ps`、`workbee broker`、`workbee config`、`workbee init`、`workbee doctor`、`workbee gc`、`workbee bench`）。套件名稱為 `workbee` 以讓 `cargo-dist` 釋出名為 `workbee` 的執行檔，目錄保留 `-cli` 後綴。

### 在 Windows 上：使用 WSL2

Windows 原生執行檔尚未發佈（預設失敗關閉沙箱僅支援 macOS Seatbelt 與 Linux Landlock）。在 Windows 上請透過一鍵 PowerShell 安裝腳本（`install-wsl.ps1`，隨 `v0.3.1+` 釋出，或由 repo 內執行 `.\scripts\install-wsl.ps1`）將 WorkBee 安裝並運行於 **WSL2** 內：

```powershell
# 在 PowerShell 執行（若尚未安裝 WSL2，請先以系統管理員執行：wsl --install）
irm https://github.com/smile-minecraft/WorkBee/releases/latest/download/install-wsl.ps1 | iex
```

`install-wsl.ps1` 支援 `-Distro`、`-Version`、`-SkipDoctor` 與 `-NonInteractive`；會阻斷 WSL1（提示 `wsl --set-version <distro> 2`）、在不呼叫 `sudo` 的前提下驗證 `curl` 與 `git`、於 WSL2 內安裝 Linux 執行檔並跑完 `workbee --version` 與 `workbee doctor --offline`。

若主代理（Claude Code、Cursor、Codex、T3 Code）跑在 **Windows** 端而 WorkBee 跑在 **WSL2** 內，請於 WSL2 內執行 `workbee connect --wsl [<DISTRO>]` 產生直接指向 WSL 絕對二進位路徑的 `wsl.exe` 橋接 JSON（純輸出不改檔，且不用 `bash -lc` 避免汙染 stdio JSON-RPC）。若同時在 Windows 使用 Magpie，請開啟 Magpie 的 **「Share on local network」** 或於 `%USERPROFILE%\.wslconfig` 設定 `networkingMode=mirrored`。

WSL2 使用限制：

- 工蜂僅能透過 Linux 沙箱執行 preset，無法從 WSL2 內啟動 Windows `.exe` 執行檔。
- 請將資料目錄與程式碼儲存庫放在 WSL 原生檔案系統（如 `~/`），切勿放於 `/mnt/<drive>/` 以免跨 9P 橋接造成效能低落（`workbee doctor` 會主動提出警告）。
- 後續版本將規劃原生 Windows 支援；在此之前 WSL2 為 Windows 上的官方支援路徑。

## 開發測試

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build --release --bin workbee
```

`tests/swarm_stress.rs` 會對編譯出的 `workbee` 執行檔進行 CLI 冒煙測試、以 20 個併發用戶端驗證單一 broker 鎖定仲裁、驗證 `max_exec_concurrency` 上限與 ACP／MCP 共用 broker 穩定性，並確認 `cargo-dist` 單一執行檔打包契約。

## 授權條款

本專案採雙重授權，任選其一即可：

- [Apache License, Version 2.0](LICENSE-APACHE)
- [MIT license](LICENSE-MIT)
