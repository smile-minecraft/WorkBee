# WorkBee v1.0 完整工程規格書（定稿）

> 輕量、單一執行檔的 Rust ACP／MCP 蜂群子代理 Harness，專為弱／快模型的高併發受控執行、嚴格上下文治理、跨平台便捷安裝與系統碟零堆積設計。本規格已與 `smilework-improvement-plan.md`（SmileWork v0.5 定稿）完成資料契約、路徑與生命週期對齊。

## 1. 系統定位與設計邊界

WorkBee 是一個**無狀態、非互動、面向機器派遣（Headless Data Plane）**的 Rust 子代理執行引擎。它不是用來取代 T3 Code、Claude Code、OpenCode 或 Pi 等人類互動主代理，而是作為它們的下游蜂群執行節點，讓主代理能一次派遣 10–24 個便宜、推理較弱的快模型併發處理明確子任務，同時保證四件事：

1. **強控制性（Fail-Closed）**：不依賴提示詞祈禱弱模型守規矩，而是用固定工具面、Code Mode 沙箱預檢、作業系統級沙箱與錯誤指紋熔斷把風險鎖死。
2. **主機防爆（Host Protection）**：透過本機 Resource Broker 將高併發網路 I/O 與低併發本機重計算分離，搭配背景降權、記憶體壓力閘門與行程群組連坐清理。
3. **極致省 Token（Cache-First）**：以 [Code Mode](https://blog.cloudflare.com/zh-tw/code-mode-mcp) 鎖死工具定義，讓全蜂群共享同一段位元組完全一致的 [KV-Cache 前綴](https://manus.im/blog/Context-Engineering-for-AI-Agents-Lessons-from-Building-Manus)，不自動載入龐大的 `AGENTS.md` 或 `skills/` 目錄，並對單回合工具輸出強制溢寫。
4. **系統碟零堆積（External Data Dir + Bounded GC）**：支援將所有資料目錄一鍵導向外接硬碟資料夾（含未掛載防呆），並對 worktree、暫存溢寫、對話與遙測全部套用硬上限與自動清理。

### 與 SmileWork 的邊界劃分

WorkBee 維持**完全獨立的通用單一執行檔**，不依賴 [SmileWork](https://github.com/smile-minecraft/SmileWork) 也能單獨接進 [T3 Code](https://yotron-ai.com/blog/t3-code-open-source-coding-agent-control-plane) 或其他主代理運作。兩者採清楚的**「執行面 vs 控制面」**分工：WorkBee 負責 worktree 建立與清理、沙箱執行、以及在每次子會話結束時寫入結構化 `RunTelemetry`（v1）與對話紀錄至 `<data_dir>`；SmileWork v0.5 負責租約協調、自動對準綁定 `worktree_path` 的唯讀 `verify_run` 驗收、結案 `completed_commit` 追溯、以及 Worker／Orchestrator 雙視角確定性評分。

## 2. Cargo Workspace 結構與核心依賴

專案採單一 Cargo Workspace，最終編譯為單一無外部執行期依賴的執行檔 `workbee`（內嵌 `.sb` 沙箱策略檔，支援 ACP stdio、Orchestrator MCP stdio 與 `--broker` 常駐三種模式）。

```text
workbee/
├── Cargo.toml                  # workspace root (edition = "2024", lto = true, strip = true)
├── dist-workspace.toml         # cargo-dist 跨平台打包與 Homebrew Formula 自動發布設定
├── crates/
│   ├── workbee-core/           # 型別定義、PolicyProfile、Config/Storage/GC、RULES.md/Skill 載入、Prompt 前綴組裝、Prefix Hash Guard、Loop Breaker、Telemetry/Transcript Schema
│   ├── workbee-acp/            # ACP v1 Agent 實作（預留 AgentProtocolRouter 支援 v2）、薄 stdio shim、subagent_update 串流
│   ├── workbee-mcp/            # 給主代理用的極薄 Orchestrator MCP server（bee_spawn / bee_status / bee_cancel / bee_broker_info）
│   ├── workbee-broker/         # Unix Domain Socket Daemon、雙層 Semaphore、RAM 閘門、RAM-only 只讀快取、Git Worktree 與 GC 管理
│   ├── workbee-codemode/       # rquickjs (QuickJS-NG) 沙箱、Pre-flight 檢查、MCP (rmcp) 橋接與工具索引
│   ├── workbee-sandbox/        # macOS Seatbelt (.sb) 與 Linux Landlock/rlimit 封裝、process_group(0) 連坐清理
│   └── workbee-cli/            # 單一 binary 入口（workbee / workbee mcp / workbee --broker / workbee init / workbee doctor / workbee gc）
├── profiles/
│   ├── seatbelt-readonly.sb    # 內嵌於 binary（include_str!）的 macOS 唯讀策略範本
│   └── seatbelt-workspace.sb   # 內嵌於 binary 的 macOS 工作區可寫策略範本
└── tests/
    ├── acp_e2e.rs              # 模擬 T3 Code / ACP Client 端到端測試
    ├── mcp_orchestrator.rs     # 模擬主代理透過 workbee mcp 批次派遣、等待、取消測試
    ├── sandbox_escape.rs       # 路徑穿越、symlink 跳脫、斷網、孤兒進程清理測試
    ├── codemode_limits.rs      # QuickJS 記憶體上限、死迴圈中斷、max_host_calls 熔斷測試
    ├── storage_gc.rs           # 外接碟未掛載防呆、worktree/spill 清理、輪替換檔測試
    └── swarm_stress.rs         # 20 路併發蜂群 + Broker 雙層限流壓測
```

### 核心 Crate 選型表

| 職責 | Crate / 機制 | 說明與參考 |
| :--- | :--- | :--- |
| ACP 協定層 | `agent-client-protocol`（features: `stdio`, `process`；可選 `unstable_protocol_v2`） | 官方 [Rust ACP SDK](https://docs.rs/agent-client-protocol/latest/agent_client_protocol/)，以穩定的 `Agent::v1()` 為主體並預留 `AgentProtocolRouter` 雙版本路由 |
| MCP 整合 | `agent-client-protocol-rmcp` + `rmcp` | 同時用於下游 Code Mode 串接外部 MCP servers（見 [rust-sdk](https://github.com/agentclientprotocol/rust-sdk)）與上游 `workbee mcp` 編排介面 |
| 非同步與 IPC | `tokio`（`full`）+ `tokio::sync::Semaphore` | Unix Domain Socket Broker 與 [雙層 Semaphore 排程](https://docs.rs/tokio/latest/tokio/sync/struct.Semaphore.html) |
| Code Mode 引擎 | `rquickjs`（`async`, `futures`, `bindgen`） | 內嵌 QuickJS-NG，具 [`set_memory_limit` 與 `set_interrupt_handler`](https://docs.rs/rquickjs/latest/rquickjs/struct.Runtime.html) |
| OS 沙箱 | macOS `sandbox-exec` + Linux `landlock` + `rlimit` | 參考 [`codex-rs`](https://mcp.csdn.net/6a89c32b10ee7a33f29dc8b0.html)、[`landlock`](https://landlock.io/rust-landlock/landlock/) 與 [`onde-mistralrs-sandbox`](https://docs.rs/onde-mistralrs-sandbox) |
| HTTP 與序列化 | `reqwest`（`rustls-tls`, `stream`）、`serde`、`serde_json`、`schemars` | 對接 OpenAI-compatible 端點與確定性 JSON Schema |
| 識別碼與系統監控 | `ulid`、`blake3`、`sysinfo`、`globset`、`fs2` | `wb_<ULID>` 產生、Prefix Hash Guard、`error_signature`、RAM 監控、`scope_paths` 匹配與 Broker lockfile |

## 3. 雙入口協定架構（ACP v1 ＋ Orchestrator MCP）與本機 Broker

WorkBee 對外提供兩種輕量 stdio 入口，底層**共用同一個本機 Unix Domain Socket Broker（`workbee --broker`）**：

### 3.1 入口 A：ACP v1 穩定入口（`workbee`，供 T3 Code 與 ACP Client）

- **協定版本策略**：預設實作受 semver 保護的 [ACP v1](https://agentclientprotocol.com/protocol/v1/overview)（已正式支援 [`subagents` 能力與 `subagent_update`](https://agentclientprotocol.com/protocol/v1/subagents)），與 T3 Code 及主流 ACP Client 完全相容；同時在 `workbee-acp` 透過 SDK 的 `AgentProtocolRouter` 預留 `unstable_protocol_v2` 路由，待 [ACP v2](https://agentclientprotocol.com/protocol/v2/overview) 定版後可無縫支援雙協議。
- **薄 `stdio` Shim**：啟動後檢查 `/tmp/workbee-<uid>/broker.sock`；若 Broker 未啟動，先搶 `/tmp/workbee-<uid>/broker.lock`（`fs2::try_lock_exclusive`）避免 20 個 shim 同時啟動產生競態，由搶到鎖者背景拉起 `workbee --broker`。shim 只轉發 JSON-RPC 2.0 訊框，斷線或 `SIGTERM` 時立刻通知 Broker 取消對應會話。

| ACP 方法／事件 | 行為規格 |
| :--- | :--- |
| `initialize` | 回報 `agentInfo: { name: "workbee", version }`；若 Client 宣告 `clientCapabilities.subagents`，啟用 `subagent_update` 獨立子會話串流 |
| `session/new` | 接受 `cwd`、`mcpServers` 與 `meta.workbee`（`profile`, `scopePaths`, `model`, `projectId`, `workId`, `skills`, `useWorktree`, `keepWorktree`, `maxSteps`, `maxContextTokens`, `timeoutSecs`）；預設 fail-closed 為 `scout` |
| `session/prompt` | 啟動受控 Agent Loop，每步透過 `session/update` 串流進度，結案時於 `meta.telemetry` 附帶精簡遙測摘要與 `worktreePath`／`branchName` |
| `session/cancel` | 立即取消 LLM HTTP 串流、觸發 QuickJS `interrupt_handler`、並對當前子命令的 `-pgid` 發送 `SIGKILL` |

### 3.2 入口 B：主代理編排 MCP（`workbee mcp`，供 Claude Code／OpenCode／Codex／Pi）

由於多數主流主代理目前仍以呼叫 MCP 工具為主、尚未原生扮演 ACP Client，WorkBee 內建極薄的 `workbee mcp` stdio server，只暴露 **4 個編排與監控工具**，底層直接連上同一個本機 Broker：

| MCP 工具 | 參數與回傳契約 | 設計重點 |
| :--- | :--- | :--- |
| `bee_spawn` | 輸入：`tasks: [{ projectId?, workId?, cwd, profile, scopePaths?, prompt, model?, skills?, useWorktree?, keepWorktree?, maxSteps?, timeoutSecs? }]`<br>回傳：`[{ sessionId, workId?, worktreePath?, branchName?, state }]` | 非阻塞立即回傳 `sessionId` 與建立好的 `worktreePath`／`branchName`（便於主代理立即呼叫 SmileWork `work_update` 綁定租約）；所有參數受 `config.toml` 安全天花板夾限 |
| `bee_status` | 輸入：`{ sessionIds: string[], wait?: boolean, waitMode?: "all" \| "any", waitTimeoutSecs?: number }`<br>回傳：各會話即時 `state`、`steps`、`stopReason`、`worktreePath`、`branchName`、`summary`、`telemetrySummary` 與 Broker 排隊狀態 | 讓主代理不必輪詢燒 token，一次等待一批工蜂完工取回精簡結論 |
| `bee_cancel` | 輸入：`{ sessionIds: string[], cleanupWorktrees?: boolean }`<br>回傳：取消結果清單 | 立刻中斷 LLM 串流、QuickJS 與 `-pgid` 子進程群組；可選同步清除對應 worktree |
| `bee_broker_info` | 輸入：`{}`<br>回傳：Broker 剩餘 I/O 與 Exec 名額、活躍會話數、主機可用 RAM 比例、目前 `data_dir` 掛載狀態與允許的 `profiles`／`presets` 清單 | **純唯讀**；協助主代理判斷當前主機負載是否適合繼續派單 |

> **安全紅線（嚴禁透過 MCP 改設定）**：`workbee mcp` **不提供任何修改 `config.toml`、放寬沙箱、開啟外網或調高資源上限的工具**，防止主代理遭遇 prompt injection 時發生權限提升。安全與硬體上限一律只由人類編輯本機 `config.toml`，主代理只能在天花板內往下限縮每次任務參數。

## 4. 權限系統、OS 沙箱與弱模型護欄

依 [ACP 安全規範](https://agentclientprotocol.com/protocol/v1/security)，協定本身不提供沙箱。WorkBee 採**非互動 Fail-Closed 三層防線**，絕不在蜂群執行中途彈出等待人類點擊的權限確認。

### 4.1 三種內建權限 Profile

| Profile | 檔案讀取 | 檔案寫入 | 本機命令（`run_preset`） | MCP 工具過濾 | 網路 |
| :--- | :--- | :--- | :--- | :--- | :--- |
| `scout`（預設） | 僅限工作區內；排除 `.env*`、`~/.ssh`、`*secret*`、`*.pem` | 完全禁止 | 僅允許 `rg`、`git status`、`git diff`、`git log` | 僅暴露 read-only MCP 工具 | 禁止 |
| `editor` | 工作區內唯讀（同上） | 僅限 `scope_paths` 白名單與獨立 Git Worktree（除非明確設定 `allowInPlace: true`） | 允許專案白名單內的格式化與編譯指令 | 依 `mcpAllowlist` 放行 | 預設禁止 |
| `verifier` | 工作區內唯讀（同上） | 僅限該會話暫存目錄 | 僅允許白名單測試與驗證指令 | 僅放行驗證／回報類 MCP 工具 | 禁止 |

### 4.2 路徑驗證與 OS 沙箱

所有檔案讀寫在 Rust 宿主層均須經 `canonicalize` 正規化，確認目標嚴格位於 `worktree_root` 下且命中 `scope_paths`（`globset`），封死 `../` 穿越與 symlink 跳脫。

所有透過 `run_preset` 執行的外部指令套用平台原生 OS 沙箱與行程群組隔離：
- **macOS（Seatbelt）**：透過 `/usr/bin/sandbox-exec` 載入內嵌 `.sb` 策略（全機唯讀避開 `dyld` 崩潰 ＋ 僅放行 `WORKSPACE` 與 `TMPDIR` 寫入 ＋ `(deny network*)`），啟動延遲低於 [5 ms](https://github.com/apple/containerization/issues/737)，並搭配 `taskpolicy -b` 壓至效率核心。
- **Linux（Landlock + rlimit）**：子進程 `pre_exec` 套用 [`landlock`](https://landlock.io/rust-landlock/landlock/)、`RLIMIT_CPU`、`RLIMIT_NOFILE`、`RLIMIT_FSIZE`、`nice(10)`，可選移入指定 `cgroup v2` slice。
- **連坐清理**：所有子進程必設 `process_group(0)`，逾時、結案或取消時一律對 `-pgid` 送出 `SIGKILL`。

### 4.3 確定性預算與錯誤指紋熔斷

| 護欄項目 | 預設上限 | 觸發後行為 |
| :--- | :--- | :--- |
| 最大工具回合數（`max_steps`） | 16 步（`scout` 10 步） | 停止呼叫工具，要求模型輸出目前進度與未完成點後結案，回傳 `stopReason: "max_steps"` |
| 單任務牆鐘逾時（`timeout_secs`） | 180 秒 | 立即取消串流與子進程，回傳 `stopReason: "timeout"` |
| 錯誤指紋熔斷（`error_signature`） | 相同指紋連撞 3 次 | 對工具錯誤輸出正規化後取 `blake3`；連撞 3 次直接中止，回傳 `stopReason: "loop_breaker"` |
| 無進展偵測（No-op Guard） | 連續 2 次相同參數呼叫 | 阻擋第二次執行並回傳提示，不重跑底層指令 |

## 5. Code Mode MCP／Tools 沙箱與執行前預檢

WorkBee 將所有本機原語與上游 MCP 工具統一收斂為**固定兩個元工具**（參考 [Cloudflare Code Mode](https://blog.cloudflare.com/zh-tw/code-mode-mcp) 與 [Anthropic Code Execution with MCP](https://www.anthropic.com/research/code-execution-with-mcp)）：

1. `search_tools({ query: string, namespace?: "tools" | "mcp" })`：依關鍵字在當前 Profile 允許的工具索引中搜尋，回傳精簡 TypeScript 風格函式簽名（上限 8 筆）。
2. `execute_code({ code: string })`：在無系統 I/O 的嵌入式 `rquickjs`（QuickJS-NG）沙箱內執行一段非同步 JavaScript（頂層支援 `await` 與 `return`），於單回合完成多步呼叫與過濾。

### 5.1 宿主函式注入與 Pre-flight 預檢

沙箱全域物件**不存在** `fetch`、`fs`、`process`、`require`、`import` 或計時器；只注入 `tools.*`（`readFile`、`searchText`、`listFiles`、`readSkill`、`applyPatch`、`runPreset`）與 `mcp.<server>.<tool>`，所有呼叫必經 Policy Engine 與 Broker Semaphore。

腳本進沙箱前先跑零副作用 Pre-flight 預檢（失敗不扣 `max_steps`，但計入 `codeMode.preflightRejects`）：
1. **語法編譯檢查**：QuickJS `compile` 驗證語法合法性。
2. **符號與權限掃描**：確認所有 `tools.*`／`mcp.*.*` 呼叫皆存在且被當前 Profile 允許。
3. **靜態硬限制**：腳本長度 ≤ 16 KB，禁止動態存取 `globalThis[...]` 或 `Function(...)`。

### 5.2 沙箱執行期硬限

每次 `execute_code` 建立獨立 `AsyncContext`（跑完即 drop），套用三重硬限：`set_memory_limit(16 MiB)`、`set_interrupt_handler`（10 秒逾時並聯動 Tokio `CancellationToken` 取消宿主 Future）、以及 `max_host_calls = 12`。

## 6. 專案規則、Skill 載入與跨蜂群 KV-Cache 上下文治理

### 6.1 專案提示詞與 Skill 載入邊界

- **不預設載入 `AGENTS.md`**：專案既有的 `AGENTS.md` 多半寫給強模型主代理看，篇幅龐大且含大量人類協作指引，直接塞進 20 隻弱模型會浪費 token 並分散注意力（僅在 `config.toml` 明確開啟 `rules.fallback_agents_md = true` 時才截斷讀取）。
- **精簡工蜂規則檔 `.workbee/RULES.md`**：若專案根目錄存在 `.workbee/RULES.md`（硬上限 **1,500 tokens**，超長自動截斷並記錄警告），WorkBee 將其依內容 `blake3` 版本化放入凍結前綴 Block 3，只放硬性專案規矩（編譯指令、禁止動哪些目錄、測試慣例）。
- **不自動掃描 `skills/` 目錄**：預設不把 `~/.claude/skills/` 或專案 `skills/` 塞進前綴。改採兩種受控方式：(1) 主代理在 `session/new` 或 `bee_spawn` 顯式傳入 `skills: ["<name>"]`（最多 2 個），從設定的 `skill_dirs` 讀取後注入該任務的動態尾部，不污染跨蜂群凍結前綴；(2) 工蜂在 Code Mode 內按需呼叫 `tools.readSkill({ name })` 讀取特定片段。

### 6.2 凍結前綴結構與四道防膨脹機制

```text
[凍結前綴區 — 嚴禁出現時間戳、sessionId、worktree 路徑或亂序 JSON 鍵]
  Block 1: System Prompt（角色規範、Code Mode 範例、輸出格式要求）
  Block 2: 固定 2 工具 Schema（search_tools + execute_code，以 BTreeMap 確定性序列化）
  Block 3: .workbee/RULES.md（≤ 1,500 tokens）＋ 共用 Repo 結構摘要（依 HEAD SHA 版本化）
────────────────────── Explicit Cache Breakpoint ──────────────────────
[動態尾部區 — Append-Only，會話期間絕不改寫歷史訊息]
  User #1: 本次任務規格（workId、profile、scopePaths、worktree、顯式注入的 skills、objective、acceptance）
  Turn 1..N: Assistant tool_call + 精簡後的 tool_result
```

1. **Prefix Hash Guard**：每回合送出前對凍結前綴算 `blake3`（格式 `blake3:<64-char-lowercase-hex>`），偵測 [靜默快取漂移](https://arxiv.org/html/2610.34817v2) 並記入 `cache.prefixDriftCount`。
2. **單回合輸出溢寫**：`execute_code` 回傳值超過 **6 KB** 即自動寫入暫存溢寫檔，僅回傳前 25 行預覽、總位元組數與暫存檔路徑。
3. **短命視窗與一次性壓縮**：上下文硬上限預設 **32,000 tokens**，超過 75%（24k）時僅觸發一次確定性壓縮，會話期間維持 Append-Only。
4. **Broker RAM-Only 只讀快取**：記憶體 LRU（上限 64 MB）以 `(repo_root, head_sha_or_mtime, tool_name, canonical_args_hash)` 快取 `search_tools`、`readFile`、`searchText` 與只讀 MCP 回應，完全不寫硬碟。

## 7. 本機 Resource Broker 與主機防爆控制

| 控制機制 | 預設值 | 實作方式 |
| :--- | :--- | :--- |
| LLM & MCP I/O 併發池 | `max_io_concurrency = 20` | `tokio::sync::Semaphore`，覆蓋遠端 API 串流與 QuickJS 執行 |
| 本機重執行併發池 | `max_exec_concurrency = 3`（或 `max(2, cpu_cores / 4)`） | 獨立 `tokio::sync::Semaphore`，覆蓋所有 `run_preset` 與大型 `rg` |
| 記憶體壓力閘門 | `min_free_ram_ratio = 0.20` | 每 2 秒透過 `sysinfo` 檢查可用記憶體；低於 20% 暫停核發 Exec permit 並記錄 `guardrails.ramThrottleMs` |

## 8. 儲存佈局、外接硬碟設定與系統碟零堆積策略

WorkBee 嚴格區分「執行期 IPC 目錄（`runtime_dir`）」與「資料目錄（`data_dir`）」。

### 8.1 `data_dir` 解析優先序（與 SmileWork 完全對齊）

1. 環境變數 `WORKBEE_DATA_DIR`
2. 設定檔 `~/.config/workbee/config.toml`（或由 `WORKBEE_CONFIG` 指定）內的 `storage.data_dir`
3. 預設回退路徑：`~/.workbee`

```toml
# ~/.config/workbee/config.toml（所有安全與資源天花板僅能由人類編輯此檔）
[limits]
max_io_concurrency = 20
max_exec_concurrency = 3
min_free_ram_ratio = 0.20
default_max_steps = 16
scout_max_steps = 10
default_timeout_secs = 180
max_context_tokens = 32000

[rules]
rules_file = ".workbee/RULES.md"
rules_max_tokens = 1500
fallback_agents_md = false
skill_dirs = ["~/.claude/skills", ".claude/skills"]
max_explicit_skills = 2

[storage]
# 所有會產生檔案的資料統一放這裡；可用環境變數 WORKBEE_DATA_DIR 覆寫
data_dir = "/Volumes/YourExternalDrive/WorkBeeData"

# 外接硬碟未掛載時的行為："fail"（預設，絕不偷建假目錄寫進系統碟）或 "fallback_tmp"
on_missing_data_dir = "fail"

# 共用編譯快取，防止每個 worktree 複製出數 GB 的 target/ 或 build/
share_build_caches = true

[storage.retention]
transcripts_mode = "failures_only"   # "failures_only" | "all" | "off"
transcripts_max_mb = 50
transcripts_max_days = 7
telemetry_max_mb = 10
telemetry_max_backups = 1            # 輪替檔 telemetry.jsonl.1，總量 <= 20 MB
stale_worktree_ttl_mins = 60
```

### 8.2 目錄配置與 Worktree 生命週期（配合 SmileWork `verify_run`）

| 目錄／檔案 | 位置 | 系統碟保護與清理行為 |
| :--- | :--- | :--- |
| `broker.sock`、`broker.lock` | 固定 `/tmp/workbee-<uid>/` | **不放外接碟**（避開 macOS Unix Socket 104-byte 路徑限制與 exFAT 不支援問題）；Broker 閒置退出自動刪除 |
| `worktrees/` | `<data_dir>/worktrees/<sessionId>/` | `scout`／`verifier` 不建 worktree。`editor` 預設 `keepWorktree = false`（回傳 diff／branch 後立刻 `git worktree remove --force`＋`prune`）；**若主代理傳入 `keepWorktree = true`（供 SmileWork `verify_run` 自動對準該 worktree 驗收並於 `work_complete` 記錄 `completed_commit`）**，則暫留於外接碟直到主代理呼叫 `workbee gc`／`bee_cancel(cleanupWorktrees: true)` 或超過 `stale_worktree_ttl_mins`（預設 60 分鐘）由 Broker 自動回收。所有 worktree 皆注入原專案 `CARGO_TARGET_DIR` 等共用快取環境變數 |
| `spills/` | `<data_dir>/spills/<sessionId>/` | 綁定 Rust `Drop` guard，會話結束或崩潰立刻刪除整個暫存資料夾 |
| `transcripts/` | `<data_dir>/transcripts/<sessionId>.jsonl` | 預設 `failures_only`，受 `transcripts_max_mb` 與 `transcripts_max_days` 雙重 GC 限制 |
| `telemetry.jsonl` | `<data_dir>/telemetry.jsonl` | 達 `telemetry_max_mb`（10 MB）時以原子 `rename` 輪替為 `telemetry.jsonl.1` 並重建新檔（改變 inode 供 SmileWork 增量匯入偵測）；支援 `workbee gc` 手動立即清理 |

> **macOS `/Volumes/` 防呆檢查**：若 `data_dir` 位於 `/Volumes/<VolumeName>/...`，WorkBee 啟動時必先透過 `statfs` 驗證 `/Volumes/<VolumeName>` 確實為獨立掛載點（`f_mntonname` 非 `/`）。若外接硬碟未插上，依 `on_missing_data_dir` 直接拒絕啟動或退回 `/tmp/workbee-ephemeral/`，**嚴禁在 `/Volumes/` 底下自動 `mkdir` 寫入系統碟**。

## 9. 跨平台打包、便捷安裝與客戶端掛載

WorkBee 以**零依賴單一執行檔**為發布單位，透過 GitHub Actions ＋ `cargo-dist` 自動編譯並簽發多平台預編譯檔與 SHA-256 校驗碼，支援：
- **macOS**：`aarch64-apple-darwin`（Apple Silicon）、`x86_64-apple-darwin`（Intel）
- **Linux**：`x86_64-unknown-linux-gnu`、`aarch64-unknown-linux-gnu`（及靜態 `musl` 版本，方便直接部署至獨立 Linux 主機）

### 9.1 四種便捷安裝方式

| 安裝途徑 | 指令 | 適用情境 |
| :--- | :--- | :--- |
| **Homebrew（macOS / Linuxbrew）** | `brew install <owner>/tap/workbee` | macOS 與 Linux 主力安裝與一鍵 `brew upgrade`（由 `cargo-dist` 自動同步 Tap Formula） |
| **一鍵 Shell Installer** | `curl --proto '=https' --tlsv1.2 -LsSf https://github.com/<owner>/workbee/releases/latest/download/workbee-installer.sh \| sh` | 乾淨的 Linux 伺服器或無 Homebrew 環境，直接裝進 `~/.local/bin/workbee` |
| **Cargo Binstall（免本機編譯）** | `cargo binstall workbee` | 已有 Rust 工具鏈但想秒裝預編譯 binary |
| **原始碼編譯安裝** | `cargo install --path crates/workbee-cli` | 本機開發與測試最新改動 |

### 9.2 初始化與各主機掛載範例

```sh
# 1. 初始化設定（將資料目錄指定到外接硬碟）
workbee init --data-dir /Volumes/YourExternalDrive/WorkBeeData

# 2. 環境健檢（驗證 sandbox-exec/landlock、git、rg 與外接碟掛載）
workbee doctor
```

**掛載方式一：T3 Code（ACP Agent）**
於 T3 Code ACP 設定新增自訂 Agent，將執行檔指向 `workbee`（無參數，走 ACP v1 stdio）。

**掛載方式二：Claude Code／OpenCode／Codex／Pi（主代理透過 MCP 派蜂群）**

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

## 10. 與 SmileWork v0.5 的共享資料契約

以下兩組 JSONL 契約為 WorkBee 與 SmileWork v0.5 之間的唯一檔案介面，欄位名稱與列舉值須嚴格一致。

### 10.1 `RunTelemetry` v1（`<data_dir>/telemetry.jsonl`）

- `runId` 格式：`wb_<ULID>`（全域唯一，供 SmileWork `INSERT OR IGNORE` 冪等匯入）
- `promptPrefixHash` 格式：`blake3:<64-char-lowercase-hex>`
- `stopReason` 規範列舉（嚴格限此 7 值）：`"completed" | "max_steps" | "timeout" | "loop_breaker" | "cancelled" | "policy_denied" | "failed"`

每次子會話結束，WorkBee 以單行 JSON 追加寫入 `<data_dir>/telemetry.jsonl`：

```json
{
  "schemaVersion": 1,
  "runId": "wb_01J...",
  "sessionId": "sess_01J...",
  "projectId": "proj_abc",
  "workId": "W-123",
  "projectRoot": "/path/to/repo",
  "worktreePath": "/Volumes/YourExternalDrive/WorkBeeData/worktrees/sess_01J...",
  "branchName": "workbee/W-123-sess_01J",
  "harness": "workbee",
  "harnessVersion": "0.1.0",
  "model": "hy4-flash",
  "profile": "editor",
  "promptPrefixHash": "blake3:9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08",
  "startedAt": "2026-12-05T05:00:00Z",
  "endedAt": "2026-12-05T05:00:42Z",
  "durationMs": 42150,
  "stopReason": "completed",
  "steps": 6,
  "maxSteps": 16,
  "tokens": {
    "input": 48200,
    "cacheRead": 44100,
    "cacheWrite": 2100,
    "output": 1350
  },
  "cache": {
    "hitRate": 0.9149,
    "prefixDriftCount": 0,
    "brokerReadCacheHits": 14,
    "brokerReadCacheMisses": 3
  },
  "codeMode": {
    "searchCalls": 1,
    "execCalls": 5,
    "preflightRejects": 1,
    "sandboxOomKills": 0,
    "sandboxTimeouts": 0,
    "hostCallsTotal": 18,
    "outputSpillCount": 1
  },
  "guardrails": {
    "policyDenies": 0,
    "loopBreakerTrips": 0,
    "compactionCount": 0,
    "execQueueWaitMs": 820,
    "ramThrottleMs": 0
  }
}
```

### 10.2 WorkBee Transcript JSONL v1（`<data_dir>/transcripts/<sessionId>.jsonl`）

當 `transcripts_mode` 為 `"all"`，或 `"failures_only"` 且 `stopReason != "completed"` 時，WorkBee 將該次會話記錄為 `<data_dir>/transcripts/<sessionId>.jsonl`，每行格式如下（直接對應 SmileWork `src/transcripts/adapters/workbee.ts` 的 `ParsedEntry`）：

```json
{"schemaVersion":1,"ts":"2026-12-05T05:00:05Z","sessionId":"sess_01J...","runId":"wb_01J...","workId":"W-123","step":1,"role":"assistant","toolName":"execute_code","content":"const hits = await tools.searchText({ query: 'foo' }); return hits;"}
```

- `role` 列舉：`"system" | "user" | "assistant" | "tool"`
- `toolName`：僅在工具呼叫或工具回傳行出現，其餘省略或為 `null`

## 11. 驗收標準與自動化測試矩陣

1. **雙協議入口測試**：驗證 ACP v1（`initialize` → `session/new` → `session/prompt` → `session/cancel`）與 `workbee mcp`（`bee_spawn` → `bee_status` → `bee_cancel`）共用同一 Broker 無衝突，且確認 MCP 無法突破 `config.toml` 安全上限。
2. **沙箱與權限逃逸測試**：測試 `../`、symlink 跳脫、`scout` 寫入阻擋、斷網與 `-pgid` 孤兒進程零殘留。
3. **Code Mode 極限測試**：測試 `while(true){}`、16 MB OOM、`max_host_calls` 熔斷與 Pre-flight 攔截。
4. **快取、規則與儲存防呆測試**：驗證 `.workbee/RULES.md` 鎖進前綴且 `promptPrefixHash` 跨 5 路會話 100% 一致、顯式 `skills` 不破壞前綴、外接碟未掛載時絕不建立 `/Volumes/` 假目錄、`keepWorktree: false` 結案立即清除與 `keepWorktree: true` 逾時 GC 回收、以及 `telemetry.jsonl` 達上限原子輪替為 `.1`。
5. **跨平台打包與 20 路蜂群壓測**：驗證 `cargo-dist` 產出 macOS／Linux 預編譯檔與 Homebrew Formula；同時啟動 20 個 `workbee` shim 驗證 Broker lockfile 無競態且本機重命令併發數嚴格 ≤ `max_exec_concurrency`。
