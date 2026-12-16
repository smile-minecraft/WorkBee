<div align="center">
  <img src="assets/workbee-color.svg" alt="WorkBee Logo" width="120" height="120" />
  <h1>WorkBee</h1>
  <p><strong>フェイルクローズ OS サンドボックス、QuickJS Code Mode、KV キャッシュ統制を備えた単一バイナリの Rust 製 ACP/MCP サブエージェントスワーム基盤。</strong></p>
  <p>
    <a href="https://github.com/smile-minecraft/WorkBee/releases/latest"><img src="https://img.shields.io/github/v/release/smile-minecraft/WorkBee" alt="Latest Release" /></a>
    <a href="https://github.com/smile-minecraft/WorkBee/actions/workflows/ci.yml"><img src="https://github.com/smile-minecraft/WorkBee/actions/workflows/ci.yml/badge.svg" alt="CI" /></a>
    <a href="#ライセンス"><img src="https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg" alt="License: MIT OR Apache-2.0" /></a>
    <a href="https://www.rust-lang.org/"><img src="https://img.shields.io/badge/Rust-1.95%2B-orange.svg" alt="Rust 1.95+" /></a>
    <a href="llms.txt"><img src="https://img.shields.io/badge/llms.txt-ready-10b981.svg" alt="llms.txt" /></a>
  </p>
  <p>
    <a href="README.md">English</a> | <a href="README.zh-TW.md">繁體中文</a> | <a href="README.zh-CN.md">简体中文</a> | 日本語 | <a href="README.ko.md">한국어</a>
  </p>
  <p>
    <a href="#アーキテクチャ">アーキテクチャ</a> ·
    <a href="#ワーカーモードと安全境界">ワーカーモード</a> ·
    <a href="#クイックスタート">クイックスタート</a> ·
    <a href="#workbee-の接続設定">ACP と MCP</a> ·
    <a href="#設定">設定</a> ·
    <a href="docs/integration.md">統合ガイド</a>
  </p>
</div>

WorkBee は **Claude Code**、**Codex CLI**、**Cursor**、**OpenCode**、**Pi**、**Antigravity**、**T3 Code** などのメイン AI コーディングエージェント配下で動作する並列ワーカー層であり、単独で対話するチャットエージェントではありません。単一の Rust バイナリで **ACP v1 エージェント**と **Orchestrator MCP サーバー**を兼ね、フェイルクローズな OS サンドボックス内で高速モデルを実行し、決定的な KV キャッシュ統制、ホスト資源上限、システムディスクへの不要な書き込み防止を実現します。

## 主な特徴

- **単一バイナリで 2 つのプロトコルに対応**: 1 つの `workbee` バイナリだけで、stdio 経由の ACP v1 エージェント（`workbee`）、Orchestrator MCP サーバー（`workbee mcp`）、および共有ローカル Unix Domain Socket ブローカー（`workbee --broker`）を必要時に自己再実行で提供します。
- **単一汎用 Worker + `readOnly` スイッチ**: 従来の 3 ロール（`scout` / `verifier` / `editor`）構成を、真偽値 `readOnly` スイッチと直交パラメータ（`budget`、`allowPublishPr`、`scopePaths`）で制御する単一の汎用ワーカーへ統合し、コマンド許可リストも `[presets].allow` へ一本化しました（旧 `profile` 設定やフラグとの後方互換も維持）。
- **フェイルクローズな OS サンドボックス**: macOS Seatbelt（`.sb`）および Linux Landlock/`rlimit` による隔離、`process_group(0)` によるプロセスツリー一括クリーンアップ、正規化パスと `scopePaths` 境界チェックを備えます（`readOnly: true` ではリポジトリを読み取り専用にロックし、`session_tmp_dir` のみ書き込みを許可、worktree 作成と `tools.publishPr` を禁止します）。
- **組み込み Code Mode サンドボックス**: モデルには固定の 2 ツール（`search_tools` と `execute_code`）のみを公開し、バックエンドの `rquickjs`（QuickJS-NG）で事前検証、64 MiB／60 秒／64 ホスト呼び出し上限、出力スピル、**21** 個の組み込みホストツールを提供します（`readOnly: true` は **14** 個、`readOnly: false` かつ `allowPublishPr: true` は **21** 個、`allowPublishPr: false` は **20** 個）。
- **自律的な編集・検証・PR 公開ループ**: `readOnly: false` のワーカーは隔離された worktree、再利用されたリンク worktree、またはインプレースで動作し、ファイルの作成・編集・パッチ適用・復元・移動・削除（`tools.writeFile`、`tools.editFile`、`tools.applyPatch`、`tools.gitRestore`、`tools.moveFile`、`tools.deleteFile`）、スピル結果の検索・範囲取得（`tools.readSpill`）、構造化診断（`tools.diagnostics`）を実行し、スコープ・保護ブランチ・機密パス・コミットメッセージ検査のもと `tools.publishPr` で commit、push、PR 作成まで完結できます。
- **KV キャッシュ統制とスマートコンパクション**: 全モード共通の凍結プレフィックス（`Block 1` + `Block 1b` + `Block 2` + `Block 3`、`.workbee/RULES.md` は 1,500 トークン上限）から単一の `blake3` `prefix_hash` を生成し、`User #1` を共有度の高い順に配置。4 ブレークポイント予算内でローリングおよび `[CONTEXT_HANDOFF]` の `cache_control` マーカーを設定し、`[compaction].min_prune_reclaim_tokens`（`4096`）未満の小規模プルーニングを遅延させ、LLM 要約時は `tools` を維持したまま `tool_choice: "none"` を送信し、Anthropic の `LlmUsage.input` も総入力トークン数へ正規化します。
- **ホスト保護と有界ストレージ**: I/O（`max_io_concurrency = 32`）と重いローカル実行（`max_exec_concurrency = 8`）のプールを分離し、メモリ逼迫時は `min_free_ram_ratio = 0.20` でスロットリング。macOS の `/Volumes/` マウント検証や `workbee gc` による自動回収も行います。

## アーキテクチャ

### 1. デュアルプロトコルと共有ブローカー構成

ACP v1 stdio、Orchestrator MCP、CLI のすべてのフロントエンドが `broker.lock` による調停を経て単一のローカル Unix Domain Socket デーモン（`workbee --broker`）に接続し、ホスト全体の並列数、メモリ圧ゲート、読み取り専用 RAM キャッシュを一元管理します。

```mermaid
flowchart TB
    subgraph Callers["メインエージェントとオペレーター"]
        ACPClient["T3 Code / ACP クライアント"]
        MCPClient["Claude Code / Codex / Cursor / OpenCode / Pi"]
        CLI["ターミナル操作（workbee run / status / ps）"]
    end

    subgraph Entrypoints["単一バイナリ（workbee）"]
        ACP["workbee（ACP v1 stdio）"]
        MCP["workbee mcp（固定 4 ツール）"]
        CMD["CLI サブコマンド"]
    end

    subgraph Broker["共有ローカルブローカー（workbee --broker · UDS + broker.lock）"]
        Pools["二重セマフォ（I/O <= 32 · Exec <= 8）"]
        RAM["メモリ圧ゲート（min_free_ram_ratio = 0.20）"]
        Cache["RAM 専用読み取りキャッシュ"]
        WT["Git Worktree & GC 管理"]
    end

    subgraph Runtime["汎用ワーカーと外部サービス"]
        Bees["単一汎用 Worker（readOnly: true | false）"]
        LLM["LLM エンドポイント（Magpie / Ollama / OpenAI / Anthropic / Gemini）"]
        Storage["有界データディレクトリ（telemetry.jsonl · transcripts · spills · worktrees）"]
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

### 2. 単一ワーカーの Code Mode とフェイルクローズ・サンドボックス

各ワーカーはモード非依存の凍結プロンプトプレフィックス（`Block 1 + Block 1b + Block 2 + Block 3`）を共有して高い KV キャッシュヒット率を維持し、モデル側には `search_tools` と `execute_code` のみを提示します。JavaScript は組み込みの QuickJS-NG（`rquickjs`）で実行され、`readOnly`、正規化 `scopePaths`、OS サンドボックスに守られたホストブリッジを介してツールを呼び出します。

```mermaid
flowchart LR
    Prefix["凍結プロンプトプレフィックス（Block 1 + Block 1b + Block 2 + Block 3 · blake3 ハッシュ監視）"]
    Model["高速 LLM ループ（search_tools + execute_code · ローリング cache_control）"]
    Breaker["ループブレーカー（同一エラー連続時に停止）"]
    JS["rquickjs Code Mode（事前検証 · 64 MiB · 60s · 64 回呼び出し · 出力スピル）"]
    Bridge["ホストツールブリッジ（readOnly: true 14 · readOnly: false 21 · PR なし 20）"]
    Sandbox["フェイルクローズ OS サンドボックス（macOS Seatbelt .sb / Linux Landlock + rlimit · process_group(0) · scopePaths）"]

    Prefix --> Model
    Model --> JS
    Model -. "連続失敗" .-> Breaker
    JS --> Bridge
    Bridge --> Sandbox
    Sandbox -- "有界出力 / spill 参照" --> JS
    JS -- "ステップ結果" --> Model
```

### 3. 並列スワームと自律ワーカーのライフサイクル

メインエージェントは `bee_spawn`（または ACP セッション）で互いに干渉しないタスクを並列投入します。`readOnly: true` ワーカーは worktree を作らず読み取り専用サンドボックスで `cwd` を調査・診断し、`readOnly: false` ワーカーは隔離された Git worktree で対象ファイルを編集・検証し、必要に応じて PR を作成したうえでメインエージェントがレビュー・マージします。

```mermaid
sequenceDiagram
    participant Orchestrator as メインエージェント
    participant Broker as WorkBee ブローカー
    participant RO as 読み取り専用ワーカー（readOnly: true）
    participant RW as 読み書きワーカー（readOnly: false）
    participant GitHub as リモート Git / PR

    Orchestrator->>Broker: bee_spawn（並列バッチ + readOnly + 非重複 scopePaths）
    Broker->>RO: I/O 許可を割り当て（RO リポジトリ + session_tmp_dir、worktree なし）
    Broker->>RW: 隔離 Git worktree と exec 許可を割り当て
    RO-->>Broker: 調査結果／診断サマリーを返却
    RW->>RW: OS サンドボックス内で対象ファイル編集と runPreset / diagnostics を実行
    opt allowPublishPr 有効時
        RW->>GitHub: tools.publishPr（スコープ・ブランチ・機密検査後に push & PR 作成）
    end
    RW-->>Broker: changedFiles、presetRuns、worktree、ブランチを返却
    Orchestrator->>Broker: bee_status（batchId）
    Broker-->>Orchestrator: コンパクト集計 + ペアごとの mergeConflicts ドライラン結果
    Orchestrator->>GitHub: 独立レビュー後に PR をマージ
```

## ワーカーモードと安全境界

WorkBee は**単一の汎用 Worker** を真偽値 `readOnly` スイッチと 3 つの直交パラメータ（`budget`、`allowPublishPr`、`scopePaths`）で制御します。

| モード | デフォルト経路 | ファイルシステム権限 | 組み込みツール数 | コマンド実行 | Git Worktree | `tools.publishPr` | 外部ネットワーク | 主な用途 |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| `readOnly: true` | ACP（`[acp].default_read_only = true`） | 読み取り専用リポジトリ（`session_tmp_dir` のみ書き込み可、機密パス保護） | **14**（読み取り・検索・Git 閲覧 12 + `runPreset` + `diagnostics`） | 統一 `[presets].allow`（書き込み系 git プリセットは拒否） | なし | 常に無効 | デフォルト遮断（macOS は `allow_loopback` 設定可） | コードベース把握、シンボル検索、差分レビュー、テスト／リンター実行 |
| `readOnly: false` | MCP `bee_spawn`（`readOnly` 既定値 `false`） | 読み書き（`scopePaths` 内に厳格限定） | **21**（`14` + 書き込み系 `6` + `publishPr`；`allowPublishPr` 無効時は **20**） | 統一 `[presets].allow` | 隔離、リンク再利用、またはインプレース | オプション（`[permissions]` と `allowPublishPr` で制御） | サンドボックス内は遮断；`publishPr` のみブローカー経由で接続 | 並列機能実装、リファクタリング、バグ修正 |

**組み込みホストツール（全 21 種）** — 凍結プロンプトプレフィックスの Block 1b にはモードに関係なくすべてのシグネチャが同一形式で埋め込まれるため、スワーム全体で 1 つの KV キャッシュプレフィックスハッシュを共有します（詳細は [Code Mode Host Tools](docs/integration.md#code-mode-host-tools) を参照）。

- **全ワーカー共通（`readOnly: true` および `readOnly: false` — 14 種）**: `readFile`、`readFiles`、`searchText`、`getOutline`、`findSymbols`、`listFiles`、`readSkill`、`readSpill`（行範囲・`tailLines`・リテラル／正規表現のコンテキスト付き `query` 検索）、`gitStatus`、`gitDiff`、`gitLog`、`gitShow`（指定 `rev` のコミット差分またはファイル内容の読み取り専用参照）、`runPreset`（統一 `[presets].allow`）、`diagnostics`（OS サンドボックス内で `[presets].allow` 経由で `cargo` / `tsc` / `ruff` / `mypy` / `go` / `eslint` / `biome` / `gradle` / `mvn` / `swift` を実行）。
- **書き込み有効時のみ（`readOnly: false` — +7 種、`publishPr` 無効時は +6 種）**: `gitRestore`（`scopePaths` 内の単一ファイルを履歴 blob から安全にアトミック復元）、`applyPatch`、`editFile`、`writeFile`、`deleteFile`、`moveFile`、`publishPr`（`allowPublishPr` が `true` の場合のみ）。

> **後方互換性**: 旧 `profile` 指定（`scout` / `verifier` / `editor`）、`[presets].scout|verifier|editor`、`[acp].default_profile|max_profile`、`[limits].scout_max_steps`、`[llm.profiles.*]`、および CLI の `--default-profile` / `--max-profile` / `--profile` は非推奨警告を出しつつ引き続き動作します（`scout` / `verifier` → `readOnly: true`、`editor` → `readOnly: false`）。同一リクエスト内で `readOnly` と `profile` に矛盾する値を指定すると明確なバリデーションエラーになります。

## クイックスタート

### AI エージェントに WorkBee をインストールさせる

すでに **Claude Code**、**Codex CLI**、**Cursor**、**OpenCode**、**Antigravity**、**T3 Code** をお使いの場合は、次のプロンプトを貼り付けるだけで、OS 判定・バイナリ導入・Magpie や既存 LLM の接続・`doctor` 検証・エージェント登録まで自動で進められます。

````text
https://raw.githubusercontent.com/smile-minecraft/WorkBee/main/docs/agent-install.md の手順に従って、このマシンに WorkBee をインストール・設定してください：
1. OS（macOS、Linux、または Windows WSL2。WSL1 の場合はブロックしてアップグレード手順を案内）を検出し、`workbee` をインストールする（macOS は Homebrew、Linux は shell installer、Windows は `install-wsl.ps1`）。
2. まず Magpie（`magpie status` / `127.0.0.1:3425`）を確認し、存在する場合は `magpie-agent-workbee`（`magpie plugin add npm:magpie-agent-workbee` またはローカルチェックアウトの `./integrations/magpie-agent-workbee`）を導入して Magpie モデルまたは `group/*` ルートを割り当てる。無い場合は Ollama/LM Studio 向けに `workbee init -y --json` を実行するか、エンドポイントと環境変数名／鍵ファイルパスを私に尋ねる（平文 API キーを読み取ったり表示したり、許可なく `sudo` を実行したりしないこと）。
3. `workbee doctor --json` で検証し、メインエージェント設定を変更する前に同意を得たうえで `workbee connect --write --install-skill`（Windows では `workbee connect --wsl` の JSON を表示）を実行し、最後に `workbee run --read-only --json "Summarize this repository in 3 bullets"` でスモークテストを行う。
````

詳細な仕様と安全ルールは [docs/agent-install.md](docs/agent-install.md) を参照してください。

### インストール

WorkBee は [GitHub Releases](https://github.com/smile-minecraft/WorkBee/releases/latest) にて macOS（`aarch64-apple-darwin`、`x86_64-apple-darwin`）および Linux（`x86_64-unknown-linux-gnu`、`aarch64-unknown-linux-gnu`、`x86_64-unknown-linux-musl`、`aarch64-unknown-linux-musl`）向けビルド済みバイナリ、`workbee-installer.sh`、`workbee.rb`、`install-wsl.ps1`（`v0.3.1+`）、`sha256.sum` を公開しています。Homebrew Tap [`smile-minecraft/homebrew-tap`](https://github.com/smile-minecraft/homebrew-tap) は `macOS arm64` 実機で検証済みであり、CI の `installer-smoke`（`ubuntu-latest`）が Linux tarball とインストーラーを、`windows-check` と `magpie-plugin-test` が関連スクリプトとプラグインを自動検証します。

| 導入方法 | コマンド | 向いている用途 |
| :--- | :--- | :--- |
| Homebrew（macOS / Linuxbrew） | `brew install smile-minecraft/tap/workbee` | 日常的な導入および `brew upgrade workbee` での更新 |
| Shell インストーラー（macOS / Linux） | `curl --proto '=https' --tlsv1.2 -LsSf https://github.com/smile-minecraft/WorkBee/releases/latest/download/workbee-installer.sh \| sh` | Homebrew を使わない Linux／macOS 環境；`$CARGO_HOME/bin`（`~/.cargo/bin`）に配置、更新時は再実行 |
| Windows 10/11（WSL2） | `irm https://github.com/smile-minecraft/WorkBee/releases/latest/download/install-wsl.ps1 \| iex` | WSL2 向けワンステップ PowerShell 導入（`v0.3.1+`、またはリポジトリ内の `.\scripts\install-wsl.ps1`） |
| Cargo binstall（`v0.3.1+`） | `cargo binstall workbee` | `cargo-binstall` 経由でのビルド済み `.tar.gz` 導入 |
| ソースからビルド | `cargo install --path crates/workbee-cli` | ローカルリポジトリからのビルド（Rust `>= 1.95` が必要） |

> リリース成果物は `dist-workspace.toml` を元に `cargo-dist`（`0.34.0`）が `.github/workflows/release.yml` で生成しています。単一バイナリ契約を保つため `install-updater` は無効化されており、更新は `brew upgrade workbee` または `workbee-installer.sh` の再実行で行います。

### ステップ 1 — `workbee init`（または Magpie）で設定する

```sh
workbee init                      # 対話端末：Magpie、Ollama、LM Studio を自動検出後に案内
workbee init --preset local       # ローカル Ollama / LM Studio モデル（API キー不要）
workbee init -y --preset cloud \
  --llm-base-url https://api.example.com/v1 --llm-model fast-coder --llm-api-key-env MY_LLM_KEY
workbee doctor --json
```

`workbee init` は `~/.config/workbee/config.toml`（または `$WORKBEE_CONFIG`）へ統一された `[llm]` と `[presets].allow` を書き込み、データディレクトリ（既定は `~/.workbee`、`WORKBEE_DATA_DIR` / `--data-dir` で変更可；macOS の `/Volumes/...` パスは実マウント先を事前検証してシステムディスクへの誤書き込みを防止）を準備します。ローカルの **Magpie** ゲートウェイ（`127.0.0.1:3425/v1` または `WORKBEE_MAGPIE_URL`）を Ollama・LM Studio より先に検出し、モデルと `group/*` ルートグループを区別して表示。環境変数内の一般的な API キー変数についても「変数名のみ」を確認し、平文の値は一切読み書きしません。プリセットは `local`、`cloud`、`custom` を提供し（旧 `per-role` も後方互換で動作し非推奨警告を出力）、非対話実行（`-y`）では `--llm-protocol`、`--llm-api-key-file`、`--json` が利用できます。書き込み前には最小ワーカーで実際の `execute_code` ラウンドトリップ（`--skip-smoke-test` で省略可）をスモークテストし、最後に `workbee doctor` で OS（WSL1 はブロック）、サンドボックス、`git`、`rg`、`config.toml`（非推奨設定の検出含む）、LLM エンドポイント（`--offline` でオフライン警告へ緩和）、ブローカー状態を確認できます。

### Magpie エージェントプラグイン（`magpie-agent-workbee`）

[Magpie](https://usemagpie.ai) 経由でモデルをルーティングする場合、依存関係ゼロのプラグイン [`integrations/magpie-agent-workbee/`](integrations/magpie-agent-workbee/README.md) を利用できます。

```sh
magpie plugin add npm:magpie-agent-workbee            # npm から導入
magpie plugin add ./integrations/magpie-agent-workbee   # ローカルリポジトリから導入
magpie workbee group/default                          # または Magpie の Agents 画面から選択
magpie workbee disconnect                             # config.toml をバイト単位で復元
```

- **インプレース TOML 同期とマスク保護**: Magpie は `llm.base_url`、`llm.protocol`（`openai_chat`）、`llm.model`、`llm.api_key` を `~/.config/workbee/config.toml` に直接書き込み（常駐ブリッジや `magpie.key` は不要）、切断時はバイト単位で復元します。`api_key` は `Debug`、`config show`、`doctor`、ログ内でマスクされます（`WORKBEE_LLM_API_KEY` が常に優先）。`config.toml` は `0600` で保護してください。
- **Magpie Library 同期（`~/.config/workbee/managed/`）**: `managed/AGENTS.md`（マーカー行を除去して凍結システムプロンプトへ追加）、`managed/skills/`（`[rules] skill_dirs` の先頭へシンボリックリンク追加）、`managed/mcp.json`（stdio および streamable HTTP サーバー）を同期します。ハイフンを含むサーバー名は自動正規化（例：`mc-asset` → `mc_asset`）され、既定では `read_only` / `verification` のみ公開し `mutating` を遮断します。書き込み有効ワーカー（`readOnly: false`）に許可する場合は `config.toml` に `[mcp.policy.<name>]`（`editor_allow_all = true` または `editor_allow = [...]`）を記述してください。
- **セッションヘッダーとブローカー再起動**: WorkBee は `User-Agent: workbee/<version>` および各ワーカー補完リクエストへの `X-Magpie-Session: <sessionId>` を付与します。Magpie で変更した後は稼働中ワーカーがない状態で `workbee broker restart` を実行してください。
- **0.3.x からのアップグレード**: 必ず `0.3.x` の状態で `magpie workbee disconnect` を実行して `magpie.key` を削除し、`workbee config validate` が通ることを確認してから `0.4.0+` へ更新してください。詳細は [Magpie 統合セクション](docs/integration.md#magpie-agent-plugin-magpie-agent-workbee) をご覧ください。

### ステップ 2 — `workbee connect` でメインエージェントを接続する

```sh
workbee connect                        # プレビューのみ（ファイル変更なし）
workbee connect --write --install-skill
workbee connect --wsl                  # WSL2 内で実行：Windows 側 MCP/ACP ブリッジ JSON を出力
workbee connect --remove               # 追加した設定を取り消す
```

`workbee connect` は Claude Code、Codex CLI、Cursor を検出し、設定ファイル（`~/.claude.json`、`~/.codex/config.toml`、`~/.cursor/mcp.json`）への追加内容をプレビューします（Gemini CLI、OpenCode、Pi、VS Code には手動用スニペットを表示）。`--write` を付けた場合のみ `.bak` バックアップ作成のうえで `workbee` エントリーを追加し、`--install-skill` で `workbee-swarm` スキルを導入します。Windows + WSL2 環境では `workbee connect --wsl [<DISTRO>]` が絶対パス指定の `wsl.exe` ブリッジ JSON を出力します（`bash -lc` は使用しません）。

### ステップ 3 — 初めての swarm を実行する

メインエージェントは 4 つのオーケストレーターツール（`bee_spawn`、`bee_status`、`bee_cancel`、`bee_broker_info`）を利用できます。単一汎用 Worker による 3 つの実践パターン：

1. **未知のリポジトリを並列調査**: `readOnly: true` ワーカー 3 体を 1 バッチで起動（「エントリーポイント調査」「テスト構成調査」「ビルド／設定調査」）し、完了後に統合する。
2. **複数モジュールを並列修正**: `readOnly: false` ワーカー（`bee_spawn` の既定値）をモジュールごとに非重複の `scopePaths` と独立 worktree で起動し、差分と `presetRuns` を確認してマージする。
3. **1 つの差分を多角的にレビュー**: 同一差分に対して `readOnly: true` ワーカーを並列起動し、`diagnostics` と異なる観点（正確性・セキュリティ・テスト）で検証させたうえで総合判断する。

ターミナルから単発実行する場合は `workbee run --read-only "Summarize this repository"`（書き込み許可時は `--read-only` なし）を使います。

### 運用コマンド

| コマンド | 内容 |
| :--- | :--- |
| `workbee status` | **broker → caller → work item → bee** の対話式 TUI ツリー。呼び出し元、pid、`workId`/`projectId`、モード、状態、ステップ数、トークン数、プロンプトを表示。`--text`、`--mermaid`、`--html [PATH] [--open]`、`--json` 出力に対応（ブローカーを自動起動しません）。 |
| `workbee ps [-a] [--json]` | ワーカー一覧をテーブル表示。 |
| `workbee run "<task>" [--read-only --keep-worktree --scope 'src/**' --work-id W-1]` | ターミナルからワーカーを 1 体実行し、ステップを stderr へ流して結果を出力（`-` で標準入力から読込）。Ctrl-C でキャンセル。 |
| `workbee cancel <session>... [--cleanup]` | 実行中のワーカーをキャンセル。 |
| `workbee logs [-n 100] [-f]` | `<data_dir>/logs/broker.log` を表示（`[broker] log_max_mb` でローテーション）。 |
| `workbee broker status\|start\|stop\|restart [--force]` | 共有デーモンの状態確認・制御。稼働中ワーカーがある場合の `stop` は `--force` が必要。`restart` で `config.toml` を再読込。 |
| `workbee config show\|path\|validate` | 有効設定、環境変数上書き、設定フィンガープリントを表示。`validate` は未知のキーを拒否。 |
| `workbee worktrees list\|diff <session>\|drop <session>` | `readOnly: false` ワーカーが保持した worktree の確認・削除（`diff` は未追跡ファイルも含む）。 |
| `workbee transcripts list\|show <session> [--full]` | 保存済みセッショントランスクリプトを表示。 |
| `workbee inspect <session> [--json]` | 1 セッションのステップごとのトークン、キャッシュヒット、ツール遅延、スピルを分析。 |
| `workbee usage [--days 7] [--json]` | `telemetry.jsonl` から日別・モデル別のトークンと推定コスト（`[llm.pricing]` 設定時）を集計。 |
| `workbee bench [--model M] [--read-only] [--cases ...] [--json]` | 隔離されたフィクスチャリポジトリ上で Code Mode・探索・編集・遵守ルールをベンチマーク評価。 |
| `workbee init [--preset local\|cloud\|custom] [--llm-protocol P] [--llm-api-key-file PATH] [--skip-smoke-test] [--json] [-y]` | 初期設定（ステップ 1）：Magpie/Ollama/LM Studio 検出、`execute_code` スモークテスト後に `config.toml` を生成。 |
| `workbee connect [--write] [--remove] [--install-skill] [--wsl [<DISTRO>]]` | 接続設定（ステップ 2）：MCP 設定のプレビュー／反映／削除、または WSL2 ブリッジ JSON の出力。 |
| `workbee doctor [--json] [--offline]` | 環境診断（ステップ 1）：Magpie 接続性および非推奨設定キーの警告を含む。 |
| `workbee gc [--dry-run] [--json]` | 期限切れ worktree、残存スピル、古いトランスクリプトを回収（稼働中ブローカー所有分は保護）。 |
| `workbee completions <bash\|zsh\|fish\|…>` | シェル補完スクリプトを出力。 |
| `workbee` / `workbee mcp` / `workbee --broker` | ACP v1 stdio エージェント（既定）、Orchestrator MCP サーバー、ブローカーデーモン。 |

## WorkBee の接続設定

### T3 Code（ACP エージェント）

T3 Code は ACP v1 stdio 経由で通信します。カスタムエージェントとして `workbee` を登録してください（汎用セッションを既定で書き込み可能にする場合は `--default-read-only=false`、読み取り専用に固定する場合は `--require-read-only` を指定）：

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

エージェントは `agentInfo { name: "workbee", version }` を返し、汎用 ACP クライアントでは既定でフェイルクローズな `readOnly = true`（`[acp].default_read_only = true`）で起動します。`readOnly = false` に切り替えた場合は既定の `scope_to_cwd = true`、`keep_worktree = true`、`reuse_linked_worktree = true` に従って `scopePaths` と OS サンドボックス内で安全に動作し、`session/update` のストリーミングや即時 `session/cancel` に対応します。`[acp]` の起動既定値（`default_read_only`、`require_read_only`、`scope_to_cwd`、`keep_worktree`、`reuse_linked_worktree`）は対応する CLI フラグや環境変数で上書き可能で、`session/set_config_option` による `readOnly`・`budget`（`quick` / `standard` / `deep`）・`allowPublishPr` の切り替えや、独立行の `<!-- workbee: {...} -->` ディレクティブによる追跡情報付与・`scopePaths` 狭小化にも対応しています。書き込みターンの最後には保持された worktree、ブランチ、コミット、変更ファイルの一覧をプレーンテキストで報告します。`_meta.workbee` は `readOnly`（および非推奨の `profile`）、`scopePaths`、`model`、`projectId`、`workId`、`tags`、`skills`、`useWorktree`、`keepWorktree`、`branchName`、`maxSteps`、`maxContextTokens`、`timeoutSecs`、`allowPublishPr` を受け付け、`config.toml` の上限でクランプされた項目を `_meta.telemetry.clampedFields` に記録します。

静的／動的 ACP 登録例、Prompt Cache 最適化の詳細、ディレクティブ制約、ACP／MCP の使い分けは [統合ガイド](docs/integration.md) を参照してください。

### Claude Code / OpenCode / Codex / Pi（Orchestrator MCP）

オーケストレーターは 4 つの MCP ツール（`bee_spawn`、`bee_status`、`bee_cancel`、`bee_broker_info`）でスワームを制御します。`bee_spawn` の各タスクは `readOnly`（既定値 `false` で読み書き可、`true` で読み取り専用探索＋`diagnostics`）と `allowPublishPr`（省略時は `false` で統合をオーケストレーター側に委譲、`true` 指定時のみワーカー自身が PR を公開）を指定できます（`[permissions] allow_publish_pr = false` で全トランスポート一括無効化も可能）。完了回収時は `bee_status` に `batchId` を渡すとブローカー算出済みの `changedFiles`、`presetRuns`、`stopDetail`、ペアごとの `mergeConflicts` ドライランを含むコンパクト集計を返し、`outputSchema` を指定すると最終応答が JSON Schema 検証済みの `structuredOutput` になります。`workbee mcp` の設定例：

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

MCP サーフェスはこの 4 ツールに厳格固定されており、`config.toml` の改変やサンドボックス緩和、外部ネットワーク開放を行う手段はありません。

### 1 つのブローカーを共有する

ACP と MCP を問わず、同一ランタイムディレクトリ（既定 `/tmp/workbee-<uid>`、`WORKBEE_RUNTIME_DIR` で変更可）上の全クライアントは 1 つのデーモンを共有します。`broker.lock` による調停により 20 個のクライアントが同時に起動しても立ち上がるブローカーは **1 つ**だけであり、両プロトコルは干渉せず並行動作します。明示的な `workbee --broker` 起動は事前ウォームアップやプロセス監視時のみ必要です。

### 単体利用と外部トラッカー連携

WorkBee は外部データベースに依存せず単体で完結します。SmileWork などの外部トラッカーは**片方向のみ**で連携し、呼び出し側が渡した `workId`、`projectId`、`tags` と確定済み `completedCommit` を WorkBee が `<data_dir>/telemetry.jsonl`（`schemaVersion: 1`）、`bee_status`、`_meta.telemetry` へそのまま出力し、外部側が `telemetry.jsonl` を読み取り専用で取り込みます。詳細は [統合ガイド](docs/integration.md) をご覧ください。

## 設定

すべての設定は `config.toml`（`~/.config/workbee/config.toml` または `$WORKBEE_CONFIG`）に集約され、未知のキーは厳格に拒否されます。環境変数でのプロセス単位の上書きにも対応しており、`workbee config show` で有効値と設定フィンガープリントを確認できます。

```toml
[llm]
base_url = "http://127.0.0.1:4000/v1"   # OpenAI 互換エンドポイント；未設定時は runner_unavailable
model = "fast-coder"
api_key_env = "MY_LLM_KEY"              # または api_key_file / api_key_command
max_retries = 2                         # 通信エラー、408/409/429、5xx 時に Retry-After を尊重して再試行
stream_idle_timeout_secs = 120
cache_control_mode = "auto"             # "auto" | "anthropic_ephemeral" | "off"

[llm.pricing]                           # 任意：100 万トークンあたり USD 単価（workbee usage 用）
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
default_max_steps = 128                 # 全ワーカー共通のステップ上限（0 または "unlimited" で無制限）
daily_token_budget = 5_000_000          # 任意：1 日のトークン受け入れ上限

[compaction]
min_prune_reclaim_tokens = 4096         # 回収見込みがこの値未満なら Layer 1 プルーニングを遅延（0 で毎ターン実行）

[broker]
idle_timeout_secs = 300                 # 0 で常駐維持
log_level = "info"
log_max_mb = 5

[acp]
default_read_only = true                # 汎用 ACP クライアントのフェイルクローズ既定値
require_read_only = false               # true で ACP プロセス全体を読み取り専用に固定
carry_turns = 3                         # 後続ターンへ引き継ぐ過去ターン数（0 で各ターン独立）
```

- **単一デーモン・単一設定**: `config.toml` を編集した後は `workbee broker restart` でブローカーへ反映してください。
- `WORKBEE_LLM_BASE_URL` / `WORKBEE_LLM_MODEL` で `[llm]` を、`WORKBEE_DATA_DIR` で `storage.data_dir` を、`WORKBEE_RUNTIME_DIR` で `broker.sock` / `broker.lock` の場所を上書きできます。
- `WORKBEE_DEFAULT_READ_ONLY`、`WORKBEE_REQUIRE_READ_ONLY`、`WORKBEE_SCOPE_TO_CWD`、`WORKBEE_KEEP_WORKTREE`、`WORKBEE_REUSE_LINKED_WORKTREE` は `[acp]` の各設定を上書きします（旧 `--default-profile` / `--max-profile` 互換も非推奨警告付きで維持）。
- `[budgets.quick]`、`[budgets.standard]`、`[budgets.deep]` で組み込み予算係数（`1/3`・下限 `8` ステップ、`2/3`、`1x`）を個別調整でき、常に `[limits]` 以下へクランプされます。
- `[mcp.servers.<name>]` で stdio または streamable HTTP（`url`）の外部 MCP サーバーを `mcp.<name>.<tool>()` として Code Mode に公開できます（`readOnly: true` では `read_only` と `verification` のみ許可、Magpie 同期分は `[mcp.policy.<name>]` で制御）。詳細は [Downstream MCP Servers](docs/integration.md#downstream-mcp-servers-in-code-mode-mcpservers) を参照してください。
- リポジトリ直下の `.workbee/RULES.md` はハッシュ管理された簡潔なワーカー規約（上限 1,500 トークン）を提供します。`AGENTS.md` や `skills/` は既定では共有プレフィックスへ自動読込されません。
- Block 1b 共有プレフィックス、`User #1` 安定度順配置、4 ブレークポイント `cache_control`、`[CONTEXT_HANDOFF]` アンカー、`min_prune_reclaim_tokens`、Anthropic トークン正規化の詳細は [Prompt Cache Architecture & Context Compaction](docs/integration.md#prompt-cache-architecture--context-compaction) をご覧ください。

## ワークスペース構成

- `crates/workbee-core`: コア型定義、`read_only` 境界と `PolicyProfile` 互換、設定・ストレージ・GC、`RULES.md`/スキルローダー、モード非依存 `FrozenPrefix`、`User #1` `DynamicTaskPrompt`、Prefix Hash Guard、Loop Breaker、Telemetry/Transcript v1 スキーマ。
- `crates/workbee-sandbox`: macOS Seatbelt（`.sb`）および Linux Landlock/`rlimit` サンドボックスと `process_group(0)` クリーンアップ。
- `crates/workbee-codemode`: 組み込み `rquickjs`（QuickJS-NG）サンドボックス、事前検証チェッカー、MCP（`rmcp`）ブリッジ、ツールインデックス。
- `crates/workbee-broker`: ローカル UDS ブローカー、二重セマフォ、メモリ圧ゲート、RAM 専用読み取りキャッシュ、Git worktree/GC 管理、ローリング `cache_control` 対応 LLM トランスポート、3 層コンテキストコンパクション。
- `crates/workbee-acp`: 安定版 ACP v1 エージェント実装、軽量 stdio shim、`subagent_update` ストリーミング、オプション `unstable_protocol_v2` ルーターフック。
- `crates/workbee-mcp`: 薄型 Orchestrator MCP サーバー（`bee_spawn`、`bee_status`、`bee_cancel`、`bee_broker_info`）。
- `crates/workbee-cli`: 単一バイナリエントリーポイント（`workbee`、`workbee mcp`、`workbee --broker`、`workbee status`、`workbee run`、`workbee ps`、`workbee broker`、`workbee config`、`workbee init`、`workbee doctor`、`workbee gc`、`workbee bench`）。`cargo-dist` が `workbee` バイナリとして公開できるようパッケージ名を `workbee` とし、ディレクトリ名のみ `-cli` 接尾辞を残しています。

### Windows では：WSL2 を使用する

ネイティブ Windows バイナリはまだ公開されていません（フェイルクローズなサンドボックスは macOS Seatbelt と Linux Landlock のみ対応）。Windows ではワンステップ PowerShell インストーラー（`install-wsl.ps1`、`v0.3.1+` リリースに同梱、またはチェックアウト内の `.\scripts\install-wsl.ps1`）を使い、**WSL2** 内で導入・実行してください：

```powershell
# PowerShell で実行（WSL2 が未導入の場合は先に管理者として wsl --install を実行）
irm https://github.com/smile-minecraft/WorkBee/releases/latest/download/install-wsl.ps1 | iex
```

`install-wsl.ps1` は `-Distro`、`-Version`、`-SkipDoctor`、`-NonInteractive` をサポートし、WSL1 を拒否（`wsl --set-version <distro> 2` を案内）して `sudo` を使わずに `curl`・`git` を確認後、Linux バイナリを導入して `workbee --version` と `workbee doctor --offline` を検証します。

**Windows 側のメインエージェント**（Claude Code、Cursor、Codex、T3 Code）を WSL2 内の WorkBee に接続するには、WSL2 内で `workbee connect --wsl [<DISTRO>]` を実行してください。WSL 側バイナリの絶対パスを指す `wsl.exe` MCP/ACP ブリッジ JSON を表示します（ファイル変更なし、`bash -lc` 不使用）。Windows 上の Magpie を併用する場合は Magpie の **「Share on local network」** を有効にするか `%USERPROFILE%\.wslconfig` に `networkingMode=mirrored` を設定してください。

WSL2 での制約事項：

- ワーカーは Linux サンドボックス経由でのみプリセットを実行でき、WSL2 内から Windows の `.exe` を起動することはできません。
- データディレクトリとリポジトリは WSL ネイティブファイルシステム（例：`~/`）上に配置してください。`/mnt/<drive>/` 配下は 9P 経由で著しく低速になるため、`workbee doctor` が警告を出します。
- ネイティブ Windows サポートは将来のリリースで計画されており、それまでは WSL2 が公式サポート経路です。

## 開発とテスト

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build --release --bin workbee
```

`tests/swarm_stress.rs` はビルド済み `workbee` バイナリに対して CLI スモークテスト、20 クライアント同時起動による単一ブローカー調停検証、`max_exec_concurrency` 上限、ACP／MCP ブローカー共有、および `cargo-dist` 単一バイナリ契約を検証します。

## ライセンス

以下のいずれかのライセンスの下で提供されます：

- [Apache License, Version 2.0](LICENSE-APACHE)
- [MIT license](LICENSE-MIT)
