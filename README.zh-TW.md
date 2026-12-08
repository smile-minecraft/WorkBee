# WorkBee

[English](README.md) | 繁體中文 | [简体中文](README.zh-CN.md) | [日本語](README.ja.md) | [한국어](README.ko.md)

[![Latest Release](https://img.shields.io/github/v/release/smile-minecraft/WorkBee)](https://github.com/smile-minecraft/WorkBee/releases/latest)
[![CI](https://github.com/smile-minecraft/WorkBee/actions/workflows/ci.yml/badge.svg)](https://github.com/smile-minecraft/WorkBee/actions/workflows/ci.yml)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](#授權條款)

WorkBee 是掛在主代理（ACP/MCP 編排者）底下的平行工蜂執行層，而不是互動式聊天代理：它是以 Rust 寫成的單一執行檔 ACP 代理與 Orchestrator MCP 伺服器，專為高併發子代理蜂群打造。它把快模型鎖進預設失敗關閉（fail-closed）的作業系統沙箱裡執行，兼顧確定性的上下文治理、主機資源上限與系統碟零堆積。

## 功能特色

- **單一執行檔，雙重協定入口**：只需一個 `workbee` 執行檔，即可同時提供 ACP v1 stdio 代理（`workbee`）、Orchestrator MCP 伺服器（`workbee mcp`），並在需要時自我重執行啟動共用的本機 Unix Domain Socket broker（`workbee --broker`），免去多程式版本不同步的困擾。
- **預設失敗關閉的 OS 沙箱**：在 macOS 使用 Seatbelt（`.sb`）、在 Linux 使用 Landlock 與 `rlimit` 隔離，搭配 `process_group(0)` 行程樹清理、正規化路徑與 `scopePaths` 邊界檢查，並內建三種權限設定檔（`scout`、`editor`、`verifier`）。
- **內嵌 Code Mode 沙箱**：只對模型暴露兩個固定工具（`search_tools` 與 `execute_code`），底層由 `rquickjs`（QuickJS-NG）執行，具備執行前預檢、64 MiB 記憶體／60 秒逾時／最多 64 次宿主呼叫上限，以及 24 KB 輸出溢寫機制。
- **自主發佈 editor 成果**：`editor` 工蜂在獨立、重用的 linked Git worktree 或就地工作區中工作，可用 `tools.writeFile`、`tools.editFile`、`tools.moveFile` 與 `tools.deleteFile` 處理檔案、用 `tools.readSpill` 讀取溢寫輸出，並以 `tools.publishPr` 一次完成 commit、推送功能分支與開 PR；全程受寫入範圍、受保護分支、敏感路徑與 commit 訊息檢查約束。
- **KV-Cache 上下文治理**：讓整批蜂群共用位元組完全一致的提示前綴（`.workbee/RULES.md` 上限 1,500 tokens），以 `blake3` Prefix Hash Guard 偵測快取漂移、用 Loop Breaker 攔截重複錯誤，並在 broker 記憶體中快取唯讀呼叫。
- **主機保護與有界儲存**：將 I/O（`max_io_concurrency = 32`）與本機重執行（`max_exec_concurrency = 8`）併發池分開管控，記憶體吃緊時暫停核發執行許可（`min_free_ram_ratio = 0.20`），寫入前驗證 macOS `/Volumes/` 掛載點，並透過 `workbee gc` 回收過期資料。

## 快速開始

### 安裝方式

WorkBee `v0.1.6` 已於 [GitHub Releases](https://github.com/smile-minecraft/WorkBee/releases/tag/v0.1.6) 正式發布，提供 macOS（`aarch64-apple-darwin`、`x86_64-apple-darwin`）與 Linux（`x86_64-unknown-linux-gnu`、`aarch64-unknown-linux-gnu`、`x86_64-unknown-linux-musl`、`aarch64-unknown-linux-musl`）預編譯檔，以及 `workbee-installer.sh`、`workbee.rb` 與 `sha256.sum`。Homebrew tap [`smile-minecraft/homebrew-tap`](https://github.com/smile-minecraft/homebrew-tap) 亦已上線。

> **實測狀態說明**：目前僅在 macOS arm64 實機驗證過 Homebrew 安裝（`brew install smile-minecraft/tap/workbee`）與 `brew test`。Shell 安裝腳本、Intel macOS（`x86_64-apple-darwin`）與 Linux 預編譯檔皆已隨 `v0.1.6` 發布，但尚未於目標實機完成驗證。

| 安裝途徑 | 指令 | 適用情境 |
| :--- | :--- | :--- |
| Homebrew（macOS / Linuxbrew） | `brew install smile-minecraft/tap/workbee` | 日常安裝與 `brew upgrade`（已在 macOS arm64 實測通過） |
| Shell 安裝腳本 | `curl --proto '=https' --tlsv1.2 -LsSf https://github.com/smile-minecraft/WorkBee/releases/latest/download/workbee-installer.sh \| sh` | 未安裝 Homebrew 的乾淨 Linux 或 macOS 主機；會安裝至 `$CARGO_HOME/bin`（或 `~/.cargo/bin`） |
| 從原始碼編譯 | `cargo install --path crates/workbee-cli` | 本機從原始碼建置（需要 Rust `>= 1.95`） |

> 發布產物由 `.github/workflows/release.yml` 產生，該 workflow 是由 `cargo-dist`（`0.34.0`）依 `dist-workspace.toml` 自動生成，CI 會透過 `dist generate --mode=ci --check` 檢查設定是否同步。每次發版都會隨 release 附上 `workbee.rb`，而 `smile-minecraft/homebrew-tap`（`Formula/workbee.rb`）則由發版 workflow 的 `publish-homebrew-formula` job 自動更新。

### 步驟 1 — 用 `workbee init` 設定

```sh
workbee init                      # 終端機：自動偵測後再詢問
workbee init --preset local       # 本機 Ollama/LM Studio 模型，免費免金鑰
workbee init --preset per-role \
  --llm-scout-model 便宜模型 --llm-editor-model 中階模型 --llm-verifier-model 嚴謹模型
workbee doctor
```

`workbee init` 會寫入 `~/.config/workbee/config.toml`（或 `WORKBEE_CONFIG` 指定的路徑），並準備資料目錄（預設 `~/.workbee`，也可透過 `WORKBEE_DATA_DIR` 或 `--data-dir` 指定；在 macOS 上，任何 `/Volumes/...` 路徑都會先驗證是否為真實掛載點，硬碟未掛載時直接失敗，不會誤寫進系統碟）。它會偵測本機 Ollama（`127.0.0.1:11434`）與 LM Studio（`127.0.0.1:1234`）的 OpenAI 相容端點、列出模型，並回報哪些常見 API 金鑰環境變數已設定——只看名稱：金鑰值永遠不會被讀出、印出或寫入；`[llm]` 只記錄金鑰來源（`api_key_env`、`0600` 的 `api_key_file` 或 `api_key_command`）。預設組合：`local`、`cloud`（使用你的 `--llm-*` 旗標指定單一端點）、`per-role`（寫入 `[llm.profiles.scout|editor|verifier]`——便宜的 scout、中階的 editor、嚴謹的 verifier），以及 `custom`。寫入前，init 會對選定端點跑冒煙測試：一隻最小工蜂必須成功完成一次真實的 `execute_code`（QuickJS `tools.*`）呼叫。失敗時 init 會說明原因——不支援 tool calling、Code Mode 被沙箱拒絕、或逾時——並讓你換模型或強制寫入（`--skip-smoke-test` 可略過實測；加上 `-y` 時預設組合會補齊預設值而不詢問）。在終端機且省略 `--llm-*` 旗標時會互動詢問端點；在非終端機則以明確錯誤結束，不寫入沒有端點的設定。接著 `workbee doctor` 會驗證沙箱後端、`git`、`rg`、執行檔、`config.toml`、`data_dir`、LLM 端點與正在執行的 broker。

### 步驟 2 — 用 `workbee connect` 接上主代理

```sh
workbee connect                        # 預覽：只印出目標，不寫任何檔案
workbee connect --write --install-skill
workbee connect --remove               # 撤銷已加入的條目
```

`workbee connect` 會偵測本機的 Claude Code、Codex CLI 與 Cursor，並印出每個主代理需要加入的 MCP 設定與目標檔案（`~/.claude.json`、`~/.codex/config.toml`、`~/.cursor/mcp.json`）；其他主代理會印出手動設定說明。只有 `--write` 才會動檔案：寫入前先備份原檔，且只新增 `workbee` 條目，其他設定位元組不變。`--install-skill` 還會把 `workbee-swarm` 派工指引安裝到主代理的 skill 目錄——何時派工蜂、何時自己做，以及如何用 `bee_status` 收斂。

### 步驟 3 — 跑第一次 swarm

你的主代理現在能看到四個 orchestrator 工具（`bee_spawn`、`bee_status`、`bee_cancel`、`bee_broker_info`）。三個 60 秒可重現的模式：

1. **繪製陌生專案地圖**——一次平行派出三隻 `scout` 工蜂（「畫出程式入口」「畫出測試版圖」「畫出建置與設定」），scopePaths 互不重疊，再等全部回來拼成一張地圖。
2. **分頭修不同模組**——每個模組一隻 `editor` 工蜂，各自限定檔案範圍與分支；逐支審查 diff、重跑驗證，再合併。
3. **多角度審查同一份 diff**——同一份 diff 讓多隻 `verifier` 工蜂以不同角度（正確性、安全性、測試）平行審查，最後由你綜合出結論。

在終端機也能用 `workbee run "總結這個專案的結構"` 跑單隻工蜂。

### 維運指令

| 指令 | 說明 |
| :--- | :--- |
| `workbee status` | 互動式 TUI 樹狀圖：**broker → 召喚者 → 工作項目 → bee**。每隻 bee 是哪個 orchestrator 叫出來的（ACP/MCP 握手時的 client 名稱、pid 與啟動它的上層程序）、在哪個 `workId`/`projectId` 上工作，以及 profile、狀態、步數、tokens 與 prompt。`c` 取消選取的 bee、`m` 開啟 Mermaid 頁面、`a` 切換是否顯示已結束的 bee。`--text`、`--mermaid`、`--html [PATH] [--open]` 與 `--json` 可在非終端機環境輸出同一棵樹；HTML 頁面從 jsDelivr CDN 載入 Mermaid，離線時只會顯示圖表原始碼與表格。不會啟動 broker。 |
| `workbee ps [-a] [--json]` | 以表格列出相同的 bee。 |
| `workbee run "<task>" [--profile editor --keep-worktree --scope 'src/**' --work-id W-1]` | 從終端機直接執行一隻 bee，將步驟串流到 stderr 並印出結果（`-` 代表從 stdin 讀取任務），Ctrl-C 可取消。 |
| `workbee cancel <session>... [--cleanup]` | 取消執行中的 bee。 |
| `workbee logs [-n 100] [-f]` | 印出常駐程式日誌 `<data_dir>/logs/broker.log`（依 `[broker] log_max_mb` 輪替）。 |
| `workbee broker status\|start\|stop\|restart [--force]` | 檢視或控制共用的常駐程式。`stop` 在 bee 執行中時會拒絕，除非加上 `--force` 取消它們；`restart` 會套用 `config.toml` 的變更。 |
| `workbee config show\|path\|validate` | 印出實際生效的設定、來源、環境變數覆寫與指紋；驗證時會拒絕未知欄位。 |
| `workbee worktrees list\|diff <session>\|drop <session>` | 檢視並移除 `editor` bee 保留的 worktree（`diff` 包含未提交與新建的檔案；bee 執行中時 `drop` 會拒絕）。 |
| `workbee transcripts list\|show <session> [--full]` | 閱讀已保存的 session 對話紀錄。 |
| `workbee usage [--days 7] [--json]` | 從 `telemetry.jsonl` 統計每日、每個模型的 tokens，設定 `[llm.pricing]` 時附上費用估算。 |
| `workbee init [--preset local\|cloud\|per-role\|custom] [--skip-smoke-test] [-y]` | 設定（見上方步驟 1）：自動偵測本機端點、實測一次 `execute_code` 後寫入 `config.toml`。 |
| `workbee connect [--write] [--remove] [--install-skill]` | 接入（見上方步驟 2）：預覽/寫入/撤銷 Claude Code、Codex CLI、Cursor 裡的 `workbee` MCP 條目。 |
| `workbee doctor [--json] [--offline]` | 診斷（見上方步驟 1）。 |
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

代理端會回報 `agentInfo { name: "workbee", version }`，每個工作階段預設採 `editor` 設定檔（`scope_to_cwd = true`、`keep_worktree = true`、`reuse_linked_worktree = true`），寫入受 `scopePaths`（預設為 `cwd`）與 OS 沙箱限制，逐步透過 `session/update` 串流進度，並即時回應 `session/cancel`（若要註冊嚴格唯讀的代理，請傳入 `--default-profile scout --max-profile scout`）。通用 ACP 用戶端的啟動預設值寫在 `config.toml` 的 `[acp]` 區段（`default_profile`、`max_profile`、`scope_to_cwd`、`keep_worktree`、`reuse_linked_worktree`），也可以用 `--default-profile`、`--max-profile`、`--scope-to-cwd`、`--keep-worktree`、`--reuse-linked-worktree`（或環境變數 `WORKBEE_DEFAULT_PROFILE`、`WORKBEE_MAX_PROFILE`、`WORKBEE_SCOPE_TO_CWD`、`WORKBEE_KEEP_WORKTREE`、`WORKBEE_REUSE_LINKED_WORKTREE`）針對單一註冊覆蓋，藉此註冊多個角色分身、透過 `session/set_config_option` 切換 `profile` 與 `budget`（`quick`、`standard`、`deep`），或在提示詞中獨立一行放上不具提權能力的 `<!-- workbee: {...} -->` 標記傳遞追蹤資訊與縮窄寫入範圍（即使編排器在前面加了自己的指示也有效）。每次 `editor` 回合結束時，代理也會用純文字回報改動放在哪裡：保留的 worktree、分支、commit 與異動檔案；工蜂也可以呼叫 `tools.publishPr` 明確 commit、推送分支並開 PR。`_meta.workbee` 支援 `profile`、`scopePaths`、`model`、`projectId`、`workId`、`tags`、`skills`、`useWorktree`、`keepWorktree`、`branchName`、`maxSteps`、`maxContextTokens` 與 `timeoutSecs`；所有上限都會依 `config.toml` 夾限，被縮減的欄位會回報在 `_meta.telemetry.clampedFields` 中。

完整的多分身註冊範例（`workbee-scout` / `workbee-verifier` / `workbee-editor`）、單一動態註冊、前導標記縮窄規則與 ACP／`bee_spawn` MCP 選用時機，請參閱英文[整合指南](docs/integration.md)。

### Claude Code / OpenCode / Codex / Pi（Orchestrator MCP）

主代理透過四個 MCP 工具（`bee_spawn`、`bee_status`、`bee_cancel`、`bee_broker_info`）調度蜂群。每個 `bee_spawn` 任務以 `allowPublishPr` 決定工蜂能否自行發 PR：省略時預設 `false`，MCP 的 `editor` 工蜂只留下乾淨的 worktree 與分支，由主代理自行 commit、push 並開 PR（需要工蜂自行發 PR 時才設 `true`）；`config.toml` 的 `[permissions] allow_publish_pr = false` 則是所有傳輸的硬上限，ACP 工作階段預設可發 PR，可用 `_meta.workbee.allowPublishPr`、session config option 或 prompt directive 收窄為關閉。收斂整批工蜂成果時，以 `batchId` 查詢 `bee_status`：預設回傳每隻一行的 compact 摘要（由 broker 計算的 `changedFiles`、`presetRuns`、停止原因與 pairwise `mergeConflicts` 乾跑結果），`sessionIds` 查詢則維持 full 詳細程度；任務可帶選用的 `outputSchema`，讓工蜂的最終回答成為經驗證的 JSON（`structuredOutput`）。請掛載 `workbee mcp`：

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

[llm.profiles.editor]                   # optional per-profile routing (scout / verifier / editor)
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

[acp]
carry_turns = 3                         # earlier ACP turns replayed into a follow-up (0 = independent turns)
```

- **一個常駐程式，一份設定。** 所有用戶端共用同一個 broker，而 broker 使用它啟動時載入的設定，並回報該設定的指紋。用戶端發現自己的設定不同時會記錄警告，`workbee status`、`workbee broker status` 與 `workbee doctor` 也會顯示。修改 `config.toml` 後請執行 `workbee broker restart`。
- `WORKBEE_LLM_BASE_URL` 與 `WORKBEE_LLM_MODEL` 覆寫 `[llm] base_url`／`model`；`WORKBEE_DATA_DIR` 覆寫 `storage.data_dir`（皆未設定時回退至 `~/.workbee`）；`WORKBEE_RUNTIME_DIR` 覆寫 `broker.sock` 與 `broker.lock` 所在的 `/tmp/workbee-<uid>`。
- `WORKBEE_DEFAULT_PROFILE`、`WORKBEE_MAX_PROFILE`、`WORKBEE_SCOPE_TO_CWD`、`WORKBEE_KEEP_WORKTREE` 與 `WORKBEE_REUSE_LINKED_WORKTREE` 會覆蓋 `config.toml` 中 `[acp]` 的 ACP 啟動預設值（對應 `--default-profile`、`--max-profile`、`--scope-to-cwd`、`--keep-worktree`、`--reuse-linked-worktree`）。
- `config.toml` 的 `[budgets.quick]`、`[budgets.standard]` 與 `[budgets.deep]` 可覆寫內建預算比例（`1/3` 且步數下限為 8、`2/3`、`1x`），且一律夾限在 `[limits]` 內。
- `config.toml` 的 `[mcp.servers.<name>]` 讓工蜂能在 Code Mode 中以 `mcp.<name>.<tool>()` 呼叫該 stdio MCP 伺服器的工具，並依角色過濾。只有本機管理者能宣告伺服器，詳見[下游 MCP 伺服器](docs/integration.md#downstream-mcp-servers-in-code-mode-mcpservers)。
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

原生 Windows **尚未支援**：fail-closed 沙箱只有 macOS Seatbelt 與 Linux Landlock，沒有原生 Windows 建置。在 Windows 上，請在 **WSL2 內**安裝與執行 WorkBee（使用 Linux 預編譯執行檔，或在 WSL 檔案系統 checkout 後執行 `cargo install --path crates/workbee-cli`）。

```powershell
# 在 PowerShell 中以系統管理員身分執行一次：安裝 WSL2 並設為預設版本
wsl --install
wsl --set-default-version 2
```

`workbee doctor` 會先驗證平台：WSL1 是阻擋性失敗（沒有 namespaces，Landlock 無法運作）；請在 PowerShell 執行 `wsl --set-version <distro> 2` 升級。WSL2 通過檢查。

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
