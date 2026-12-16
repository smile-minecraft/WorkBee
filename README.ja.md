<div align="center">
  <img src="assets/workbee-color.svg" alt="WorkBee Logo" width="120" height="120" />
  <h1>WorkBee</h1>
  <p><strong>フェイルクローズ OS サンドボックス・QuickJS Code Mode・KV キャッシュ統制を備えた単一バイナリ Rust ACP/MCP サブエージェント群ハーネス。</strong></p>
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
- **フェイルクローズな OS サンドボックス**: macOS Seatbelt（`.sb`）および Linux Landlock/`rlimit` による隔離、`process_group(0)` によるプロセスツリーの後始末、正規化した `scopePaths` 境界チェックを備え、1 つの汎用ワーカーを `readOnly` スイッチで切り替えます（`readOnly: true` は OS サンドボックスがリポジトリを読み取り専用でマウントし、`session_tmp_dir` のみ書き込み可能、worktree を作成せず、書き込み系ツールを拒否します。`readOnly: false` は読み取り → 編集 → 自己検証 → 公開の一連のループです）。
- **組み込み Code Mode サンドボックス**: モデルに公開するツールを `search_tools` と `execute_code` の 2 つだけに固定し、`rquickjs`（QuickJS-NG）で実行、プリフライト検査、64 MiB メモリ / 60 秒タイムアウト / 最大 64 回のホスト呼び出し上限、出力スピル、そして全モードで共有される **21 個**の組み込みホストツール（読み取り専用ワーカー **14 個**、読み書きワーカー **21 個**、`allowPublishPr` が無効なら **20 個**）を備えます。
- **読み書きワーカーの自律的な公開**: 読み書きワーカー（`readOnly: false`）は隔離・リンク再利用・インプレースのいずれかのワークスペースで動作し、ファイルの作成・編集・パッチ適用・復元・移動・削除（`tools.writeFile`、`tools.editFile`、`tools.applyPatch`、`tools.gitRestore`、`tools.moveFile`、`tools.deleteFile`）、スピル出力の検査（`tools.readSpill` の範囲・末尾・リテラル／正規表現検索）、`tools.diagnostics` による常駐なしの構造化診断、そして `tools.publishPr` によるコミット、フィーチャーブランチのプッシュ、プルリクエストの作成までを、スコープ・保護ブランチ・機密パス・コミットメッセージの検査付きで行えます。読み取り専用ワーカー（`readOnly: true`）には書き込み側が一切ありません。OS サンドボックスがリポジトリを読み取り専用でマウントし、`session_tmp_dir` のみ書き込み可能、worktree を作らず、`publishPr` を拒否します。
- **Prompt Cache のコンテキスト統治**: 全モードが同じ固定プレフィックスを共有します —— Block 1b はすべての組み込みツールシグネチャを固定レンダリングし（`runPreset` は `preset: string`）、読み取り専用と読み書きのワーカーが同じ `prefix_hash` と `prompt_cache_key` を共有します（`[llm] prompt_cache_key_mode = "auto"`）。動的な末尾の `User #1` は安定度の高い順に並び（`allowed_presets`、`read_only`、名前順に並べた `[EXPLICIT_SKILLS]` が先頭、`[REPO_HEAD]`、`worktree`、`work_id`、`session_id` が末尾）、ローリング `cache_control` ブレークポイント（合計 4 個以下、重複は自動排除）と Compaction の `[CONTEXT_HANDOFF]` アンカーが長いセッションのヒットを保ちます。Compaction の要約リクエストは固定 tools schema を保持し（`tool_choice: "none"`、4xx なら 1 回だけプレーンテキストへフォールバック）、`[compaction].min_prune_reclaim_tokens`（既定 `4096`）単位でまとめて剪定します。Anthropic の `LlmUsage.input` は総入力トークンに正規化され、`prompt_cache_read_ratio` は `[0, 1]` に収まります。さらに `.workbee/RULES.md`（1,500 トークン上限）を含むバイト一致のプレフィックスをスワーム全体で共有し、`blake3` Prefix Hash Guard でキャッシュの逸脱を検知し、Loop Breaker で反復エラーを止め、読み取り専用のヒットはブローカーの RAM から返します。
- **ホスト保護と有界ストレージ**: I/O（`max_io_concurrency = 32`）と重いローカル実行（`max_exec_concurrency = 8`）の同時実行プールを分離し、RAM 圧迫時（`min_free_ram_ratio = 0.20`）に実行許可を抑制、macOS の `/Volumes/` マウント検証と `workbee gc` による保持上限管理を行います。

## アーキテクチャ

### 1. デュアルプロトコルと共有ブローカー構成

ACP v1 stdio、Orchestrator MCP、CLI のすべてのクライアントは、`broker.lock` で単一起動が調停された共有ローカル Unix Domain Socket デーモン（`workbee --broker`）に接続し、ホスト全体の並列数、RAM 圧迫ゲート、共有読み取りキャッシュを一元管理します。

```mermaid
flowchart TB
    subgraph Callers["メインエージェント・運用者"]
        ACPClient["T3 Code / ACP クライアント"]
        MCPClient["Claude Code / Codex / Cursor / OpenCode / Pi"]
        CLI["ターミナル運用者 (workbee run / status / ps)"]
    end

    subgraph Entrypoints["単一バイナリ (workbee)"]
        ACP["workbee (ACP v1 stdio)"]
        MCP["workbee mcp (固定 4 ツール)"]
        CMD["CLI サブコマンド"]
    end

    subgraph Broker["共有ローカル Broker (workbee --broker · UDS + broker.lock)"]
        Pools["2 系統セマフォ (I/O <= 32 · Exec <= 8)"]
        RAM["RAM 圧迫ゲート (min_free_ram_ratio = 0.20)"]
        Cache["RAM 専用読み取りキャッシュ"]
        WT["Git Worktree・GC マネージャー"]
    end

    subgraph Runtime["ワーカーと外部サービス"]
        Bees["ワーカー群 (読み取り専用 · 読み書き)"]
        LLM["LLM エンドポイント (Magpie / Ollama / OpenAI / Anthropic / Gemini)"]
        Storage["有界データ領域 (telemetry.jsonl · transcripts · spills · worktrees)"]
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

各ワーカーは高い KV キャッシュヒット率を保つ固定プロンプトプレフィックスを使用し、モデルには `search_tools` と `execute_code` のみを開放します。JavaScript は組み込み QuickJS-NG（`rquickjs`）上で動作し、正規化済み `scopePaths` とフェイルクローズな OS サンドボックス経由でホストツールを呼び出します。

```mermaid
flowchart LR
    Prefix["固定プロンプトプレフィックス (.workbee/RULES.md <= 1,500 tokens + blake3 Hash Guard)"]
    Model["高速 LLM ループ (search_tools + execute_code)"]
    Breaker["Loop Breaker (反復エラー遮断)"]
    JS["rquickjs Code Mode (プリフライト · 64 MiB · 60s · 64 回ホスト呼出 · 出力スピル)"]
    Bridge["ホストツール橋渡し (21 ツール: readFiles · gitShow · gitRestore · editFile · diagnostics · runPreset · publishPr · ...)"]
    Sandbox["フェイルクローズ OS サンドボックス (macOS Seatbelt .sb / Linux Landlock + rlimit · process_group(0) · scopePaths)"]

    Prefix --> Model
    Model --> JS
    Model -. "反復失敗" .-> Breaker
    JS --> Bridge
    Bridge --> Sandbox
    Sandbox -- "有界出力 / スピル参照" --> JS
    JS -- "ステップ結果" --> Model
```

### 3. 並列スワームと自律ワーカーのライフサイクル

メインエージェントが `bee_spawn`（または ACP セッション）で重複しない `scopePaths` を並列投入し、読み書きワーカー（`readOnly: false`）が分離 Git worktree 内で編集とサンドボックス検証を実施した後、`bee_status(batchId)` で要約とペアごとの `git merge-tree` 競合ドライランを取得してレビュー・マージします。

```mermaid
sequenceDiagram
    participant Orchestrator as メインエージェント
    participant Broker as WorkBee Broker
    participant ReadOnly as 読み取り専用ワーカー
    participant Worker as 読み書きワーカー
    participant GitHub as リモート Git / PR

    Orchestrator->>Broker: bee_spawn (並列バッチ + 重複しない scopePaths)
    Broker->>ReadOnly: I/O 許可を割り当て (読み取り専用)
    Broker->>Worker: 分離 Git worktree + 実行許可を割り当て
    ReadOnly-->>Broker: 要約調査結果 / レビュー判定
    Worker->>Worker: scopePaths 内を編集 + OS サンドボックス内で runPreset
    opt allowPublishPr 有効時
        Worker->>GitHub: tools.publishPr (範囲・保護ブランチ・機密パス検証 -> push + PR 作成)
    end
    Worker-->>Broker: changedFiles, presetRuns, worktree とブランチ
    Orchestrator->>Broker: bee_status (batchId)
    Broker-->>Orchestrator: 要約 + ペアごとの mergeConflicts ドライラン
    Orchestrator->>GitHub: 独立レビュー後に PR をマージ
```

## ワーカーモードと安全境界

1 つの汎用ワーカーが 2 つのモードを兼ねます —— 同じバイナリ、同じ 21 個の組み込みホストツール、そして統一された `[presets].allow` コマンド許可リスト。`readOnly`、`budget`（`quick` | `standard` | `deep`）、`allowPublishPr`（真偽値）、`scopePaths` は直交するパラメーターです。

| モード | ファイルアクセス | 組み込みツール | コマンド実行 | Git Worktree | `tools.publishPr` | 外部ネットワーク | 主な用途 |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| `readOnly: true`（ACP では `--default-read-only` / `--require-read-only` でフェイルクローズ） | 読み取り専用（OS サンドボックスがリポジトリを読み取り専用でマウントし、書き込めるのは `session_tmp_dir` のみ） | **14**（読み取り、検索、シンボル、読み取り専用 git と `gitShow`、`runPreset`、`diagnostics`） | `[presets].allow` のうち書き込みを要さないコマンド | 作成しない | 無効 | 既定でブロック | コードベースの把握、シンボル検索、影響分析、多角的な diff レビュー |
| `readOnly: false`（MCP の既定） | 読み書き（書き込みは `scopePaths` 内に厳密に限定） | **21**（読み取り専用ツール + 範囲限定の書き込み、`gitRestore`、`publishPr`。`allowPublishPr` が無効なら **20**） | `[presets].allow` のビルド／テストプリセット | 隔離・リンク済み再利用・インプレース | 任意（`[permissions]` と `allowPublishPr` が制御） | サンドボックス内では既定でブロック。`publishPr` のみブローカーが代理 | 並列の機能実装、リファクタリング、バグ修正 |

**21 個の組み込みホストツール**: すべてのツールシグネチャは全モードが共有する固定プロンプトプレフィックスに埋め込まれるため、許可リストやモードを切り替えてもキャッシュプレフィックスは動きません（詳細は [Code Mode Host Tools](docs/integration.md#code-mode-host-tools)）：

- **すべてのワーカー（`readOnly: true` と `false` — 14 個）**: `readFile`、`readFiles`、`searchText`、`getOutline`、`findSymbols`、`listFiles`、`readSkill`、`readSpill`（行範囲、`tailLines`、リテラル／正規表現の `query` 検索と前後コンテキスト）、`gitStatus`、`gitDiff`、`gitLog`、`gitShow`（読み取り専用の履歴コミット diff、または `rev` 時点のファイル内容）、`runPreset`（統一された `[presets].allow` 許可リスト）、`diagnostics`（`cargo`、`tsc`、`ruff`、`mypy`、`go`、`eslint`、`biome`、`gradle`、`mvn`、`swift` の常駐なし構造化チェック。OS サンドボックス内で `PresetAllowlist` により制限されます）。
- **読み書きワーカーのみ（`readOnly: false`、+7）**: `gitRestore`（`scopePaths` 内で安全に 1 ファイルを復元：読み取り専用 blob 読み出し + アトミック書き込み）、`applyPatch`、`editFile`、`writeFile`、`deleteFile`、`moveFile`、そして `allowPublishPr` が `true` と解決された場合の `publishPr`。

**旧ロール名も引き続き使えますが、いずれも非推奨警告を出力します**: `scout` と `verifier` は `readOnly: true`、`editor` は `readOnly: false` に対応します。対象は MCP の `bee_spawn.profile`、ACP の `profile` 設定オプションと `--default-profile` / `--max-profile` フラグ、`[acp] default_profile` / `max_profile`、`[limits].scout_max_steps`、`[llm.profiles.*]`、および旧来の `[presets].scout` / `editor` / `verifier` リストです。

## クイックスタート

### AI エージェントに WorkBee をインストールさせる

すでに **Claude Code**、**Codex CLI**、**Cursor**、**OpenCode**、**Antigravity**、または **T3 Code** をお使いの場合は、次のプロンプトをそのままコピー＆ペーストするだけで、OS の検出、WorkBee のインストール、Magpie または既存の LLM 設定の接続、`doctor` による検証、そしてエージェント自身への接続まで自動で行えます：

````text
Install and configure WorkBee on this machine by following https://raw.githubusercontent.com/smile-minecraft/WorkBee/main/docs/agent-install.md:
1. Detect my OS (macOS, Linux, or Windows via WSL2; block WSL1 and tell me to upgrade) and install `workbee` (Homebrew on macOS, shell installer on Linux, or `install-wsl.ps1` on Windows).
2. Check for Magpie first (`magpie status` / `127.0.0.1:3425`): if present, install `magpie-agent-workbee` (`magpie plugin add npm:magpie-agent-workbee`, or `./integrations/magpie-agent-workbee` from a local checkout) and wire WorkBee to a Magpie model or `group/*` route; otherwise run `workbee init -y --json` for Ollama/LM Studio or ask me for my endpoint and env-var/file key reference (never paste plaintext API keys or run `sudo` silently).
3. Verify with `workbee doctor --json`, ask before editing my main-agent config via `workbee connect --write --install-skill` (or print `workbee connect --wsl` JSON on Windows), and run a quick `workbee run --read-only --json "Summarize this repository in 3 bullets"` smoke check.
````

エージェント向けの詳細仕様と安全ルールは [docs/agent-install.md](docs/agent-install.md) を参照してください。

### インストール

WorkBee は [GitHub Releases](https://github.com/smile-minecraft/WorkBee/releases/latest) で macOS（`aarch64-apple-darwin`、`x86_64-apple-darwin`）および Linux（`x86_64-unknown-linux-gnu`、`aarch64-unknown-linux-gnu`、`x86_64-unknown-linux-musl`、`aarch64-unknown-linux-musl`）向けビルド済みバイナリと、`workbee-installer.sh`、`workbee.rb`、`install-wsl.ps1`（`v0.3.1` 以降で同梱）、`sha256.sum` を公開しています。Homebrew tap [`smile-minecraft/homebrew-tap`](https://github.com/smile-minecraft/homebrew-tap) は macOS arm64 実機で検証済みであり、CI（`ubuntu-latest` の `installer-smoke`）でも Linux 用 tarball とインストーラー（`--version`、`doctor --offline --json`、設定なし ACP `initialize` ハンドシェイク）を自動検証しています（あわせて `windows-check` の `install-wsl.ps1` モックテストおよび `magpie-plugin-test` も実行）。

| 導入方法 | コマンド | 適した用途 |
| :--- | :--- | :--- |
| Homebrew（macOS / Linuxbrew） | `brew install smile-minecraft/tap/workbee` | 日常的な導入と `brew upgrade workbee` |
| シェルインストーラー（macOS / Linux） | `curl --proto '=https' --tlsv1.2 -LsSf https://github.com/smile-minecraft/WorkBee/releases/latest/download/workbee-installer.sh \| sh` | Homebrew のないクリーンな Linux / macOS 環境；`$CARGO_HOME/bin`（`~/.cargo/bin`）へ導入、再実行でアップグレード |
| Windows 10/11（WSL2） | `irm https://github.com/smile-minecraft/WorkBee/releases/latest/download/install-wsl.ps1 \| iex` | PowerShell から WSL2 へワンステップ導入（`v0.3.1+` で配布、またはローカルチェックアウトから `.\scripts\install-wsl.ps1`） |
| Cargo binstall（`v0.3.1+`） | `cargo binstall workbee` | `cargo-binstall` による GitHub Release ビルド済み `.tar.gz` 導入 |
| ソースからビルド | `cargo install --path crates/workbee-cli` | チェックアウト済みリポジトリからローカルビルド（Rust `>= 1.95` が必要） |

> リリース成果物は `dist-workspace.toml` から `cargo-dist`（`0.34.0`）が生成する `.github/workflows/release.yml` によって作成され、CI は `dist generate --mode=ci --check` でワークフローの整合性を検証します。単一バイナリ契約を維持するため `install-updater` は意図的に無効化されており、アップグレードは `brew upgrade workbee` または `workbee-installer.sh` の再実行で行います。

### ステップ 1 — `workbee init`（または Magpie）で設定する

```sh
workbee init                      # 端末: Magpie、Ollama、LM Studio を自動検出してから尋ねる
workbee init --preset local       # ローカルの Ollama/LM Studio モデル(無料、キー不要)
workbee init --preset per-role \
  --llm-scout-model 安価モデル --llm-editor-model 中級モデル --llm-verifier-model 厳格モデル
workbee doctor --json
```

`workbee init` は `~/.config/workbee/config.toml`（または `$WORKBEE_CONFIG`）に書き込み、データディレクトリ（既定は `~/.workbee`、`WORKBEE_DATA_DIR` または `--data-dir` で変更可）を準備します。macOS では `/Volumes/...` のパスを書き込み前に実際のマウントポイントか検証し、未マウントならシステムディスクに書かず失敗します。プローブはローカルの **Magpie ゲートウェイ**（`127.0.0.1:3425/v1` または `WORKBEE_MAGPIE_URL`）を最優先で確認し、続けて Ollama（`127.0.0.1:11434`）と LM Studio（`127.0.0.1:1234`）を検出して、Magpie のモデルと `group/*` ルーティンググループを分けて表示し、設定済みの一般的な API キー環境変数を名前だけで報告します。キー値そのものは決して読み出し・表示・書き込みされません（`[llm]` には `api_key_env`、`0600` の `api_key_file`、`api_key_command` といった参照先のみ記録）。プリセットは `local`、`cloud`、`per-role`（`[llm.profiles.scout|editor|verifier]` を書き込む）、`custom` です。非対話モード（`-y`）では `--llm-protocol <openai_chat|openai_responses|anthropic_messages|google_gemini>`、`--llm-api-key-file <PATH>`、`--llm-scout-model`、`--llm-editor-model`、`--llm-verifier-model`、`--json` も指定できます（平文キー用フラグはありません）。書き込み前に init は選択したエンドポイントで `execute_code`（QuickJS `tools.*`）の疎通スモークテストを行います（`--skip-smoke-test` でスキップ可能）。端末で `--llm-*` フラグなしで実行した場合、Magpie が稼働中であれば `magpie plugin add npm:magpie-agent-workbee` を優先提案し、非端末で `-y` がない場合は明確なエラーで終了します。その後の `workbee doctor` はプラットフォーム（WSL1 をブロック）、サンドボックス、`git`、`rg`、実行ファイル、設定、データディレクトリ、LLM エンドポイント（オフラインの Magpie ゲートウェイ診断を含む、`--offline` 時は警告）、稼働中ブローカーを検証します。

### Magpie エージェントプラグイン（`magpie-agent-workbee`）

[Magpie](https://usemagpie.ai) をお使いの場合、WorkBee にはランタイム依存関係ゼロの記述子プラグインが [`integrations/magpie-agent-workbee/`](integrations/magpie-agent-workbee/README.md) に同梱されています：

```sh
magpie plugin add npm:magpie-agent-workbee          # npm から導入
magpie plugin add ./integrations/magpie-agent-workbee # ローカルリポジトリのチェックアウトから導入
magpie workbee group/default                        # または Magpie の Agents ページでモデル/ルートグループを選択
magpie workbee disconnect                           # config.toml をバイト単位で復元
```

- **インプレース TOML 書き込みと `api_key` のマスク表示**: Magpie 0.4.0 は `~/.config/workbee/config.toml` に `llm.base_url`、`llm.protocol`（`openai_chat`）、`llm.model`、ゲートウェイの `llm.api_key` を直接書き込みます（ブリッジプロセスや `selection.json`、`state.json`、`magpie.key` は不要）。切断時は元のバイト列がそのまま復元され、WorkBee 側は `Debug`・`config show`・`doctor`・ログすべてで `api_key` をマスクします（`WORKBEE_LLM_API_KEY` 環境変数が引き続き優先されます）。`config.toml` は `0600` に保ってください。
- **Magpie Library 同期（`~/.config/workbee/managed/`）**: Magpie は選択した項目を `managed/AGENTS.md`（マーカー行を除去し固定システムプロンプト末尾へ追加）、`managed/skills/`（シンボリックリンク経由で `[rules] skill_dirs` の先頭に配置）、`managed/mcp.json`（stdio および streamable HTTP サーバー対応）へ同期します。ハイフンなどを含むサーバー名は自動正規化され（例: `mc-asset` → `mc_asset`）、既定では **読み取り専用モード（`readOnly: true`）のみ**に公開されます。読み書きワーカー（`readOnly: false`）に許可するには `config.toml` へ `[mcp.policy.<name>]`（`editor_allow_all = true` や `editor_allow = ["tool_name"]` など。キー名は互換性のため旧来の `editor` 接頭辞のまま）を追記してください。
- **セッションヘッダーとブローカー再起動**: WorkBee は HTTP リクエストに `User-Agent: workbee/<version>` を付け、各 bee の推論リクエスト（リトライとコンパクション要約を含む）に `X-Magpie-Session: <sessionId>` を付与します。Magpie で同期した後は、稼働中の bee が終わってから `workbee broker restart` を実行してください。
- **0.3.x からのアップグレード**: 必ず **0.3.x のまま** `magpie workbee disconnect` を実行し（旧ブリッジに `[llm]` を復元させ `magpie.key` を削除させてから）、`workbee config validate` が通ることを確認したうえで 0.4.0 へ更新し、再度モデルを選択してください。先に更新してしまった場合の手動復旧手順は[統合ガイドの Magpie セクション](docs/integration.md#magpie-agent-plugin-magpie-agent-workbee)を参照してください。

### ステップ 2 — `workbee connect` でメインエージェントを接続する

```sh
workbee connect                        # プレビュー: 対象を表示するだけ、何も書かない
workbee connect --write --install-skill
workbee connect --wsl                  # WSL2 内で実行: Windows 側の MCP/ACP ブリッジ JSON を出力
workbee connect --remove               # エントリを取り消す
```

`workbee connect` はこのマシンの Claude Code、Codex CLI、Cursor を検出し、それぞれに追加する MCP エントリと対象ファイル（`~/.claude.json`、`~/.codex/config.toml`、`~/.cursor/mcp.json`）を表示します。その他のメインエージェント（Gemini CLI、OpenCode、Pi、VS Code）には手動設定を表示します。ファイルに触れるのは `--write` のときだけで、元のファイルをバックアップしてから `workbee` エントリだけを追加し、他の設定のバイト列は一切変えません。`--install-skill` を付けると派遣ガイド `workbee-swarm` もエージェントのスキルディレクトリにインストールされます — いつ bee を派遣し、いつ自分で行い、`bee_status` でどう収束させるかを示します。Windows で WSL2 を使う場合は、WSL2 内で `workbee connect --wsl [<DISTRO>]` を実行すると、WSL 内の絶対バイナリパスを直接指す Windows 側 `wsl.exe` 用 MCP/ACP JSON を出力します（`bash -lc` は使わず、ファイル書き込みも行いません）。

### ステップ 3 — 初めての swarm を実行する

メインエージェントから4つの orchestrator ツール(`bee_spawn`、`bee_status`、`bee_cancel`、`bee_broker_info`)が使えるようになります。60秒で再現できるパターンが3つあります。

1. **未知のプロジェクトの地図を描く** — scopePaths が重ならない読み取り専用ワーカー（`readOnly: true`）を3匹まとめて起動(`エントリポイントを描く`、`テストを描く`、`ビルドと設定を描く`)し、全員が揃うのを待って地図を貼り合わせる。
2. **モジュールごとに並行して修正する** — モジュールごとに読み書きワーカー（`readOnly: false`）を1匹、ファイル範囲とブランチを分けて起動し、diff をレビューして検証を再実行してからマージする。
3. **同じ diff を多角的にレビューする** — 同じ diff に対して観点(正確性、セキュリティ、テスト)の異なる読み取り専用ワーカー（`readOnly: true`）を並行実行し、最後の判断は自分で総合する。

端末からは `workbee run "このリポジトリを要約して"` で bee を1匹実行できます。

### 運用コマンド

| コマンド | 内容 |
| :--- | :--- |
| `workbee status` | **ブローカー → 呼び出し元 → 作業項目 → bee** の対話型 TUI ツリー。各 bee をどのオーケストレーター（ACP/MCP ハンドシェイクのクライアント名、pid、それを起動したプロセス）が呼び出し、どの `workId`/`projectId` で作業しているか、プロファイル・状態・ステップ・トークン・プロンプトを表示します。`c` で選択中の bee をキャンセル、`m` で Mermaid ページを開き、`a` で終了済み bee の表示を切り替えます。`--text`、`--mermaid`、`--html [PATH] [--open]`、`--json` は端末なしで同じツリーを出力します。HTML ページは Mermaid を jsDelivr CDN から読み込むため、オフラインでは図のソースと表だけが表示されます。ブローカーは起動しません。 |
| `workbee ps [-a] [--json]` | 同じ bee を表形式で一覧表示します。 |
| `workbee run "<task>" [--read-only --keep-worktree --scope 'src/**' --work-id W-1]` | 端末から bee を 1 体実行し、ステップを stderr に流して結果を表示します（`-` で stdin からタスクを読み込み）。Ctrl-C でキャンセルします。 |
| `workbee cancel <session>... [--cleanup]` | 実行中の bee をキャンセルします。 |
| `workbee logs [-n 100] [-f]` | デーモンのログ `<data_dir>/logs/broker.log`（`[broker] log_max_mb` でローテーション）を表示します。 |
| `workbee broker status\|start\|stop\|restart [--force]` | 共有デーモンを確認・制御します。bee の実行中は `stop` を拒否し、`--force` でキャンセルします。`restart` は `config.toml` の変更を反映します。 |
| `workbee config show\|path\|validate` | 有効な設定、その出所、環境変数による上書き、フィンガープリントを表示します。検証では未知のキーを拒否します。 |
| `workbee worktrees list\|diff <session>\|drop <session>` | 読み書きワーカー（`readOnly: false`）が残した worktree を確認・削除します（`diff` は未コミットや新規ファイルも含み、実行中の bee の `drop` は拒否します）。 |
| `workbee transcripts list\|show <session> [--full]` | 保存されたセッションのトランスクリプトを読みます。 |
| `workbee inspect <session> [--json]` | 1 セッションのトークン、キャッシュヒット、ツール遅延、スピルをステップごとに解析します。ブローカーは起動しません。 |
| `workbee usage [--days 7] [--json]` | `telemetry.jsonl` から日別・モデル別のトークンを集計し、`[llm.pricing]` があれば概算費用も出します。 |
| `workbee init [--preset local\|cloud\|per-role\|custom] [--llm-protocol P] [--llm-api-key-file PATH] [--llm-scout-model M --llm-editor-model M --llm-verifier-model M] [--skip-smoke-test] [--json] [-y]` | 初期設定（上記ステップ 1）：Magpie、Ollama、LM Studio を自動検出し、`execute_code` を実測してから `config.toml` に書き込みます。 |
| `workbee connect [--write] [--remove] [--install-skill] [--wsl [<DISTRO>]]` | 接続（上記ステップ 2）：Claude Code、Codex CLI、Cursor の `workbee` MCP エントリをプレビュー／書き込み／削除、または Windows WSL2 ブリッジ JSON を出力します。 |
| `workbee doctor [--json] [--offline]` | 診断（上記ステップ 1）、Magpie ゲートウェイ確認を含みます。 |
| `workbee gc [--dry-run] [--json]` | 古い worktree、残ったスピル、期限切れトランスクリプトを回収します。稼働中のブローカーが保持するセッションには触れません。 |
| `workbee completions <bash\|zsh\|fish\|…>` | シェル補完スクリプトを出力します。 |
| `workbee` / `workbee mcp` / `workbee --broker` | stdio の ACP v1（既定）、Orchestrator MCP サーバー、ブローカーデーモン（通常はオンデマンドで起動）。 |

## WorkBee の接続設定

### T3 Code（ACP エージェント）

T3 Code は stdio 経由で ACP v1 を話します。引数なしの `workbee` をカスタムエージェントとして登録します：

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

エージェントは `agentInfo { name: "workbee", version }` を返し、各セッションの既定を読み書きモード（`readOnly: false`、`scope_to_cwd = true`、`keep_worktree = true`、`reuse_linked_worktree = true`）に設定して、`scopePaths`（既定は `cwd`）と OS サンドボックスで書き込みを制限しつつ、`session/update` でステップごとの進捗をストリーミングし、`session/cancel` に即座に応答します（完全読み取り専用にする場合は `--require-read-only` を指定してください）。汎用 ACP クライアントの起動既定値は `config.toml` の `[acp]` セクション（`default_read_only`・`require_read_only`・`scope_to_cwd`・`keep_worktree`・`reuse_linked_worktree`）で設定し、`--default-read-only`・`--require-read-only`・`--scope-to-cwd`・`--keep-worktree`・`--reuse-linked-worktree`（または環境変数 `WORKBEE_DEFAULT_READ_ONLY`・`WORKBEE_REQUIRE_READ_ONLY`・`WORKBEE_SCOPE_TO_CWD`・`WORKBEE_KEEP_WORKTREE`・`WORKBEE_REUSE_LINKED_WORKTREE`）で登録ごとに上書きしてロール別の登録を作成したり、`session/set_config_option` で `readOnly` と `budget`（`quick` / `standard` / `deep`）を切り替えたり、独立した行に置いた非昇格 `<!-- workbee: {...} -->` ディレクティブで追跡タグや書き込み範囲の絞り込みを渡したりできます（オーケストレーターが前置きを追加しても有効です）。読み書きワーカー（`readOnly: false`）の各ターン終了時には、保持された worktree・ブランチ・コミット・変更ファイルをプレーンテキストでも報告します。ワーカーは `tools.publishPr` で明示的にコミット・ブランチのプッシュ・PR 作成もできます。`_meta.workbee` は `readOnly`、`scopePaths`、`model`、`projectId`、`workId`、`tags`、`skills`、`useWorktree`、`keepWorktree`、`branchName`、`maxSteps`、`maxContextTokens`、`timeoutSecs` を受け付け、すべて `config.toml` の上限以下にクランプされ、制限された項目は `_meta.telemetry.clampedFields` に返されます。

`workbee-scout` / `workbee-verifier` / `workbee-editor` の登録例、単一登録での動的切り替え、ディレクティブの絞り込み規則、ACP と `bee_spawn` MCP の使い分けについては、英語の[統合ガイド](docs/integration.md)を参照してください。

### Claude Code / OpenCode / Codex / Pi（Orchestrator MCP）

オーケストレーターエージェントは 4 つの MCP ツール（`bee_spawn`、`bee_status`、`bee_cancel`、`bee_broker_info`）でスウォームを制御します。各 `bee_spawn` タスクは `allowPublishPr` でビー自身の PR 公開権を選びます。省略時は `false` で、MCP の読み書きワーカー（`readOnly: false`）はクリーンな worktree とブランチだけを残し、オーケストレーターが commit、push、PR 作成を行います（ビー自身に公開させたい場合のみ `true` を設定してください）。`config.toml` の `[permissions] allow_publish_pr = false` は全トランスポート共通の上限であり、ACP セッションは既定で公開可能ですが、`_meta.workbee.allowPublishPr`、セッション設定オプション、プロンプトディレクティブで無効化できます。完了したスウォームを集約するには、`bee_status` を `batchId` で照会してください。デフォルトでは各ビー1行の compact サマリー（broker が計算した `changedFiles`、`presetRuns`、停止理由、ペアごとの `mergeConflicts` ドライラン）を返し、`sessionIds` 照会は従来どおり full を維持します。タスクに任意の `outputSchema` を指定すると、ビーの最終回答は検証済み JSON（`structuredOutput`）になります。`workbee mcp` を登録します：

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

MCP インターフェースはこの 4 ツールのみに固定されており、`config.toml` の編集、サンドボックス緩和、ネットワーク開放を行うツールは一切公開されません。

### 1 つのブローカーを共有する

ACP・MCP を問わず、同じランタイムディレクトリ（既定は `/tmp/workbee-<uid>`、または `WORKBEE_RUNTIME_DIR`）を使う全クライアントプロセスは 1 つのデーモンを共有します。起動は `broker.lock` で調停されるため、20 クライアントが同時に起動してもブローカーは **1 つ** だけ立ち上がり、両プロトコルから干渉なく同時利用できます。

`workbee --broker` を直接実行するのは、デーモンを事前ウォームアップしたい場合やプロセスマネージャー配下で監視する場合のみです。

### 単体利用と外部トラッカー連携

WorkBee は外部依存のない単体エンジンであり、外部トラッカーのデータベースを読み書きしません。SmileWork のような外部トラッカーとは一方向で連携します。呼び出し元が `bee_spawn`、`_meta.workbee`、または `<!-- workbee: {...} -->` で `workId`・`projectId`・`tags` を渡すと、WorkBee はそれらを `completedCommit` とともに `<data_dir>/telemetry.jsonl`（`schemaVersion: 1`）、`bee_status`、`_meta.telemetry` へそのまま出力し、トラッカー側が `telemetry.jsonl` を読み取り専用で取り込みます。詳細は[統合ガイド](docs/integration.md)を参照してください。

## 設定

設定はすべて `config.toml`（`~/.config/workbee/config.toml` または `WORKBEE_CONFIG`）にあります。未知のキーは拒否されるため、タイプミスは黙って無視されずエラーになります。環境変数はプロセス単位の上書きとして引き続き使え、`workbee config show` で有効な上書きを確認できます。

```toml
[llm]
base_url = "http://127.0.0.1:4000/v1"   # OpenAI-compatible; without it bees report runner_unavailable
model = "fast-coder"
api_key_env = "MY_LLM_KEY"              # or api_key_file = "~/.config/workbee/llm.key"
                                        # or api_key_command = ["security", "find-generic-password", "-s", "llm", "-w"]
max_retries = 2                         # transport errors, 408/409/429 and 5xx, honouring Retry-After
stream_idle_timeout_secs = 120

[llm.profiles.editor]                   # 旧ロール別ルーティング（scout / verifier / editor）。解析は継続し非推奨警告を出力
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
allow = ["rg", "git status", "git diff", "git log", "cargo test", "cargo clippy", "bun test"]  # すべてのワーカーが共有する許可リスト

[acp]
carry_turns = 3                         # earlier ACP turns replayed into a follow-up (0 = independent turns)
default_read_only = false               # クライアントが `readOnly` も `_meta.workbee` も指定しない場合の既定モード
require_read_only = false               # このプロセスの全セッションを `readOnly: true` に固定し、読み書き要求を拒否
```

- **デーモン 1 つに設定 1 つ。** すべてのクライアントは 1 つのブローカーを共有し、ブローカーは起動時に読み込んだ設定を使い、そのフィンガープリントを報告します。自分の設定と異なるクライアントは警告を記録し、`workbee status`、`workbee broker status`、`workbee doctor` にも表示されます。`config.toml` を編集したら `workbee broker restart` を実行してください。
- `WORKBEE_LLM_BASE_URL` と `WORKBEE_LLM_MODEL` は `[llm] base_url`／`model` を、`WORKBEE_DATA_DIR` は `storage.data_dir`（どちらも未設定なら `~/.workbee`）を、`WORKBEE_RUNTIME_DIR` は `broker.sock` と `broker.lock` の置き場所 `/tmp/workbee-<uid>` を上書きします。
- `WORKBEE_DEFAULT_READ_ONLY`、`WORKBEE_REQUIRE_READ_ONLY`、`WORKBEE_SCOPE_TO_CWD`、`WORKBEE_KEEP_WORKTREE`、`WORKBEE_REUSE_LINKED_WORKTREE` は `config.toml` の `[acp]` にある ACP 起動既定値を上書きします（`--default-read-only`、`--require-read-only`、`--scope-to-cwd`、`--keep-worktree`、`--reuse-linked-worktree` と同じ）。
- `config.toml` の `[budgets.quick]`、`[budgets.standard]`、`[budgets.deep]` で既定の予算比率（`1/3` かつ最小 8 ステップ、`2/3`、`1x`）を上書きできます（常に `[limits]` の上限以下にクランプされます）。
- `config.toml` の `[mcp.servers.<name>]` を宣言すると、ワーカーは Code Mode から `mcp.<name>.<tool>()` でその stdio または streamable HTTP（`url`）MCP サーバーのツールを呼び出せます（`readOnly` モードごとに絞り込み、Magpie の `managed/mcp.json` 由来のサーバーに対する読み書きワーカーの権限は `[mcp.policy.<name>]` で制御）。サーバーを宣言・許可できるのはローカルの管理者だけです。詳しくは[下流 MCP サーバー](docs/integration.md#downstream-mcp-servers-in-code-mode-mcpservers)を参照してください。
- リポジトリ直下の `.workbee/RULES.md` に簡潔なワーカー向けルールを置くと、ハッシュでバージョン管理されて共有プレフィックスへ組み込まれます（上限 1,500 トークン）。`AGENTS.md` や `skills/` ディレクトリは既定では自動読み込みされません。

## ワークスペース構成

- `crates/workbee-core`: 型定義、`PolicyProfile`、設定/ストレージ/GC、`RULES.md`/スキルローダー、固定プロンプトプレフィックス、Prefix Hash Guard、Loop Breaker、Telemetry/Transcript v1 スキーマ。
- `crates/workbee-sandbox`: macOS Seatbelt（`.sb`）および Linux Landlock/`rlimit` サンドボックス、`process_group(0)` プロセスツリー回収。
- `crates/workbee-codemode`: 組み込み `rquickjs`（QuickJS-NG）サンドボックス、プリフライト検査、MCP（`rmcp`）ブリッジ、ツールインデックス。
- `crates/workbee-broker`: ローカル Unix Domain Socket ブローカー、二重セマフォ、RAM プレッシャーゲート、RAM 専用読み取りキャッシュ、Git worktree/GC マネージャー。
- `crates/workbee-acp`: 安定版 ACP v1 エージェント実装、薄い stdio shim、`subagent_update` ストリーミング、任意の `unstable_protocol_v2` ルーターフック。
- `crates/workbee-mcp`: 軽量 Orchestrator MCP サーバー（`bee_spawn`、`bee_status`、`bee_cancel`、`bee_broker_info`）。
- `crates/workbee-cli`: 単一バイナリエントリーポイント（`workbee`、`workbee mcp`、`workbee --broker`、`workbee status`、`workbee run`、`workbee ps`、`workbee broker`、`workbee config`、`workbee init`、`workbee doctor`、`workbee gc`）。`cargo-dist` が `workbee` という実行ファイルを配布できるようパッケージ名を `workbee` とし、ディレクトリ名のみ `-cli` を維持しています。

### Windows では：WSL2 を使用する

ネイティブ Windows バイナリは**まだ公開されていません**。fail-closed サンドボックスは macOS Seatbelt と Linux Landlock のみです。Windows では、公式ワンステップ PowerShell スクリプト（`install-wsl.ps1`、`v0.3.1` 以降のリリースに添付、またはローカルチェックアウトから `.\scripts\install-wsl.ps1`）を使って **WSL2 内**に WorkBee をインストールして実行してください：

```powershell
# PowerShell で実行（WSL2 が未導入の場合は先に管理者として wsl --install を実行）
irm https://github.com/smile-minecraft/WorkBee/releases/latest/download/install-wsl.ps1 | iex
```

`install-wsl.ps1` は `-Distro`、`-Version`、`-SkipDoctor`、`-NonInteractive` をサポートし、WSL1 ディストロをブロック（`wsl --set-version <distro> 2` を案内）した上で、`sudo` を一切使わずに `curl` と `git` を確認し、WSL2 内に Linux バイナリを導入して `workbee --version` と `workbee doctor --offline` を検証します。

**Windows 側のメインエージェント**（Claude Code、Cursor、Codex、T3 Code）を WSL2 内の WorkBee に接続するには、WSL2 内で `workbee connect --wsl [<DISTRO>]` を実行してください。WSL 内の絶対バイナリパスを `wsl.exe` から直接呼び出す MCP / ACP ブリッジ JSON を出力します（`bash -lc` は使わないため `.bashrc` の出力で stdio JSON-RPC が壊れません；出力のみでファイルは書き換えません）。Windows 上の Magpie を WSL2 内の WorkBee から使う場合は、Magpie の「Share on local network」を有効にするか、`%USERPROFILE%\.wslconfig` に `networkingMode=mirrored` を設定してください。

`workbee doctor` は最初にプラットフォームを検証します。WSL1 はブロック対象の失敗です（名前空間がなく Landlock が動作しません）。WSL2 は合格します。

WSL2 内の制限：

- ワーカーは Linux サンドボックス経由でのみプリセットを実行でき、WSL2 内から Windows 実行ファイル（`.exe`）を起動できません。
- データディレクトリとリポジトリは WSL ネイティブファイルシステム（例：`~/` 以下）に置いてください。`/mnt/<drive>/` 配下の git worktree とファイル I/O は 9P ブリッジを経由するため非常に遅くなります。データディレクトリや現在のリポジトリがそこにある場合、`workbee doctor` が警告します。
- ネイティブ Windows サポートは次回以降のリリースで予定しています。それまでは WSL2 が Windows でのサポート対象です。

## 開発とテスト

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build --release --bin workbee
```

`tests/swarm_stress.rs` はビルド済みの `workbee` バイナリを用いて CLI スモークテストを実行し、20 クライアント同時起動での単一ブローカー調停、`max_exec_concurrency` 上限の遵守、ACP と MCP の同一ブローカー共有、`cargo-dist` 単一バイナリ配布契約を検証します。

## ライセンス

本プロジェクトは MIT または Apache-2.0 のデュアルライセンスです。いずれかを選択できます：

- [Apache License, Version 2.0](LICENSE-APACHE)
- [MIT license](LICENSE-MIT)