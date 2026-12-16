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
- **預設失敗關閉的 OS 沙箱**：在 macOS 使用 Seatbelt（`.sb`）、在 Linux 使用 Landlock 與 `rlimit` 隔離，搭配 `process_group(0)` 行程樹清理、正規化路徑與 `scopePaths` 邊界檢查；單一通用工蜂以 `readOnly` 開關切換模式（`readOnly: true` 由 OS 沙箱把 repo 掛成唯讀、只留 `session_tmp_dir` 可寫、不建立 worktree、拒絕寫檔工具；`readOnly: false` 是完整的讀 → 改 → 自驗 → 發布閉環）。
- **內嵌 Code Mode 沙箱**：只對模型暴露兩個固定工具（`search_tools` 與 `execute_code`），底層由 `rquickjs`（QuickJS-NG）執行，具備執行前預檢、64 MiB 記憶體／60 秒逾時／最多 64 次宿主呼叫上限、輸出溢寫機制，以及跨模式共用的 **21 個**內建宿主工具（唯讀工蜂 **14 個**、可寫工蜂 **21 個**，`allowPublishPr` 關閉時為 **20 個**）。
- **自主發佈可寫工蜂成果**：可寫工蜂（`readOnly: false`）在獨立、重用的 linked Git worktree 或就地工作區中工作，可建立、編輯、套用修補、還原、移動與刪除檔案（`tools.writeFile`、`tools.editFile`、`tools.applyPatch`、`tools.gitRestore`、`tools.moveFile`、`tools.deleteFile`），檢視溢出的輸出（`tools.readSpill` 的範圍、尾端與字面／正規搜尋），執行無狀態的結構化診斷（`tools.diagnostics`），並以 `tools.publishPr` 提交、推送功能分支與開 Pull Request，全程受寫入範圍、受保護分支、機密路徑與 commit 訊息檢查約束。唯讀工蜂（`readOnly: true`）完全沒有寫入那一半：OS 沙箱把 repo 掛成唯讀、只留 `session_tmp_dir` 可寫、不建立 worktree，並拒絕 `publishPr`。
- **Prompt Cache 上下文治理**：所有模式共用同一份凍結前綴 —— Block 1b 固定渲染全部內建工具簽名（`runPreset` 為 `preset: string`），因此唯讀與可寫工蜂共用同一組 `prefix_hash` 與 `prompt_cache_key`（`[llm] prompt_cache_key_mode = "auto"`）；動態尾 `User #1` 依穩定度由高到低排列（`allowed_presets`、`read_only`、排序後的 `[EXPLICIT_SKILLS]` 置前，`[REPO_HEAD]`、`worktree`、`work_id`、`session_id` 置尾）；多輪滾動 `cache_control` 斷點（總數 ≤ 4、自動去重）與 Compaction 的 `[CONTEXT_HANDOFF]` 錨點讓長對話維持命中；Compaction 摘要請求保留凍結 tools schema（`tool_choice: "none"`，遇 4xx 自動回退為純文字），並以 `[compaction].min_prune_reclaim_tokens`（預設 `4096`）批次剪除；Anthropic 的 `LlmUsage.input` 統一正規化為總輸入 token，讓 `prompt_cache_read_ratio` 精準落在 `[0, 1]`。同時讓整個蜂群共用位元組完全一致的提示前綴（`.workbee/RULES.md` 上限 1,500 tokens），以 `blake3` Prefix Hash Guard 偵測快取漂移、用 Loop Breaker 攔截重複輸入，並在 broker 記憶體中快取唯讀呼叫。
- **主機保護與有界儲存**：將 I/O（`max_io_concurrency = 32`）與本機重執行（`max_exec_concurrency = 8`）併發池分開管控，記憶體吃緊時暫停核發執行許可（`min_free_ram_ratio = 0.20`），寫入前驗證 macOS `/Volumes/` 掛載點，並透過 `workbee gc` 回收過期資料。

## 架構總覽

### 1. 雙協定入口與共用 Broker 拓撲

不論是 ACP v1 stdio、Orchestrator MCP 還是終端機 CLI，所有客戶端都連線到由 `broker.lock` 仲裁啟動的單一本機 Unix Domain Socket 守護程序（`workbee --broker`），統一管控主機併發、記憶體壓力與共用唯讀快取。

```mermaid
flowchart TB
    subgraph Callers["主代理與操作者"]
        ACPClient["T3 Code / ACP 客戶端"]
        MCPClient["Claude Code / Codex / Cursor / OpenCode / Pi"]
        CLI["終端機操作者 (workbee run / status / ps)"]
    end

    subgraph Entrypoints["單一執行檔 (workbee)"]
        ACP["workbee (ACP v1 stdio)"]
        MCP["workbee mcp (4 個固定工具)"]
        CMD["CLI 子指令"]
    end

    subgraph Broker["共用本機 Broker (workbee --broker · UDS + broker.lock)"]
        Pools["雙併發信號量 (I/O <= 32 · Exec <= 8)"]
        RAM["記憶體壓力閘門 (min_free_ram_ratio = 0.20)"]
        Cache["純記憶體唯讀快取"]
        WT["Git Worktree 與 GC 管理"]
    end

    subgraph Runtime["工蜂與外部服務"]
        Bees["工蜂群 (唯讀 · 可寫)"]
        LLM["LLM 端點 (Magpie / Ollama / OpenAI / Anthropic / Gemini)"]
        Storage["有界資料目錄 (telemetry.jsonl · transcripts · spills · worktrees)"]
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

每隻工蜂皆載入位元組完全一致的固定提示前綴以提高 KV-Cache 命中率，並只向模型暴露 `search_tools` 與 `execute_code` 兩個工具。JavaScript 在內嵌的 QuickJS-NG（`rquickjs`）中執行，再透過受 `scopePaths` 與 OS 沙箱約束的宿主橋接層存取工作區。

```mermaid
flowchart LR
    Prefix["固定提示前綴 (.workbee/RULES.md <= 1,500 tokens + blake3 Hash Guard)"]
    Model["快模型迴圈 (search_tools + execute_code)"]
    Breaker["Loop Breaker (重複錯誤熔斷)"]
    JS["rquickjs Code Mode (預檢 · 64 MiB · 60s · 64 次宿主呼叫 · 輸出溢寫)"]
    Bridge["宿主工具橋接 (21 個工具: readFiles · gitShow · gitRestore · editFile · diagnostics · runPreset · publishPr · ...)"]
    Sandbox["預設失敗關閉 OS 沙箱 (macOS Seatbelt .sb / Linux Landlock + rlimit · process_group(0) · scopePaths)"]

    Prefix --> Model
    Model --> JS
    Model -. "重複失敗" .-> Breaker
    JS --> Bridge
    Bridge --> Sandbox
    Sandbox -- "有界輸出 / 溢寫參照" --> JS
    JS -- "單步結果" --> Model
```

### 3. 平行蜂群與自主工蜂生命週期

主代理透過 `bee_spawn`（或 ACP 工作階段）把互不重疊的 `scopePaths` 派發給多隻工蜂，可寫工蜂（`readOnly: false`）在獨立 Git worktree 內改碼並執行沙箱驗證預設指令，最後由主代理透過 `bee_status(batchId)` 回收精簡摘要與兩兩 `git merge-tree` 衝突預演後審查合併。

```mermaid
sequenceDiagram
    participant Orchestrator as 主代理
    participant Broker as WorkBee Broker
    participant ReadOnly as 唯讀工蜂
    participant Worker as 可寫工蜂
    participant GitHub as 遠端 Git / PR

    Orchestrator->>Broker: bee_spawn (平行批次 + 互不重疊 scopePaths)
    Broker->>ReadOnly: 核發 I/O 許可 (唯讀)
    Broker->>Worker: 配置獨立 Git worktree + 執行許可
    ReadOnly-->>Broker: 精簡探索結果 / 審查結論
    Worker->>Worker: 依 scopePaths 改檔 + OS 沙箱內 runPreset
    opt 開啟 allowPublishPr
        Worker->>GitHub: tools.publishPr (範圍、保護分支與機密路徑檢查 -> push + 開 PR)
    end
    Worker-->>Broker: changedFiles, presetRuns, worktree 與分支
    Orchestrator->>Broker: bee_status (batchId)
    Broker-->>Orchestrator: 精簡摘要 + 兩兩 mergeConflicts 乾跑結果
    Orchestrator->>GitHub: 獨立審查並合併 PR
```

## 工蜂模式與安全邊界

同一隻通用工蜂可跑兩種模式 —— 同一個執行檔、同一組 21 個內建宿主工具，以及統一的 `[presets].allow` 指令允許清單；`readOnly` 與 `budget`（`quick` | `standard` | `deep`）、`allowPublishPr`（布林）與 `scopePaths` 互為正交參數。

| 模式 | 檔案系統權限 | 內建工具 | 指令執行 | Git Worktree | `tools.publishPr` | 網路對外連線 | 適用情境 |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| `readOnly: true`（ACP 以 `--default-read-only`／`--require-read-only` 失敗關閉） | 唯讀（OS 沙箱把 repo 掛成唯讀，只有 `session_tmp_dir` 可寫） | **14**（讀取、搜尋、符號、唯讀 git 與 `gitShow`、`runPreset`、`diagnostics`） | `[presets].allow` 內不需寫入的指令 | 不建立 | 停用 | 預設封鎖 | 專案盤點、符號搜尋、影響分析、多角度 diff 審查 |
| `readOnly: false`（MCP 預設） | 讀寫（寫入嚴格限定在 `scopePaths` 內） | **21**（唯讀工具＋受限寫入、`gitRestore`、`publishPr`；`allowPublishPr` 關閉時為 **20**） | `[presets].allow` 的建置／測試 preset | 隔離、重用 linked 或就地 | 選用（受 `[permissions]` 與 `allowPublishPr` 控管） | 沙箱內預設封鎖；僅 `publishPr` 由 broker 代理 | 平行功能實作、重構、錯誤修正 |

**21 個內建宿主工具**：全部工具簽名都會渲染進所有模式共用的凍結提示前綴，因此切換允許清單或模式都不會移動快取前綴（完整語意請參閱 [Code Mode Host Tools](docs/integration.md#code-mode-host-tools)）：

- **所有工蜂（`readOnly: true` 與 `false` —— 14）**：`readFile`、`readFiles`、`searchText`、`getOutline`、`findSymbols`、`listFiles`、`readSkill`、`readSpill`（行範圍、`tailLines` 與字面／正規表示式的 `query` 搜尋附上下文）、`gitStatus`、`gitDiff`、`gitLog`、`gitShow`（唯讀的歷史 commit diff 或 `rev` 當時的檔案版本）、`runPreset`（統一的 `[presets].allow` 允許清單）與 `diagnostics`（`cargo`、`tsc`、`ruff`、`mypy`、`go`、`eslint`、`biome`、`gradle`、`mvn`、`swift` 的無狀態結構化檢查，於 OS 沙箱內受 `PresetAllowlist` 管制）。
- **僅可寫工蜂（`readOnly: false`，+7）**：`gitRestore`（在 `scopePaths` 內安全的單檔還原：唯讀取 blob + 原子寫入）、`applyPatch`、`editFile`、`writeFile`、`deleteFile`、`moveFile`，以及在 `allowPublishPr` 解析為 `true` 時的 `publishPr`。

**舊角色名稱仍可沿用，但每個都會輸出棄用警告**：`scout` 與 `verifier` 對應 `readOnly: true`，`editor` 對應 `readOnly: false`。涵蓋 MCP `bee_spawn.profile`、ACP 的 `profile` 設定選項與 `--default-profile`／`--max-profile` 旗標、`[acp] default_profile`／`max_profile`、`[limits].scout_max_steps`、`[llm.profiles.*]`，以及舊的 `[presets].scout`／`editor`／`verifier` 清單。

## 快速開始

### 讓你的 AI 代理幫你安裝 WorkBee

如果你正在使用 **Claude Code**、**Codex CLI**、**Cursor**、**OpenCode**、**Antigravity** 或 **T3 Code**，直接複製貼上以下提示詞，就能讓代理自動偵測作業系統、安裝 WorkBee、優先接上 Magpie 或現有 LLM 設定、執行 `doctor` 驗證並完成連線：

````text
Install and configure WorkBee on this machine by following https://raw.githubusercontent.com/smile-minecraft/WorkBee/main/docs/agent-install.md:
1. Detect my OS (macOS, Linux, or Windows via WSL2; block WSL1 and tell me to upgrade) and install `workbee` (Homebrew on macOS, shell installer on Linux, or `install-wsl.ps1` on Windows).
2. Check for Magpie first (`magpie status` / `127.0.0.1:3425`): if present, install `magpie-agent-workbee` (`magpie plugin add npm:magpie-agent-workbee`, or `./integrations/magpie-agent-workbee` from a local checkout) and wire WorkBee to a Magpie model or `group/*` route; otherwise run `workbee init -y --json` for Ollama/LM Studio or ask me for my endpoint and env-var/file key reference (never paste plaintext API keys or run `sudo` silently).
3. Verify with `workbee doctor --json`, ask before editing my main-agent config via `workbee connect --write --install-skill` (or print `workbee connect --wsl` JSON on Windows), and run a quick `workbee run --read-only --json "Summarize this repository in 3 bullets"` smoke check.
````

完整代理規格與安全紅線請參閱 [docs/agent-install.md](docs/agent-install.md)。

### 安裝方式

WorkBee 於 [GitHub Releases](https://github.com/smile-minecraft/WorkBee/releases/latest) 發布 macOS（`aarch64-apple-darwin`、`x86_64-apple-darwin`）與 Linux（`x86_64-unknown-linux-gnu`、`aarch64-unknown-linux-gnu`、`x86_64-unknown-linux-musl`、`aarch64-unknown-linux-musl`）預編譯檔，以及 `workbee-installer.sh`、`workbee.rb`、`install-wsl.ps1`（`v0.3.1` 起隨版附上）與 `sha256.sum`。Homebrew tap [`smile-minecraft/homebrew-tap`](https://github.com/smile-minecraft/homebrew-tap) 已上線並於 macOS arm64 實機驗證通過；CI（`ubuntu-latest` 的 `installer-smoke`）亦會自動實測 Linux tarball 與安裝腳本（`--version`、`doctor --offline --json` 與無設定檔 ACP `initialize` 握手），並執行 `windows-check`（含 `install-wsl.ps1` 模擬測試）與 `magpie-plugin-test`。

| 安裝途徑 | 指令 | 適用情境 |
| :--- | :--- | :--- |
| Homebrew（macOS / Linuxbrew） | `brew install smile-minecraft/tap/workbee` | 日常安裝與 `brew upgrade workbee` |
| Shell 安裝腳本（macOS / Linux） | `curl --proto '=https' --tlsv1.2 -LsSf https://github.com/smile-minecraft/WorkBee/releases/latest/download/workbee-installer.sh \| sh` | 未安裝 Homebrew 的乾淨 Linux 或 macOS 主機；安裝至 `$CARGO_HOME/bin`（`~/.cargo/bin`），重跑即可升級 |
| Windows 10/11（WSL2） | `irm https://github.com/smile-minecraft/WorkBee/releases/latest/download/install-wsl.ps1 \| iex` | PowerShell 一鍵安裝至 WSL2（`v0.3.1+` 隨版發布，或於 repo checkout 執行 `.\scripts\install-wsl.ps1`） |
| Cargo binstall（`v0.3.1+`） | `cargo binstall workbee` | 透過 `cargo-binstall` 下載 GitHub Release 預編譯 `.tar.gz` |
| 從原始碼編譯 | `cargo install --path crates/workbee-cli` | 本機從原始碼建置（需要 Rust `>= 1.95`） |

> 發布產物由 `.github/workflows/release.yml` 產生，該 workflow 是由 `cargo-dist`（`0.34.0`）依 `dist-workspace.toml` 自動生成，CI 會透過 `dist generate --mode=ci --check` 檢查設定是否同步。為維持單一 `workbee` 執行檔發布契約，`install-updater` 刻意保持關閉；升級請使用 `brew upgrade workbee` 或重新執行 `workbee-installer.sh`。

### 步驟 1 — 用 `workbee init`（或 Magpie）設定

```sh
workbee init                      # 終端機：自動偵測 Magpie、Ollama、LM Studio 後詢問
workbee init --preset local       # 本機 Ollama/LM Studio 模型，免費免金鑰
workbee init --preset per-role \
  --llm-scout-model 便宜模型 --llm-editor-model 中階模型 --llm-verifier-model 嚴謹模型
workbee doctor --json
```

`workbee init` 會寫入 `~/.config/workbee/config.toml`（或 `WORKBEE_CONFIG` 指定的路徑），並準備資料目錄（預設 `~/.workbee`，也可透過 `WORKBEE_DATA_DIR` 或 `--data-dir` 指定；在 macOS 上，任何 `/Volumes/...` 路徑都會先驗證是否為真實掛載點，硬碟未掛載時直接失敗，不會誤寫進系統碟）。它會**優先偵測本機 Magpie 閘道**（`127.0.0.1:3425/v1` 或 `WORKBEE_MAGPIE_URL`），再偵測 Ollama（`127.0.0.1:11434`）與 LM Studio（`127.0.0.1:1234`），將 Magpie 清單區分為模型與 `group/*` 路由組，並回報哪些常見 API 金鑰環境變數已設定——只看名稱：金鑰值永遠不會被讀出、印出或寫入；`[llm]` 只記錄金鑰來源（`api_key_env`、`0600` 的 `api_key_file` 或 `api_key_command`）。預設組合：`local`、`cloud`（使用 `--llm-*` 旗標指定單一端點）、`per-role`（寫入 `[llm.profiles.scout|editor|verifier]`——便宜的 scout、中階的 editor、嚴謹的 verifier），以及 `custom`。非互動模式（`-y`）同時支援 `--llm-protocol <openai_chat|openai_responses|anthropic_messages|google_gemini>`、`--llm-api-key-file <PATH>`、`--llm-scout-model`、`--llm-editor-model`、`--llm-verifier-model` 與 `--json`（依然沒有明文金鑰旗標）。寫入前，init 會對選定端點跑冒煙測試：一隻最小工蜂必須成功完成一次真實的 `execute_code`（QuickJS `tools.*`）呼叫（`--skip-smoke-test` 可略過實測）。在終端機且省略 `--llm-*` 旗標時會互動詢問端點（偵測到 Magpie 時會優先推薦 `magpie plugin add npm:magpie-agent-workbee`）；在非終端機未帶 `-y` 則以明確錯誤結束。接著 `workbee doctor` 會驗證平台（阻擋 WSL1）、沙箱後端、`git`、`rg`、執行檔、`config.toml`、`data_dir`、LLM 端點（含診斷離線的 Magpie 閘道；`--offline` 改列警告）與正在執行的 broker。

### Magpie Agent 插件（`magpie-agent-workbee`）

如果你使用 [Magpie](https://usemagpie.ai)，WorkBee 內建零外部依賴的描述檔插件於 [`integrations/magpie-agent-workbee/`](integrations/magpie-agent-workbee/README.md)：

```sh
magpie plugin add npm:magpie-agent-workbee          # 從 npm 安裝
magpie plugin add ./integrations/magpie-agent-workbee # 從本機 repo checkout 安裝
magpie workbee group/default                        # 或在 Magpie Agent 頁選擇模型／路由組
magpie workbee disconnect                           # 逐位元組還原 config.toml
```

- **就地寫入 TOML 與遮蔽 `api_key`**：Magpie 0.4.0 直接把 `llm.base_url`、`llm.protocol`（`openai_chat`）、`llm.model` 與閘道 `llm.api_key` 寫入 `~/.config/workbee/config.toml`（不再需要 bridge 行程、`selection.json`、`state.json` 或 `magpie.key`），斷開時會逐位元組還原原本內容。WorkBee 會在 `Debug`、`config show`、`doctor` 與日誌一律遮蔽 `api_key`（環境變數 `WORKBEE_LLM_API_KEY` 仍優先於檔案）；請維持 `config.toml` 為 `0600` 權限。
- **Magpie Library 同步（`~/.config/workbee/managed/`）**：Magpie 會把勾選的資源同步到 `managed/AGENTS.md`（去除標記註解後接在凍結系統提示詞尾端）、`managed/skills/`（透過符號連結優先排進 `[rules] skill_dirs`）與 `managed/mcp.json`（支援 stdio 與 streamable HTTP 伺服器）。含連字號等字元的伺服器名稱會自動正規化（例如 `mc-asset` → `mc_asset`），且預設**只開放給唯讀模式（`readOnly: true`）**；要讓可寫工蜂（`readOnly: false`）使用，須在 `config.toml` 加上 `[mcp.policy.<name>]`（例如 `editor_allow_all = true` 或 `editor_allow = ["tool_name"]`；鍵名沿用舊的 `editor` 前綴以維持向後相容）。
- **工作階段標頭與重啟 broker**：WorkBee 發送的 HTTP 請求會帶上 `User-Agent: workbee/<版本>`，每筆工蜂對話請求（含重試與壓縮摘要）皆附帶 `X-Magpie-Session: <sessionId>`。在 Magpie 切換模型後，請等手邊工蜂跑完再執行 `workbee broker restart` 套用新設定。
- **從 0.3.x 升級**：請先在 **0.3.x 尚未移除前**執行 `magpie workbee disconnect`（由舊版 bridge 還原 `[llm]` 並刪除 `magpie.key`），確認 `workbee config validate` 通過後再安裝 0.4.0 並重新連線。若已先行升級，手動清理步驟見[整合指南的 Magpie 章節](docs/integration.md#magpie-agent-plugin-magpie-agent-workbee)。

### 步驟 2 — 用 `workbee connect` 接上主代理

```sh
workbee connect                        # 預覽：只印出目標，不寫任何檔案
workbee connect --write --install-skill
workbee connect --wsl                  # 於 WSL2 內執行：印出 Windows 側 MCP／ACP 橋接 JSON
workbee connect --remove               # 撤銷已加入的條目
```

`workbee connect` 會偵測本機的 Claude Code、Codex CLI 與 Cursor，並印出每個主代理需要加入的 MCP 設定與目標檔案（`~/.claude.json`、`~/.codex/config.toml`、`~/.cursor/mcp.json`）；其他主代理（Gemini CLI、OpenCode、Pi、VS Code）會印出手動設定說明。只有 `--write` 才會動檔案：寫入前先備份原檔，且只新增 `workbee` 條目，其他設定位元組不變。`--install-skill` 還會把 `workbee-swarm` 派工指引安裝到主代理的 skill 目錄——何時派工蜂、何時自己做，以及如何用 `bee_status` 收斂。在 Windows WSL2 環境下，`workbee connect --wsl [<DISTRO>]` 會直接輸出以 `wsl.exe` 呼叫 WSL 內絕對路徑執行檔的 Windows 側 MCP 與 ACP 橋接 JSON（不經 `bash -lc`，只印出不寫檔）。

### 步驟 3 — 跑第一次 swarm

你的主代理現在能看到四個 orchestrator 工具（`bee_spawn`、`bee_status`、`bee_cancel`、`bee_broker_info`）。三個 60 秒可重現的模式：

1. **繪製陌生專案地圖**——一次平行派出三隻唯讀工蜂（`readOnly: true`）（「畫出程式入口」「畫出測試版圖」「畫出建置與設定」），scopePaths 互不重疊，再等全部回來拼成一張地圖。
2. **分頭修不同模組**——每個模組一隻可寫工蜂（`readOnly: false`），各自限定檔案範圍與分支；逐支審查 diff、重跑驗證，再合併。
3. **多角度審查同一份 diff**——同一份 diff 讓多隻唯讀工蜂（`readOnly: true`）以不同角度（正確性、安全性、測試）平行審查，最後由你綜合出結論。

在終端機也能用 `workbee run "總結這個專案的結構"` 跑單隻工蜂。

### 維運指令

| 指令 | 說明 |
| :--- | :--- |
| `workbee status` | 互動式 TUI 樹狀圖：**broker → 召喚者 → 工作項目 → bee**。每隻 bee 是哪個 orchestrator 叫出來的（ACP/MCP 握手時的 client 名稱、pid 與啟動它的上層程序）、在哪個 `workId`/`projectId` 上工作，以及 profile、狀態、步數、tokens 與 prompt。`c` 取消選取的 bee、`m` 開啟 Mermaid 頁面、`a` 切換是否顯示已結束的 bee。`--text`、`--mermaid`、`--html [PATH] [--open]` 與 `--json` 可在非終端機環境輸出同一棵樹；HTML 頁面從 jsDelivr CDN 載入 Mermaid，離線時只會顯示圖表原始碼與表格。不會啟動 broker。 |
| `workbee ps [-a] [--json]` | 以表格列出相同的 bee。 |
| `workbee run "<task>" [--read-only --keep-worktree --scope 'src/**' --work-id W-1]` | 從終端機直接執行一隻 bee，將步驟串流到 stderr 並印出結果（`-` 代表從 stdin 讀取任務），Ctrl-C 可取消。 |
| `workbee cancel <session>... [--cleanup]` | 取消執行中的 bee。 |
| `workbee logs [-n 100] [-f]` | 印出常駐程式日誌 `<data_dir>/logs/broker.log`（依 `[broker] log_max_mb` 輪替）。 |
| `workbee broker status\|start\|stop\|restart [--force]` | 檢視或控制共用的常駐程式。`stop` 在 bee 執行中時會拒絕，除非加上 `--force` 取消它們；`restart` 會套用 `config.toml` 的變更。 |
| `workbee config show\|path\|validate` | 印出實際生效的設定、來源、環境變數覆寫與指紋；驗證時會拒絕未知欄位。 |
| `workbee worktrees list\|diff <session>\|drop <session>` | 檢視並移除 可寫工蜂（`readOnly: false`）保留的 worktree（`diff` 包含未提交與新建的檔案；bee 執行中時 `drop` 會拒絕）。 |
| `workbee transcripts list\|show <session> [--full]` | 閱讀已保存的 session 對話紀錄。 |
| `workbee inspect <session> [--json]` | 逐步剖析單一 session 的 tokens、快取命中、工具延遲與溢寫紀錄。不會啟動 broker。 |
| `workbee usage [--days 7] [--json]` | 從 `telemetry.jsonl` 統計每日、每個模型的 tokens，設定 `[llm.pricing]` 時附上費用估算。 |
| `workbee init [--preset local\|cloud\|per-role\|custom] [--llm-protocol P] [--llm-api-key-file PATH] [--llm-scout-model M --llm-editor-model M --llm-verifier-model M] [--skip-smoke-test] [--json] [-y]` | 設定（見上方步驟 1）：優先偵測 Magpie、Ollama 與 LM Studio，實測一次 `execute_code` 後寫入 `config.toml`。 |
| `workbee connect [--write] [--remove] [--install-skill] [--wsl [<DISTRO>]]` | 接入（見上方步驟 2）：預覽／寫入／撤銷 Claude Code、Codex CLI、Cursor 裡的 `workbee` MCP 條目，或印出 Windows WSL2 橋接 JSON。 |
| `workbee doctor [--json] [--offline]` | 診斷（見上方步驟 1），含 Magpie 閘道檢查。 |
| `workbee gc [--dry-run] [--json]` | 回收過期 worktree、殘留溢寫檔與逾期對話紀錄。執行中 broker 仍持有的 session 不會被動到。 |
| `workbee completions <bash\|zsh\|fish\|…>` | 印出 shell 自動補全腳本。 |
| `workbee` / `workbee mcp` / `workbee --broker` | 透過 stdio 提供 ACP v1（預設）、Orchestrator MCP 伺服器，以及 broker 常駐程式（通常隨需自動啟動）。 |

## 掛載 WorkBee

### T3 Code（ACP 代理）

T3 Code 透過 stdio 以 ACP v1 溝通。在自訂代理設定中指向不帶任何參數的 `workbee`：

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

代理端會回報 `agentInfo { name: "workbee", version }`，每個工作階段預設為讀寫模式（`readOnly: false`，預設 `scope_to_cwd = true`、`keep_worktree = true`、`reuse_linked_worktree = true`），寫入受 `scopePaths`（預設為 `cwd`）與 OS 沙箱限制，逐步透過 `session/update` 串流進度，並即時回應 `session/cancel`（若要註冊嚴格唯讀的代理，請傳入 `--require-read-only`）。通用 ACP 用戶端的啟動預設值寫在 `config.toml` 的 `[acp]` 區段（`default_read_only`、`require_read_only`、`scope_to_cwd`、`keep_worktree`、`reuse_linked_worktree`），也可以用 `--default-read-only`、`--require-read-only`、`--scope-to-cwd`、`--keep-worktree`、`--reuse-linked-worktree`（或環境變數 `WORKBEE_DEFAULT_READ_ONLY`、`WORKBEE_REQUIRE_READ_ONLY`、`WORKBEE_SCOPE_TO_CWD`、`WORKBEE_KEEP_WORKTREE`、`WORKBEE_REUSE_LINKED_WORKTREE`）針對單一註冊覆蓋，藉此註冊多個角色分身、透過 `session/set_config_option` 切換 `readOnly` 與 `budget`（`quick`、`standard`、`deep`），或在提示詞中獨立一行放上不具提權能力的 `<!-- workbee: {...} -->` 標記傳遞追蹤資訊與縮窄寫入範圍（即使編排器在前面加了自己的指示也有效）。每次 `editor` 回合結束時，代理也會用純文字回報改動放在哪裡：保留的 worktree、分支、commit 與異動檔案；工蜂也可以呼叫 `tools.publishPr` 明確 commit、推送分支並開 PR。`_meta.workbee` 支援 `readOnly`、`scopePaths`、`model`、`projectId`、`workId`、`tags`、`skills`、`useWorktree`、`keepWorktree`、`branchName`、`maxSteps`、`maxContextTokens` 與 `timeoutSecs`；所有上限都會依 `config.toml` 夾限，被縮減的欄位會回報在 `_meta.telemetry.clampedFields` 中。

完整的多分身註冊範例（`workbee-scout` / `workbee-verifier` / `workbee-editor`）、單一動態註冊、前導標記縮窄規則與 ACP／`bee_spawn` MCP 選用時機，請參閱英文[整合指南](docs/integration.md)。

### Claude Code / OpenCode / Codex / Pi（Orchestrator MCP）

主代理透過四個 MCP 工具（`bee_spawn`、`bee_status`、`bee_cancel`、`bee_broker_info`）調度蜂群。每個 `bee_spawn` 任務以 `allowPublishPr` 決定工蜂能否自行發 PR：省略時預設 `false`，MCP 的讀寫工蜂（`readOnly: false`）只留下乾淨的 worktree 與分支，由主代理自行 commit、push 並開 PR（需要工蜂自行發 PR 時才設 `true`）；`config.toml` 的 `[permissions] allow_publish_pr = false` 則是所有傳輸的硬上限，ACP 工作階段預設可發 PR，可用 `_meta.workbee.allowPublishPr`、session config option 或 prompt directive 收窄為關閉。收斂整批工蜂成果時，以 `batchId` 查詢 `bee_status`：預設回傳每隻一行的 compact 摘要（由 broker 計算的 `changedFiles`、`presetRuns`、停止原因與 pairwise `mergeConflicts` 乾跑結果），`sessionIds` 查詢則維持 full 詳細程度；任務可帶選用的 `outputSchema`，讓工蜂的最終回答成為經驗證的 JSON（`structuredOutput`）。請掛載 `workbee mcp`：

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

MCP 介面刻意鎖定在這四個工具，不暴露任何能修改 `config.toml`、放寬沙箱或開啟網路的工具。

### 共用同一個 Broker

同一組執行期目錄（預設 `/tmp/workbee-<uid>`，或由 `WORKBEE_RUNTIME_DIR` 指定）底下的所有用戶端——無論是 ACP 或 MCP、有多少個程序——都會連往同一個常駐程式。啟動流程由 `broker.lock` 仲裁，即使 20 個用戶端同時啟動也只會產生**一個** broker，兩個協定入口可以同時操作而互不干擾。

只有在想提前預熱常駐程式，或交由程序管理器監控時，才需要手動執行 `workbee --broker`。

### 獨立使用與外部工單系統對接

WorkBee 本身零外部依賴，不會讀寫任何外部工單系統的資料庫。如 SmileWork 等工單系統採單向對接：呼叫端透過 `bee_spawn`、`_meta.workbee` 或 `<!-- workbee: {...} -->` 傳入 `workId`、`projectId` 與 `tags`，WorkBee 原樣寫入 `<data_dir>/telemetry.jsonl`（`schemaVersion: 1`）、`bee_status` 與 `_meta.telemetry`（並於 worktree 有新提交時記錄 `completedCommit`），外部系統再唯讀匯入 `telemetry.jsonl`。詳細欄位與規則請見[整合指南](docs/integration.md)。

## 設定說明

所有設定都在 `config.toml`（`~/.config/workbee/config.toml`，或 `WORKBEE_CONFIG`）。未知欄位會被拒絕，打錯字會直接報錯，而不是被默默忽略。環境變數仍可作為單一程序的覆寫，`workbee config show` 會列出目前生效的覆寫。

```toml
[llm]
base_url = "http://127.0.0.1:4000/v1"   # OpenAI-compatible; without it bees report runner_unavailable
model = "fast-coder"
api_key_env = "MY_LLM_KEY"              # or api_key_file = "~/.config/workbee/llm.key"
                                        # or api_key_command = ["security", "find-generic-password", "-s", "llm", "-w"]
max_retries = 2                         # transport errors, 408/409/429 and 5xx, honouring Retry-After
stream_idle_timeout_secs = 120

[llm.profiles.editor]                   # 舊版角色路由（scout / verifier / editor），仍會解析並輸出棄用警告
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
allow = ["rg", "git status", "git diff", "git log", "cargo test", "cargo clippy", "bun test"]  # 所有工蜂共用同一份允許清單

[acp]
carry_turns = 3                         # earlier ACP turns replayed into a follow-up (0 = independent turns)
default_read_only = false               # 用戶端未指定 `readOnly` 也未帶 `_meta.workbee` 時的預設模式
require_read_only = false               # 把此行程的每個 session 固定為 `readOnly: true`，拒絕讀寫請求
```

- **一個常駐程式，一份設定。** 所有用戶端共用同一個 broker，而 broker 使用它啟動時載入的設定，並回報該設定的指紋。用戶端發現自己的設定不同時會記錄警告，`workbee status`、`workbee broker status` 與 `workbee doctor` 也會顯示。修改 `config.toml` 後請執行 `workbee broker restart`。
- `WORKBEE_LLM_BASE_URL` 與 `WORKBEE_LLM_MODEL` 覆寫 `[llm] base_url`／`model`；`WORKBEE_DATA_DIR` 覆寫 `storage.data_dir`（皆未設定時回退至 `~/.workbee`）；`WORKBEE_RUNTIME_DIR` 覆寫 `broker.sock` 與 `broker.lock` 所在的 `/tmp/workbee-<uid>`。
- `WORKBEE_DEFAULT_READ_ONLY`、`WORKBEE_REQUIRE_READ_ONLY`、`WORKBEE_SCOPE_TO_CWD`、`WORKBEE_KEEP_WORKTREE` 與 `WORKBEE_REUSE_LINKED_WORKTREE` 會覆蓋 `config.toml` 中 `[acp]` 的 ACP 啟動預設值（對應 `--default-read-only`、`--require-read-only`、`--scope-to-cwd`、`--keep-worktree`、`--reuse-linked-worktree`）。
- `config.toml` 的 `[budgets.quick]`、`[budgets.standard]` 與 `[budgets.deep]` 可覆寫內建預算比例（`1/3` 且步數下限為 8、`2/3`、`1x`），且一律夾限在 `[limits]` 內。
- `config.toml` 的 `[mcp.servers.<name>]` 讓工蜂能在 Code Mode 中以 `mcp.<name>.<tool>()` 呼叫該 stdio 或 streamable HTTP（`url`）MCP 伺服器的工具，並依 `readOnly` 模式過濾（從 Magpie `managed/mcp.json` 匯入的伺服器則透過 `[mcp.policy.<name>]` 控制可寫工蜂的權限）。只有本機管理者能宣告或放行伺服器，詳見[下游 MCP 伺服器](docs/integration.md#downstream-mcp-servers-in-code-mode-mcpservers)。
- 專案根目錄下的 `.workbee/RULES.md` 可放精簡的專案規則，並依內容雜湊納入共用前綴（上限 1,500 tokens）。預設不會自動把 `AGENTS.md` 或 `skills/` 目錄載入共用前綴。

## Workspace 結構

- `crates/workbee-core`：核心型別、`PolicyProfile`、設定／儲存／GC、`RULES.md` 與 skill 載入器、凍結提示前綴、Prefix Hash Guard、Loop Breaker，以及 Telemetry/Transcript v1 schema。
- `crates/workbee-sandbox`：macOS Seatbelt（`.sb`）與 Linux Landlock/`rlimit` 沙箱，搭配 `process_group(0)` 行程樹清理。
- `crates/workbee-codemode`：內嵌 `rquickjs`（QuickJS-NG）沙箱、執行前預檢、MCP（`rmcp`）橋接與工具索引。
- `crates/workbee-broker`：本機 Unix Domain Socket broker、雙層 semaphore、記憶體壓力閘門、純記憶體讀取快取與 Git worktree／GC 管理器。
- `crates/workbee-acp`：穩定的 ACP v1 代理實作、薄型 stdio shim、`subagent_update` 串流，以及可選的 `unstable_protocol_v2` 路由掛鉤。
- `crates/workbee-mcp`：輕量 Orchestrator MCP 伺服器（`bee_spawn`、`bee_status`、`bee_cancel`、`bee_broker_info`）。
- `crates/workbee-cli`：單一執行檔入口（`workbee`、`workbee mcp`、`workbee --broker`、`workbee status`、`workbee run`、`workbee ps`、`workbee broker`、`workbee config`、`workbee init`、`workbee doctor`、`workbee gc`）。套件名稱為 `workbee`，讓 `cargo-dist` 能打包出名為 `workbee` 的執行檔，目錄則保留 `-cli` 後綴。

### 在 Windows 上：使用 WSL2

原生 Windows 執行檔**尚未推出**：fail-closed 沙箱只有 macOS Seatbelt 與 Linux Landlock。在 Windows 上，請透過 PowerShell 一鍵腳本在 **WSL2 內**安裝與執行 WorkBee（`install-wsl.ps1` 自 `v0.3.1` 起隨 Release 附上，或於 repo checkout 執行 `.\scripts\install-wsl.ps1`）：

```powershell
# 在 PowerShell 執行（若尚未安裝 WSL2，請先以系統管理員執行：wsl --install）
irm https://github.com/smile-minecraft/WorkBee/releases/latest/download/install-wsl.ps1 | iex
```

`install-wsl.ps1` 支援 `-Distro`、`-Version`、`-SkipDoctor` 與 `-NonInteractive`；它會阻擋 WSL1 發行版（提示 `wsl --set-version <distro> 2`）、在不呼叫 `sudo` 的前提下檢查 `curl` 與 `git`、於 WSL2 內安裝 Linux 執行檔，並驗證 `workbee --version` 與 `workbee doctor --offline`。

若要把 **Windows 側主代理**（Claude Code、Cursor、Codex、T3 Code）接進 WSL2 內的 WorkBee，請在 WSL2 內執行 `workbee connect --wsl [<DISTRO>]`。它會印出直接指向 WSL 內絕對執行檔路徑的 `wsl.exe` MCP 與 ACP 橋接 JSON（絕不經過 `bash -lc`，以免 `.bashrc` 輸出破壞 stdio JSON-RPC；只印出不寫檔）。若在 Windows 跑 Magpie 並讓 WSL2 內的 WorkBee 連線，請開啟 Magpie 的「Share on local network」，或在 `%USERPROFILE%\.wslconfig` 設定 `networkingMode=mirrored`。

`workbee doctor` 會先驗證平台：WSL1 是阻擋性失敗（沒有 namespaces，Landlock 無法運作）；WSL2 通過檢查。

WSL2 內的限制：

- 工蜂只能透過 Linux 沙箱執行 presets，無法在 WSL2 內呼叫 Windows 執行檔（`.exe`）。
- 資料目錄與 repo 請放在 WSL 原生檔案系統（例如 `~/` 下）。位於 `/mnt/<drive>/` 的 git worktree 與檔案 I/O 需跨 9P 橋接，非常緩慢；`workbee doctor` 會在偵測到資料目錄或目前 repo 位於該處時提出警告。
- 原生 Windows 支援列入後續版本；在那之前，WSL2 是 Windows 上的正式支援路徑。

## 開發測試

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build --release --bin workbee
```

`tests/swarm_stress.rs` 會實際驅動編譯出的 `workbee` 執行檔進行 CLI 冒煙測試、模擬 20 個併發用戶端搶連同一個 broker 驗證單一實例仲裁、確認 `max_exec_concurrency` 上限生效、檢查 ACP 與 MCP 共用 broker 不衝突，並驗證 `cargo-dist` 單一執行檔打包契約。

## 授權條款

本專案採 MIT 或 Apache-2.0 雙授權，您可擇一使用：

- [Apache License, Version 2.0](LICENSE-APACHE)
- [MIT license](LICENSE-MIT)