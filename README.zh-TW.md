# WorkBee

[English](README.md) | 繁體中文 | [简体中文](README.zh-CN.md) | [日本語](README.ja.md) | [한국어](README.ko.md)

[![Latest Release](https://img.shields.io/github/v/release/smile-minecraft/WorkBee)](https://github.com/smile-minecraft/WorkBee/releases/latest)
[![CI](https://github.com/smile-minecraft/WorkBee/actions/workflows/ci.yml/badge.svg)](https://github.com/smile-minecraft/WorkBee/actions/workflows/ci.yml)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](#授權條款)

WorkBee 是以 Rust 寫成的單一執行檔 ACP 代理與 Orchestrator MCP 伺服器，專為高併發子代理蜂群打造。它把快模型鎖進預設失敗關閉（fail-closed）的作業系統沙箱裡執行，兼顧確定性的上下文治理、主機資源上限與系統碟零堆積。

## 功能特色

- **單一執行檔，雙重協定入口**：只需一個 `workbee` 執行檔，即可同時提供 ACP v1 stdio 代理（`workbee`）、Orchestrator MCP 伺服器（`workbee mcp`），並在需要時自我重執行啟動共用的本機 Unix Domain Socket broker（`workbee --broker`），免去多程式版本不同步的困擾。
- **預設失敗關閉的 OS 沙箱**：在 macOS 使用 Seatbelt（`.sb`）、在 Linux 使用 Landlock 與 `rlimit` 隔離，搭配 `process_group(0)` 行程樹清理、正規化路徑與 `scopePaths` 邊界檢查，並內建三種權限設定檔（`scout`、`editor`、`verifier`）。
- **內嵌 Code Mode 沙箱**：只對模型暴露兩個固定工具（`search_tools` 與 `execute_code`），底層由 `rquickjs`（QuickJS-NG）執行，具備執行前預檢、16 MiB 記憶體／10 秒逾時／最多 12 次宿主呼叫上限，以及 6 KB 輸出溢寫機制。
- **KV-Cache 上下文治理**：讓整批蜂群共用位元組完全一致的提示前綴（`.workbee/RULES.md` 上限 1,500 tokens），以 `blake3` Prefix Hash Guard 偵測快取漂移、用 Loop Breaker 攔截重複錯誤，並在 broker 記憶體中快取唯讀呼叫。
- **主機保護與有界儲存**：將 I/O（`max_io_concurrency = 20`）與本機重執行（`max_exec_concurrency = 3`）併發池分開管控，記憶體吃緊時暫停核發執行許可（`min_free_ram_ratio = 0.20`），寫入前驗證 macOS `/Volumes/` 掛載點，並透過 `workbee gc` 回收過期資料。

## 快速開始

### 安裝方式

WorkBee `v0.1.3` 已於 [GitHub Releases](https://github.com/smile-minecraft/WorkBee/releases/tag/v0.1.3) 正式發布，提供 macOS（`aarch64-apple-darwin`、`x86_64-apple-darwin`）與 Linux（`x86_64-unknown-linux-gnu`、`aarch64-unknown-linux-gnu`、`x86_64-unknown-linux-musl`、`aarch64-unknown-linux-musl`）預編譯檔，以及 `workbee-installer.sh`、`workbee.rb` 與 `sha256.sum`。Homebrew tap [`smile-minecraft/homebrew-tap`](https://github.com/smile-minecraft/homebrew-tap) 亦已上線。

> **實測狀態說明**：目前僅在 macOS arm64 實機驗證過 Homebrew 安裝（`brew install smile-minecraft/tap/workbee`）與 `brew test`。Shell 安裝腳本、Intel macOS（`x86_64-apple-darwin`）與 Linux 預編譯檔皆已隨 `v0.1.3` 發布，但尚未於目標實機完成驗證。

| 安裝途徑 | 指令 | 適用情境 |
| :--- | :--- | :--- |
| Homebrew（macOS / Linuxbrew） | `brew install smile-minecraft/tap/workbee` | 日常安裝與 `brew upgrade`（已在 macOS arm64 實測通過） |
| Shell 安裝腳本 | `curl --proto '=https' --tlsv1.2 -LsSf https://github.com/smile-minecraft/WorkBee/releases/latest/download/workbee-installer.sh \| sh` | 未安裝 Homebrew 的乾淨 Linux 或 macOS 主機；會安裝至 `$CARGO_HOME/bin`（或 `~/.cargo/bin`） |
| 從原始碼編譯 | `cargo install --path crates/workbee-cli` | 本機從原始碼建置（需要 Rust `>= 1.95`） |

> 發布產物由 `.github/workflows/release.yml` 產生，該 workflow 是由 `cargo-dist`（`0.34.0`）依 `dist-workspace.toml` 自動生成，CI 會透過 `dist generate --mode=ci --check` 檢查設定是否同步。每次發版都會隨 release 附上 `workbee.rb`，而 `smile-minecraft/homebrew-tap`（`Formula/workbee.rb`）則於發版後手動更新維護。

### 首次執行

```sh
workbee init --data-dir /Volumes/YourExternalDrive/WorkBeeData
workbee doctor
```

`workbee init` 會寫入 `~/.config/workbee/config.toml`（或 `WORKBEE_CONFIG` 指定的路徑）並準備資料目錄（預設為 `~/.workbee`，也可透過 `WORKBEE_DATA_DIR` 或 `--data-dir` 指定）。建議將 `--data-dir` 設在外接硬碟上；在 macOS 底下，任何 `/Volumes/...` 路徑都會在寫入前先驗證是否為真實掛載點，若硬碟未掛載便直接失敗中止，不會誤寫進系統碟。

`workbee doctor` 會檢查本機沙箱後端、`git`、`rg`、`workbee` 執行檔、`config.toml` 與 `data_dir`。只要有任何阻斷性檢查失敗就會回傳非零結束碼，方便直接當作腳本的前置檢查。

### 維運指令

| 指令 | 說明 |
| :--- | :--- |
| `workbee` | 透過 stdio 提供 ACP v1 服務（未指定子指令時的預設模式）。 |
| `workbee mcp` | 透過 stdio 執行輕量的 Orchestrator MCP 伺服器。 |
| `workbee --broker` | 以本機 Unix Domain Socket 資源 broker 常駐程式模式啟動（一般由用戶端自動啟動，僅在需要預熱或由程序管理器納管時手動執行）。 |
| `workbee init [--data-dir <DATA_DIR>] [--force]` | 驗證資料目錄並寫入 `config.toml`。除非加上 `--force`，否則會保留既有設定檔。 |
| `workbee doctor` | 即時診斷沙箱後端、`git`、`rg`、執行檔、`config.toml` 與資料目錄狀態。 |
| `workbee gc` | 回收過期 worktree、殘留溢寫檔與逾期對話紀錄，並回報遙測輪替狀態；執行時不需要 broker。 |
| `workbee help [COMMAND]` | 顯示 CLI 說明（`-h` / `--help`）；`-V` / `--version` 會印出執行檔版本。 |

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

代理端會回報 `agentInfo { name: "workbee", version }`，每個工作階段預設採失敗關閉的 `scout` 設定檔，逐步透過 `session/update` 串流進度，並即時回應 `session/cancel`。通用 ACP 用戶端的啟動預設值寫在 `config.toml` 的 `[acp]` 區段（`default_profile`、`max_profile`、`scope_to_cwd`、`keep_worktree`），也可以用 `--default-profile`、`--max-profile`、`--scope-to-cwd`、`--keep-worktree`（或環境變數 `WORKBEE_DEFAULT_PROFILE`、`WORKBEE_MAX_PROFILE`、`WORKBEE_SCOPE_TO_CWD`、`WORKBEE_KEEP_WORKTREE`）針對單一註冊覆蓋，藉此註冊多個角色分身、透過 `session/set_config_option` 切換 `profile` 與 `budget`（`quick`、`standard`、`deep`），或在提示詞中獨立一行放上不具提權能力的 `<!-- workbee: {...} -->` 標記傳遞追蹤資訊與縮窄寫入範圍（即使編排器在前面加了自己的指示也有效）。每次 `editor` 回合結束時，代理也會用純文字回報改動放在哪裡：保留的 worktree、分支、commit 與異動檔案。`_meta.workbee` 支援 `profile`、`scopePaths`、`model`、`projectId`、`workId`、`tags`、`skills`、`useWorktree`、`keepWorktree`、`maxSteps`、`maxContextTokens` 與 `timeoutSecs`；所有上限都會依 `config.toml` 夾限，被縮減的欄位會回報在 `_meta.telemetry.clampedFields` 中。

完整的多分身註冊範例（`workbee-scout` / `workbee-verifier` / `workbee-editor`）、單一動態註冊、前導標記縮窄規則與 ACP／`bee_spawn` MCP 選用時機，請參閱英文[整合指南](docs/integration.md)。

### Claude Code / OpenCode / Codex / Pi（Orchestrator MCP）

主代理透過四個 MCP 工具（`bee_spawn`、`bee_status`、`bee_cancel`、`bee_broker_info`）調度蜂群。請掛載 `workbee mcp`：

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

- `WORKBEE_CONFIG` 可覆寫預設設定檔路徑（`~/.config/workbee/config.toml`）。
- `WORKBEE_DATA_DIR` 可覆寫 `config.toml` 裡的 `storage.data_dir`（兩者皆未設定時回退至 `~/.workbee`）。
- `WORKBEE_RUNTIME_DIR` 可覆寫 `broker.sock` 與 `broker.lock` 所在的 `/tmp/workbee-<uid>`。
- `WORKBEE_DEFAULT_PROFILE`、`WORKBEE_MAX_PROFILE`、`WORKBEE_SCOPE_TO_CWD` 與 `WORKBEE_KEEP_WORKTREE` 會覆蓋 `config.toml` 中 `[acp]` 的 ACP 啟動預設值（對應 `--default-profile`、`--max-profile`、`--scope-to-cwd`、`--keep-worktree`）。
- `config.toml` 的 `[budgets.quick]`、`[budgets.standard]` 與 `[budgets.deep]` 可覆寫內建預算比例（`1/4`、`1/2`、`1x`），且一律夾限在 `[limits]` 內。
- `config.toml` 的 `[mcp.servers.<name>]` 讓工蜂能在 Code Mode 中以 `mcp.<name>.<tool>()` 呼叫該 stdio MCP 伺服器的工具，並依角色過濾。只有本機管理者能宣告伺服器，詳見[下游 MCP 伺服器](docs/integration.md#downstream-mcp-servers-in-code-mode-mcpservers)。
- 專案根目錄下的 `.workbee/RULES.md` 可放精簡的專案規則，並依內容雜湊納入共用前綴（上限 1,500 tokens）。預設不會自動把 `AGENTS.md` 或 `skills/` 目錄載入共用前綴。

## Workspace 結構

- `crates/workbee-core`：核心型別、`PolicyProfile`、設定／儲存／GC、`RULES.md` 與 skill 載入器、凍結提示前綴、Prefix Hash Guard、Loop Breaker，以及 Telemetry/Transcript v1 schema。
- `crates/workbee-sandbox`：macOS Seatbelt（`.sb`）與 Linux Landlock/`rlimit` 沙箱，搭配 `process_group(0)` 行程樹清理。
- `crates/workbee-codemode`：內嵌 `rquickjs`（QuickJS-NG）沙箱、執行前預檢、MCP（`rmcp`）橋接與工具索引。
- `crates/workbee-broker`：本機 Unix Domain Socket broker、雙層 semaphore、記憶體壓力閘門、純記憶體讀取快取與 Git worktree／GC 管理器。
- `crates/workbee-acp`：穩定的 ACP v1 代理實作、薄型 stdio shim、`subagent_update` 串流，以及可選的 `unstable_protocol_v2` 路由掛鉤。
- `crates/workbee-mcp`：輕量 Orchestrator MCP 伺服器（`bee_spawn`、`bee_status`、`bee_cancel`、`bee_broker_info`）。
- `crates/workbee-cli`：單一執行檔入口（`workbee`、`workbee mcp`、`workbee --broker`、`workbee init`、`workbee doctor`、`workbee gc`）。套件名稱為 `workbee`，讓 `cargo-dist` 能打包出名為 `workbee` 的執行檔，目錄則保留 `-cli` 後綴。

## 開發測試

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build --release --bin workbee
```

`tests/swarm_stress.rs` 會實際驅動編譯出的 `workbee` 執行檔進行 CLI 冒煙測試、模擬 20 個併發用戶端搶連同一個 broker 驗證單一實例仲裁、確認 `max_exec_concurrency` 上限生效、檢查 ACP 與 MCP 共用 broker 不衝突，並驗證 `cargo-dist` 單一執行檔打包契約。

## 授權條款

依 MIT OR Apache-2.0 雙重授權條款釋出。
