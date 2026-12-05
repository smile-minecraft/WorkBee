# WorkBee

[English](README.md) | [繁體中文](README.zh-TW.md) | [简体中文](README.zh-CN.md) | 日本語 | [한국어](README.ko.md)

[![Latest Release](https://img.shields.io/github/v/release/smile-minecraft/WorkBee)](https://github.com/smile-minecraft/WorkBee/releases/latest)
[![CI](https://github.com/smile-minecraft/WorkBee/actions/workflows/ci.yml/badge.svg)](https://github.com/smile-minecraft/WorkBee/actions/workflows/ci.yml)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](#ライセンス)

WorkBee は、高並列なサブエージェント群（swarm）向けに設計された、単一バイナリの軽量な Rust 製 ACP エージェント兼 Orchestrator MCP サーバーです。フェイルクローズな OS サンドボックス内で高速モデルを実行し、決定的なコンテキスト統制、ホスト資源制限、システムディスクへの不要な書き込み防止を実現します。

## 主な特徴

- **単一バイナリで 2 つのプロトコルに対応**: 1 つの `workbee` バイナリだけで、stdio 経由の ACP v1 エージェント（`workbee`）、Orchestrator MCP サーバー（`workbee mcp`）、および共有ローカル Unix Domain Socket ブローカー（`workbee --broker`）を必要時に自己再実行で提供します。
- **フェイルクローズな OS サンドボックス**: macOS Seatbelt（`.sb`）および Linux Landlock/`rlimit` による隔離、`process_group(0)` によるプロセスツリー一括クリーンアップ、正規化パスと `scopePaths` 境界チェック、3 つのプロファイル（`scout`、`editor`、`verifier`）を備えています。
- **組み込み Code Mode サンドボックス**: モデルに公開するツールを `search_tools` と `execute_code` の 2 つだけに固定し、`rquickjs`（QuickJS-NG）上でプリフライト検証、16 MiB / 10 秒 / 12 ホスト呼び出し上限、6 KB 出力スピルを適用します。
- **KV キャッシュ統制**: ワーカー間でプロンプトプレフィックスをバイト単位で一致させ（`.workbee/RULES.md` は 1,500 トークン上限）、`blake3` Prefix Hash Guard でドリフトを検知、Loop Breaker で反復エラーを遮断し、読み取り専用結果をブローカー RAM にキャッシュします。
- **ホスト保護と有界ストレージ**: I/O（`max_io_concurrency = 20`）と重いローカル実行（`max_exec_concurrency = 3`）の同時実行プールを分離し、RAM 圧迫時（`min_free_ram_ratio = 0.20`）に実行許可を抑制、macOS の `/Volumes/` マウント検証と `workbee gc` による保持上限管理を行います。

## クイックスタート

### インストール

WorkBee `v0.1.1` は [GitHub Releases](https://github.com/smile-minecraft/WorkBee/releases/tag/v0.1.1) で公開されており、macOS（`aarch64-apple-darwin`、`x86_64-apple-darwin`）および Linux（`x86_64-unknown-linux-gnu`、`aarch64-unknown-linux-gnu`、`x86_64-unknown-linux-musl`、`aarch64-unknown-linux-musl`）向けビルド済みバイナリと、`workbee-installer.sh`、`workbee.rb`、`sha256.sum` を同梱しています。Homebrew tap [`smile-minecraft/homebrew-tap`](https://github.com/smile-minecraft/homebrew-tap) も公開済みです。

> **検証状況について**: Homebrew インストール（`brew install smile-minecraft/tap/workbee`）および `brew test` は macOS arm64 実機で検証済みです。シェルインストーラー、Intel macOS（`x86_64-apple-darwin`）、Linux 用バイナリは `v0.1.1` で配布されていますが、実機での動作検証は未実施です。

| 導入方法 | コマンド | 適した用途 |
| :--- | :--- | :--- |
| Homebrew（macOS / Linuxbrew） | `brew install smile-minecraft/tap/workbee` | 日常的な導入と `brew upgrade`（macOS arm64 で検証済み） |
| シェルインストーラー | `curl --proto '=https' --tlsv1.2 -LsSf https://github.com/smile-minecraft/WorkBee/releases/latest/download/workbee-installer.sh \| sh` | Homebrew のないクリーンな Linux / macOS 環境；`$CARGO_HOME/bin`（または `~/.cargo/bin`）へ導入 |
| ソースからビルド | `cargo install --path crates/workbee-cli` | チェックアウト済みリポジトリからローカルビルド（Rust `>= 1.95` が必要） |

> リリース成果物は `dist-workspace.toml` から `cargo-dist`（`0.34.0`）が生成する `.github/workflows/release.yml` によって作成され、CI は `dist generate --mode=ci --check` でワークフローの整合性を検証します。各リリースには `workbee.rb` が添付され、`smile-minecraft/homebrew-tap`（`Formula/workbee.rb`）はリリース後に手動で更新されます。

### 初回実行

```sh
workbee init --data-dir /Volumes/YourExternalDrive/WorkBeeData
workbee doctor
```

`workbee init` は `~/.config/workbee/config.toml`（または `WORKBEE_CONFIG` のパス）を作成し、データディレクトリ（既定は `~/.workbee`、または `WORKBEE_DATA_DIR` / `--data-dir`）を準備します。`--data-dir` には外付けドライブの指定を推奨します。macOS では `/Volumes/...` パスへの書き込み前に実マウントポイントかを検証し、未マウント時はシステムディスクに書き込まずフェイルクローズで終了します。

`workbee doctor` はホストのサンドボックスバックエンド、`git`、`rg`、`workbee` 実行ファイル、`config.toml`、`data_dir` を診断し、致命的な失敗時には非ゼロで終了するためスクリプトの事前チェックに使えます。

### 運用コマンド

| コマンド | 内容 |
| :--- | :--- |
| `workbee` | stdio 経由で ACP v1 を提供します（サブコマンドなし時の既定モード）。 |
| `workbee mcp` | stdio 経由で軽量な Orchestrator MCP サーバーを起動します。 |
| `workbee --broker` | ローカル Unix Domain Socket リソースブローカーデーモンとして実行します（通常はクライアントが自動起動するため、事前起動やプロセスマネージャー管理時のみ明示的に使用）。 |
| `workbee init [--data-dir <DATA_DIR>] [--force]` | データディレクトリを検証して `config.toml` を出力します。`--force` を指定しない限り既存設定は保持されます。 |
| `workbee doctor` | サンドボックスバックエンド、`git`、`rg`、実行ファイル、`config.toml`、データディレクトリの稼働診断を実行します。 |
| `workbee gc` | ブローカー不要で、古い worktree、残存スピル、期限切れトランスクリプトを回収し、テレメトリのローテーション状態を報告します。 |
| `workbee help [COMMAND]` | CLI ヘルプ（`-h` / `--help`）を表示します。`-V` / `--version` でバージョンを表示します。 |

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

エージェントは `agentInfo { name: "workbee", version }` を返し、各セッションの既定プロファイルをフェイルクローズな `scout` に設定して、`session/update` でステップごとの進捗をストリーミングし、`session/cancel` に即座に応答します。汎用 ACP クライアントの起動既定値は `config.toml` の `[acp]` セクション（`default_profile`・`max_profile`・`scope_to_cwd`・`keep_worktree`）で設定し、`--default-profile`・`--max-profile`・`--scope-to-cwd`・`--keep-worktree`（または環境変数 `WORKBEE_DEFAULT_PROFILE`・`WORKBEE_MAX_PROFILE`・`WORKBEE_SCOPE_TO_CWD`・`WORKBEE_KEEP_WORKTREE`）で登録ごとに上書きしてロール別の登録を作成したり、`session/set_config_option` で `profile` と `budget`（`quick` / `standard` / `deep`）を切り替えたり、独立した行に置いた非昇格 `<!-- workbee: {...} -->` ディレクティブで追跡タグや書き込み範囲の絞り込みを渡したりできます（オーケストレーターが前置きを追加しても有効です）。`editor` の各ターン終了時には、保持された worktree・ブランチ・コミット・変更ファイルをプレーンテキストでも報告します。`_meta.workbee` は `profile`、`scopePaths`、`model`、`projectId`、`workId`、`tags`、`skills`、`useWorktree`、`keepWorktree`、`maxSteps`、`maxContextTokens`、`timeoutSecs` を受け付け、すべて `config.toml` の上限以下にクランプされ、制限された項目は `_meta.telemetry.clampedFields` に返されます。

`workbee-scout` / `workbee-verifier` / `workbee-editor` の登録例、単一登録での動的切り替え、ディレクティブの絞り込み規則、ACP と `bee_spawn` MCP の使い分けについては、英語の[統合ガイド](docs/integration.md)を参照してください。

### Claude Code / OpenCode / Codex / Pi（Orchestrator MCP）

オーケストレーターエージェントは 4 つの MCP ツール（`bee_spawn`、`bee_status`、`bee_cancel`、`bee_broker_info`）でスウォームを制御します。`workbee mcp` を登録します：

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

- `WORKBEE_CONFIG` は既定の設定ファイルパス（`~/.config/workbee/config.toml`）を上書きします。
- `WORKBEE_DATA_DIR` は `config.toml` の `storage.data_dir` を上書きします（どちらも未指定時は `~/.workbee`）。
- `WORKBEE_RUNTIME_DIR` は `broker.sock` と `broker.lock` が置かれる `/tmp/workbee-<uid>` を上書きします。
- `WORKBEE_DEFAULT_PROFILE`、`WORKBEE_MAX_PROFILE`、`WORKBEE_SCOPE_TO_CWD`、`WORKBEE_KEEP_WORKTREE` は `config.toml` の `[acp]` にある ACP 起動既定値を上書きします（`--default-profile`、`--max-profile`、`--scope-to-cwd`、`--keep-worktree` と同じ）。
- `config.toml` の `[budgets.quick]`、`[budgets.standard]`、`[budgets.deep]` で既定の予算比率（`1/4`、`1/2`、`1x`）を上書きできます（常に `[limits]` の上限以下にクランプされます）。
- `config.toml` の `[mcp.servers.<name>]` を宣言すると、ワーカーは Code Mode から `mcp.<name>.<tool>()` でその stdio MCP サーバーのツールを呼び出せます（プロファイルごとに絞り込み）。サーバーを宣言できるのはローカルの管理者だけです。詳しくは[下流 MCP サーバー](docs/integration.md#downstream-mcp-servers-in-code-mode-mcpservers)を参照してください。
- リポジトリ直下の `.workbee/RULES.md` に簡潔なワーカー向けルールを置くと、ハッシュでバージョン管理されて共有プレフィックスへ組み込まれます（上限 1,500 トークン）。`AGENTS.md` や `skills/` ディレクトリは既定では自動読み込みされません。

## ワークスペース構成

- `crates/workbee-core`: 型定義、`PolicyProfile`、設定/ストレージ/GC、`RULES.md`/スキルローダー、固定プロンプトプレフィックス、Prefix Hash Guard、Loop Breaker、Telemetry/Transcript v1 スキーマ。
- `crates/workbee-sandbox`: macOS Seatbelt（`.sb`）および Linux Landlock/`rlimit` サンドボックス、`process_group(0)` プロセスツリー回収。
- `crates/workbee-codemode`: 組み込み `rquickjs`（QuickJS-NG）サンドボックス、プリフライト検査、MCP（`rmcp`）ブリッジ、ツールインデックス。
- `crates/workbee-broker`: ローカル Unix Domain Socket ブローカー、二重セマフォ、RAM プレッシャーゲート、RAM 専用読み取りキャッシュ、Git worktree/GC マネージャー。
- `crates/workbee-acp`: 安定版 ACP v1 エージェント実装、薄い stdio shim、`subagent_update` ストリーミング、任意の `unstable_protocol_v2` ルーターフック。
- `crates/workbee-mcp`: 軽量 Orchestrator MCP サーバー（`bee_spawn`、`bee_status`、`bee_cancel`、`bee_broker_info`）。
- `crates/workbee-cli`: 単一バイナリエントリーポイント（`workbee`、`workbee mcp`、`workbee --broker`、`workbee init`、`workbee doctor`、`workbee gc`）。`cargo-dist` が `workbee` という実行ファイルを配布できるようパッケージ名を `workbee` とし、ディレクトリ名のみ `-cli` を維持しています。

## 開発とテスト

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build --release --bin workbee
```

`tests/swarm_stress.rs` はビルド済みの `workbee` バイナリを用いて CLI スモークテストを実行し、20 クライアント同時起動での単一ブローカー調停、`max_exec_concurrency` 上限の遵守、ACP と MCP の同一ブローカー共有、`cargo-dist` 単一バイナリ配布契約を検証します。

## ライセンス

MIT OR Apache-2.0 のデュアルライセンスで提供されています。
