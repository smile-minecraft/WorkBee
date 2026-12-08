# WorkBee

[English](README.md) | [繁體中文](README.zh-TW.md) | [简体中文](README.zh-CN.md) | 日本語 | [한국어](README.ko.md)

[![Latest Release](https://img.shields.io/github/v/release/smile-minecraft/WorkBee)](https://github.com/smile-minecraft/WorkBee/releases/latest)
[![CI](https://github.com/smile-minecraft/WorkBee/actions/workflows/ci.yml/badge.svg)](https://github.com/smile-minecraft/WorkBee/actions/workflows/ci.yml)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](#ライセンス)

WorkBee はメインエージェント（ACP/MCP オーケストレーター）の配下で動く並列ワーカー層であり、単独で対話するチャットエージェントではありません。高並列なサブエージェント群（swarm）向けに設計された、単一バイナリの軽量な Rust 製 ACP エージェント兼 Orchestrator MCP サーバーです。フェイルクローズな OS サンドボックス内で高速モデルを実行し、決定的なコンテキスト統制、ホスト資源制限、システムディスクへの不要な書き込み防止を実現します。

## 主な特徴

- **単一バイナリで 2 つのプロトコルに対応**: 1 つの `workbee` バイナリだけで、stdio 経由の ACP v1 エージェント（`workbee`）、Orchestrator MCP サーバー（`workbee mcp`）、および共有ローカル Unix Domain Socket ブローカー（`workbee --broker`）を必要時に自己再実行で提供します。
- **フェイルクローズな OS サンドボックス**: macOS Seatbelt（`.sb`）および Linux Landlock/`rlimit` による隔離、`process_group(0)` によるプロセスツリー一括クリーンアップ、正規化パスと `scopePaths` 境界チェック、3 つのプロファイル（`scout`、`editor`、`verifier`）を備えています。
- **組み込み Code Mode サンドボックス**: モデルに公開するツールを `search_tools` と `execute_code` の 2 つだけに固定し、`rquickjs`（QuickJS-NG）上でプリフライト検証、64 MiB / 60 秒 / 64 ホスト呼び出し上限、24 KB 出力スピルを適用します。
- **editor 成果の自律公開**: `editor` ワーカーは分離・再利用・インプレースのワークスペースで動作し、`tools.writeFile`・`tools.editFile`・`tools.moveFile`・`tools.deleteFile` によるファイル操作と `tools.readSpill` によるスピル出力の読み取り、`tools.publishPr` によるコミット・機能ブランチのプッシュ・PR 作成を実行できます。書き込み範囲、保護ブランチ、機密パス、コミットメッセージの検査で制限されます。
- **KV キャッシュ統制**: ワーカー間でプロンプトプレフィックスをバイト単位で一致させ（`.workbee/RULES.md` は 1,500 トークン上限）、`blake3` Prefix Hash Guard でドリフトを検知、Loop Breaker で反復エラーを遮断し、読み取り専用結果をブローカー RAM にキャッシュします。
- **ホスト保護と有界ストレージ**: I/O（`max_io_concurrency = 32`）と重いローカル実行（`max_exec_concurrency = 8`）の同時実行プールを分離し、RAM 圧迫時（`min_free_ram_ratio = 0.20`）に実行許可を抑制、macOS の `/Volumes/` マウント検証と `workbee gc` による保持上限管理を行います。

## クイックスタート

### インストール

WorkBee `v0.3.0` は [GitHub Releases](https://github.com/smile-minecraft/WorkBee/releases/tag/v0.3.0) で公開されており、macOS（`aarch64-apple-darwin`、`x86_64-apple-darwin`）および Linux（`x86_64-unknown-linux-gnu`、`aarch64-unknown-linux-gnu`、`x86_64-unknown-linux-musl`、`aarch64-unknown-linux-musl`）向けビルド済みバイナリと、`workbee-installer.sh`、`workbee.rb`、`sha256.sum` を同梱しています。Homebrew tap [`smile-minecraft/homebrew-tap`](https://github.com/smile-minecraft/homebrew-tap) も公開済みです。

> **検証状況について**: Homebrew インストール（`brew install smile-minecraft/tap/workbee`）および `brew test` は macOS arm64 実機で検証済みです。シェルインストーラー、Intel macOS（`x86_64-apple-darwin`）、Linux 用バイナリは `v0.3.0` で配布されていますが、実機での動作検証は未実施です。

| 導入方法 | コマンド | 適した用途 |
| :--- | :--- | :--- |
| Homebrew（macOS / Linuxbrew） | `brew install smile-minecraft/tap/workbee` | 日常的な導入と `brew upgrade`（macOS arm64 で検証済み） |
| シェルインストーラー | `curl --proto '=https' --tlsv1.2 -LsSf https://github.com/smile-minecraft/WorkBee/releases/latest/download/workbee-installer.sh \| sh` | Homebrew のないクリーンな Linux / macOS 環境；`$CARGO_HOME/bin`（または `~/.cargo/bin`）へ導入 |
| ソースからビルド | `cargo install --path crates/workbee-cli` | チェックアウト済みリポジトリからローカルビルド（Rust `>= 1.95` が必要） |

> リリース成果物は `dist-workspace.toml` から `cargo-dist`（`0.34.0`）が生成する `.github/workflows/release.yml` によって作成され、CI は `dist generate --mode=ci --check` でワークフローの整合性を検証します。各リリースには `workbee.rb` が添付され、`smile-minecraft/homebrew-tap`（`Formula/workbee.rb`）はリリースワークフローの `publish-homebrew-formula` ジョブによって自動更新されます。

### ステップ 1 — `workbee init` で設定する

```sh
workbee init                      # 端末: 自動検出してから尋ねる
workbee init --preset local       # ローカルの Ollama/LM Studio モデル(無料、キー不要)
workbee init --preset per-role \
  --llm-scout-model 安価モデル --llm-editor-model 中級モデル --llm-verifier-model 厳格モデル
workbee doctor
```

`workbee init` は `~/.config/workbee/config.toml`(または `$WORKBEE_CONFIG`)に書き込み、データディレクトリ(既定は `~/.workbee`、`WORKBEE_DATA_DIR` または `--data-dir` で変更可)を準備します。macOS では `/Volumes/...` のパスを書き込み前に実際のマウントポイントか検証し、未マウントならシステムディスクに書かず失敗します。ローカルの Ollama(`127.0.0.1:11434`)と LM Studio(`127.0.0.1:1234`)の OpenAI 互換エンドポイントをプローブしてモデル一覧を表示し、どの一般的な API キー環境変数が設定されているかを名前だけで報告します。キー値そのものは決して読み出し・表示・書き込みされません。`[llm]` には取得元(`api_key_env`、`0600` の `api_key_file`、または `api_key_command`)だけを記録します。プリセットは `local`、`cloud`(`--llm-*` フラグの単一エンドポイント)、`per-role`(`[llm.profiles.scout|editor|verifier]` を書き込む — 安価な scout、中級の editor、厳格な verifier)、および `custom` です。書き込み前に init は選択したエンドポイントでスモークテストを行います。最小の bee が実際の `execute_code`(QuickJS `tools.*`)ラウンドトリップを1回成功させる必要があります。失敗した場合は理由を示します — tool calling 非対応、サンドボックスに拒否される Code Mode、またはタイムアウト — モデルを変更するか、強制的に書き込むかを選択できます(`--skip-smoke-test` でテストをスキップし、`-y` ではプリセットが対話なしで既定値を補います)。端末で `--llm-*` フラグなしで実行するとエンドポイントを尋ね、端末なしではエンドポイントなしの設定を書かずに明確なエラーで終了します。その後の `workbee doctor` がサンドボックス、git、設定、データディレクトリ、LLM エンドポイント、ブローカーを検証します。

### ステップ 2 — `workbee connect` でメインエージェントを接続する

```sh
workbee connect                        # プレビュー: 対象を表示するだけ、何も書かない
workbee connect --write --install-skill
workbee connect --remove               # エントリを取り消す
```

`workbee connect` はこのマシンの Claude Code、Codex CLI、Cursor を検出し、それぞれに追加する MCP エントリと対象ファイル(`~/.claude.json`、`~/.codex/config.toml`、`~/.cursor/mcp.json`)を表示します。その他のメインエージェントには手動設定を表示します。ファイルに触れるのは `--write` のときだけで、元のファイルをバックアップしてから `workbee` エントリだけを追加し、他の設定のバイト列は一切変えません。`--install-skill` を付けると派遣ガイド `workbee-swarm` もエージェントのスキルディレクトリにインストールされます — いつ bee を派遣し、いつ自分で行い、`bee_status` でどう収束させるかを示します。

### ステップ 3 — 初めての swarm を実行する

メインエージェントから4つの orchestrator ツール(`bee_spawn`、`bee_status`、`bee_cancel`、`bee_broker_info`)が使えるようになります。60秒で再現できるパターンが3つあります。

1. **未知のプロジェクトの地図を描く** — scopePaths が重ならない `scout` bee を3匹まとめて起動(`エントリポイントを描く`、`テストを描く`、`ビルドと設定を描く`)し、全員が揃うのを待って地図を貼り合わせる。
2. **モジュールごとに並行して修正する** — モジュールごとに `editor` bee を1匹、ファイル範囲とブランチを分けて起動し、diff をレビューして検証を再実行してからマージする。
3. **同じ diff を多角的にレビューする** — 同じ diff に対して観点(正確性、セキュリティ、テスト)の異なる `verifier` bee を並行実行し、最後の判断は自分で総合する。

端末からは `workbee run "このリポジトリを要約して"` で bee を1匹実行できます。

### 運用コマンド

| コマンド | 内容 |
| :--- | :--- |
| `workbee status` | **ブローカー → 呼び出し元 → 作業項目 → bee** の対話型 TUI ツリー。各 bee をどのオーケストレーター（ACP/MCP ハンドシェイクのクライアント名、pid、それを起動したプロセス）が呼び出し、どの `workId`/`projectId` で作業しているか、プロファイル・状態・ステップ・トークン・プロンプトを表示します。`c` で選択中の bee をキャンセル、`m` で Mermaid ページを開き、`a` で終了済み bee の表示を切り替えます。`--text`、`--mermaid`、`--html [PATH] [--open]`、`--json` は端末なしで同じツリーを出力します。HTML ページは Mermaid を jsDelivr CDN から読み込むため、オフラインでは図のソースと表だけが表示されます。ブローカーは起動しません。 |
| `workbee ps [-a] [--json]` | 同じ bee を表形式で一覧表示します。 |
| `workbee run "<task>" [--profile editor --keep-worktree --scope 'src/**' --work-id W-1]` | 端末から bee を 1 体実行し、ステップを stderr に流して結果を表示します（`-` で stdin からタスクを読み込み）。Ctrl-C でキャンセルします。 |
| `workbee cancel <session>... [--cleanup]` | 実行中の bee をキャンセルします。 |
| `workbee logs [-n 100] [-f]` | デーモンのログ `<data_dir>/logs/broker.log`（`[broker] log_max_mb` でローテーション）を表示します。 |
| `workbee broker status\|start\|stop\|restart [--force]` | 共有デーモンを確認・制御します。bee の実行中は `stop` を拒否し、`--force` でキャンセルします。`restart` は `config.toml` の変更を反映します。 |
| `workbee config show\|path\|validate` | 有効な設定、その出所、環境変数による上書き、フィンガープリントを表示します。検証では未知のキーを拒否します。 |
| `workbee worktrees list\|diff <session>\|drop <session>` | `editor` bee が残した worktree を確認・削除します（`diff` は未コミットや新規ファイルも含み、実行中の bee の `drop` は拒否します）。 |
| `workbee transcripts list\|show <session> [--full]` | 保存されたセッションのトランスクリプトを読みます。 |
| `workbee usage [--days 7] [--json]` | `telemetry.jsonl` から日別・モデル別のトークンを集計し、`[llm.pricing]` があれば概算費用も出します。 |
| `workbee init [--preset local\|cloud\|per-role\|custom] [--skip-smoke-test] [-y]` | 初期設定(上記ステップ1): ローカルエンドポイントを自動検出し、`execute_code` を実測してから `config.toml` に書き込む。 |
| `workbee connect [--write] [--remove] [--install-skill]` | 接続(上記ステップ2): Claude Code、Codex CLI、Cursor の `workbee` MCP エントリをプレビュー/書き込み/削除する。 |
| `workbee doctor [--json] [--offline]` | 診断(上記ステップ1)。 |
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

エージェントは `agentInfo { name: "workbee", version }` を返し、各セッションの既定プロファイルを `editor`（`scope_to_cwd = true`、`keep_worktree = true`、`reuse_linked_worktree = true`）に設定して、`scopePaths`（既定は `cwd`）と OS サンドボックスで書き込みを制限しつつ、`session/update` でステップごとの進捗をストリーミングし、`session/cancel` に即座に応答します（完全読み取り専用にする場合は `--default-profile scout --max-profile scout` を指定してください）。汎用 ACP クライアントの起動既定値は `config.toml` の `[acp]` セクション（`default_profile`・`max_profile`・`scope_to_cwd`・`keep_worktree`・`reuse_linked_worktree`）で設定し、`--default-profile`・`--max-profile`・`--scope-to-cwd`・`--keep-worktree`・`--reuse-linked-worktree`（または環境変数 `WORKBEE_DEFAULT_PROFILE`・`WORKBEE_MAX_PROFILE`・`WORKBEE_SCOPE_TO_CWD`・`WORKBEE_KEEP_WORKTREE`・`WORKBEE_REUSE_LINKED_WORKTREE`）で登録ごとに上書きしてロール別の登録を作成したり、`session/set_config_option` で `profile` と `budget`（`quick` / `standard` / `deep`）を切り替えたり、独立した行に置いた非昇格 `<!-- workbee: {...} -->` ディレクティブで追跡タグや書き込み範囲の絞り込みを渡したりできます（オーケストレーターが前置きを追加しても有効です）。`editor` の各ターン終了時には、保持された worktree・ブランチ・コミット・変更ファイルをプレーンテキストでも報告します。ワーカーは `tools.publishPr` で明示的にコミット・ブランチのプッシュ・PR 作成もできます。`_meta.workbee` は `profile`、`scopePaths`、`model`、`projectId`、`workId`、`tags`、`skills`、`useWorktree`、`keepWorktree`、`branchName`、`maxSteps`、`maxContextTokens`、`timeoutSecs` を受け付け、すべて `config.toml` の上限以下にクランプされ、制限された項目は `_meta.telemetry.clampedFields` に返されます。

`workbee-scout` / `workbee-verifier` / `workbee-editor` の登録例、単一登録での動的切り替え、ディレクティブの絞り込み規則、ACP と `bee_spawn` MCP の使い分けについては、英語の[統合ガイド](docs/integration.md)を参照してください。

### Claude Code / OpenCode / Codex / Pi（Orchestrator MCP）

オーケストレーターエージェントは 4 つの MCP ツール（`bee_spawn`、`bee_status`、`bee_cancel`、`bee_broker_info`）でスウォームを制御します。各 `bee_spawn` タスクは `allowPublishPr` でビー自身の PR 公開権を選びます。省略時は `false` で、MCP の `editor` ビーはクリーンな worktree とブランチだけを残し、オーケストレーターが commit、push、PR 作成を行います（ビー自身に公開させたい場合のみ `true` を設定してください）。`config.toml` の `[permissions] allow_publish_pr = false` は全トランスポート共通の上限であり、ACP セッションは既定で公開可能ですが、`_meta.workbee.allowPublishPr`、セッション設定オプション、プロンプトディレクティブで無効化できます。完了したスウォームを集約するには、`bee_status` を `batchId` で照会してください。デフォルトでは各ビー1行の compact サマリー（broker が計算した `changedFiles`、`presetRuns`、停止理由、ペアごとの `mergeConflicts` ドライラン）を返し、`sessionIds` 照会は従来どおり full を維持します。タスクに任意の `outputSchema` を指定すると、ビーの最終回答は検証済み JSON（`structuredOutput`）になります。`workbee mcp` を登録します：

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

- **デーモン 1 つに設定 1 つ。** すべてのクライアントは 1 つのブローカーを共有し、ブローカーは起動時に読み込んだ設定を使い、そのフィンガープリントを報告します。自分の設定と異なるクライアントは警告を記録し、`workbee status`、`workbee broker status`、`workbee doctor` にも表示されます。`config.toml` を編集したら `workbee broker restart` を実行してください。
- `WORKBEE_LLM_BASE_URL` と `WORKBEE_LLM_MODEL` は `[llm] base_url`／`model` を、`WORKBEE_DATA_DIR` は `storage.data_dir`（どちらも未設定なら `~/.workbee`）を、`WORKBEE_RUNTIME_DIR` は `broker.sock` と `broker.lock` の置き場所 `/tmp/workbee-<uid>` を上書きします。
- `WORKBEE_DEFAULT_PROFILE`、`WORKBEE_MAX_PROFILE`、`WORKBEE_SCOPE_TO_CWD`、`WORKBEE_KEEP_WORKTREE`、`WORKBEE_REUSE_LINKED_WORKTREE` は `config.toml` の `[acp]` にある ACP 起動既定値を上書きします（`--default-profile`、`--max-profile`、`--scope-to-cwd`、`--keep-worktree`、`--reuse-linked-worktree` と同じ）。
- `config.toml` の `[budgets.quick]`、`[budgets.standard]`、`[budgets.deep]` で既定の予算比率（`1/3` かつ最小 8 ステップ、`2/3`、`1x`）を上書きできます（常に `[limits]` の上限以下にクランプされます）。
- `config.toml` の `[mcp.servers.<name>]` を宣言すると、ワーカーは Code Mode から `mcp.<name>.<tool>()` でその stdio MCP サーバーのツールを呼び出せます（プロファイルごとに絞り込み）。サーバーを宣言できるのはローカルの管理者だけです。詳しくは[下流 MCP サーバー](docs/integration.md#downstream-mcp-servers-in-code-mode-mcpservers)を参照してください。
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

ネイティブ Windows は**まだサポートされていません**。fail-closed サンドボックスは macOS Seatbelt と Linux Landlock のみで、ネイティブ Windows ビルドはありません。Windows では、WorkBee を **WSL2 内**にインストールして実行してください（Linux 向けプリビルドバイナリ、または WSL ファイルシステム上のチェックアウトから `cargo install --path crates/workbee-cli`）。

```powershell
# PowerShell で管理者として一度だけ実行：WSL2 をインストールし、既定バージョンに設定
wsl --install
wsl --set-default-version 2
```

`workbee doctor` は最初にプラットフォームを検証します。WSL1 はブロック対象の失敗です（名前空間がなく Landlock が動作しません）。PowerShell で `wsl --set-version <distro> 2` を実行してアップグレードしてください。WSL2 は合格します。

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
